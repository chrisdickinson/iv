//! OAuth for MCP servers over streamable HTTP, per the MCP authorization
//! spec: a 401 or 403 challenge starts discovery (protected resource
//! metadata, then authorization server metadata), registration (configured,
//! or dynamic), and an authorization code grant with PKCE through the
//! user's browser and a loopback redirect. Grants are saved per resource, and
//! refreshed when they expire.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ivcore::Principal;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use url::Url;

use crate::attach::Scope;

/// How long the user has to authorize in the browser.
const AUTHORIZE_TIMEOUT: Duration = Duration::from_secs(300);
/// How long before it expires a token is refreshed.
const EXPIRY_MARGIN: i64 = 30;
/// How many times one request may be re-authorized.
pub(super) const MAX_CHALLENGES: usize = 2;

/// How to authorize with an OAuth-protected server. Everything is optional:
/// with nothing given, iv registers itself dynamically and asks for the
/// scopes the server's challenge or metadata names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OAuth {
    /// A client ID registered ahead of time, in place of dynamic
    /// registration. An `https` URL serves as a client ID metadata document.
    pub client_id: Option<String>,
    /// The environment variable holding `client_id`'s secret, if it has one.
    pub client_secret_env: Option<String>,
    /// The scopes to ask for, space-separated, in place of the server's.
    pub scope: Option<String>,
    /// The loopback port redirects return to; any free port by default.
    pub redirect_port: Option<u16>,
    /// Where grants are saved; see [`state_dir`] for the default.
    pub store: Option<PathBuf>,
}

/// Returns where iv keeps state between runs: `IV_STATE_DIR`, else
/// `$XDG_STATE_HOME/iv`, else `~/.local/state/iv`.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("IV_STATE_DIR") {
        return dir.into();
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(dir).join("iv");
    }
    let home = std::env::var_os("HOME").unwrap_or_default();
    PathBuf::from(home).join(".local/state/iv")
}

// MARK: Browsers

/// Shows the user an authorization URL.
#[async_trait]
pub trait Browser: Send + Sync + std::fmt::Debug {
    async fn open(&self, url: &str) -> anyhow::Result<()>;
}

/// Logs the URL, or prints it to stderr if `announce`, and opens it with the
/// system's opener.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemBrowser {
    pub announce: bool,
}

#[async_trait]
impl Browser for SystemBrowser {
    async fn open(&self, url: &str) -> anyhow::Result<()> {
        tracing::warn!(%url, "an MCP server needs authorization; opening a browser");
        if self.announce {
            eprintln!("Authorize in your browser, or visit:\n  {url}");
        }
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let status = tokio::process::Command::new(opener)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
        if !matches!(status, Ok(status) if status.success()) {
            tracing::warn!(%url, opener, "couldn't open a browser; visit the URL to authorize");
        }
        Ok(())
    }
}

// MARK: Challenges

/// The `Bearer` challenge of a `WWW-Authenticate` header.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Challenge {
    pub error: Option<String>,
    pub scope: Option<String>,
    pub resource_metadata: Option<String>,
}

impl Challenge {
    /// Parses the parameters following `Bearer` in `header`, ignoring other
    /// schemes' challenges.
    pub fn parse(header: &str) -> Self {
        let mut challenge = Self::default();
        let mut rest = header.trim_start();
        let mut bearer = false;
        while !rest.is_empty() {
            // A token followed by whitespace and no `=` starts a challenge.
            let end = rest
                .find(|c: char| c == '=' || c == ',' || c.is_whitespace())
                .unwrap_or(rest.len());
            let (token, after) = rest.split_at(end);
            let after = after.trim_start();
            if let Some(value) = after.strip_prefix('=') {
                let (value, after) = quoted(value.trim_start());
                if bearer {
                    let value = Some(value);
                    match token.to_ascii_lowercase().as_str() {
                        "error" => challenge.error = value,
                        "scope" => challenge.scope = value,
                        "resource_metadata" => challenge.resource_metadata = value,
                        _ => {}
                    }
                }
                rest = after;
            } else {
                if !token.is_empty() {
                    bearer = token.eq_ignore_ascii_case("bearer");
                }
                rest = after;
            }
            rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        }
        challenge
    }

    pub fn insufficient_scope(&self) -> bool {
        self.error.as_deref() == Some("insufficient_scope")
    }
}

/// Splits a parameter value, quoted or a bare token, from what follows it.
fn quoted(text: &str) -> (String, &str) {
    let Some(text) = text.strip_prefix('"') else {
        let end = text.find(',').unwrap_or(text.len());
        return (text[..end].trim_end().to_owned(), &text[end..]);
    };
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => value.extend(chars.next().map(|(_, c)| c)),
            '"' => return (value, &text[at + 1..]),
            c => value.push(c),
        }
    }
    (value, "")
}

// MARK: Metadata

/// RFC 9728 protected resource metadata.
#[derive(Clone, Debug, Deserialize)]
struct ResourceMetadata {
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
    /// What its login provider calls iv, which a harness says of itself.
    #[serde(rename = "iv_client_id")]
    client_id: Option<String>,
}

/// RFC 8414 (or OpenID) authorization server metadata.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ServerMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    /// Where the keys its tokens are signed with are.
    pub(crate) jwks_uri: Option<String>,
    code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

/// What's saved for one resource.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Grant {
    resource: String,
    issuer: String,
    token_endpoint: String,
    client: Client,
    tokens: Tokens,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Client {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    /// How the client authenticates at the token endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_method: Option<String>,
    /// The redirect URI it was registered with, if iv registered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registered: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Tokens {
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    /// When `access_token` expires, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    /// The scopes asked for, or granted if the server said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

impl Tokens {
    fn expiring(&self) -> bool {
        self.expires_at
            .is_some_and(|at| at - EXPIRY_MARGIN <= chrono::Utc::now().timestamp())
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: Option<String>,
    expires_in: Option<i64>,
    refresh_token: Option<String>,
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Registration {
    client_id: String,
    client_secret: Option<String>,
    token_endpoint_auth_method: Option<String>,
}

// MARK: Credentials

/// One server's OAuth credential, shared by a session's requests.
pub(crate) struct Credential {
    http: reqwest::Client,
    /// The server's canonical URI, sent as the RFC 8707 `resource`.
    resource: String,
    config: OAuth,
    browser: Arc<dyn Browser>,
    path: PathBuf,
    grant: Mutex<Option<Grant>>,
}

impl Credential {
    /// Returns `scope`'s credential for the server at `url`, loading any
    /// grant saved for it.
    pub fn new(
        http: reqwest::Client,
        url: &str,
        config: OAuth,
        scope: &Scope,
        browser: Arc<dyn Browser>,
    ) -> anyhow::Result<Self> {
        let parsed = Url::parse(url).with_context(|| format!("`{url}` isn't a URL"))?;
        if !secure(&parsed) {
            anyhow::bail!("OAuth needs `https` (or a loopback host), not {url}");
        }
        let resource = canonical(&parsed);
        let mut dir = config
            .store
            .clone()
            .unwrap_or_else(|| state_dir().join("oauth"));
        // The local owner is whoever runs the harness, so their grants are
        // the runner's.
        if let Scope::Owner(owner) = scope
            && *owner != Principal::local()
        {
            dir.push(digest(owner.as_str()));
        }
        let path = dir.join(format!("{}.json", digest(&resource)));
        let grant = load(&path, &resource);
        Ok(Self {
            http,
            resource,
            config,
            browser,
            path,
            grant: Mutex::new(grant),
        })
    }

    /// Returns the access token to send, refreshing it first if it's about
    /// to expire. A failed refresh sends none, so the server's challenge
    /// starts over.
    pub async fn token(&self) -> Option<String> {
        let mut grant = self.grant.lock().await;
        if grant.as_ref().is_none_or(|grant| grant.tokens.expiring()) {
            self.reload(&mut grant);
        }
        let tokens = &grant.as_ref()?.tokens;
        if !tokens.expiring() {
            return Some(tokens.access_token.clone());
        }
        match self.refresh(&mut grant).await {
            Ok(token) => Some(token),
            Err(error) => {
                tracing::debug!(%error, resource = %self.resource, "refreshing failed");
                None
            }
        }
    }

    /// Takes up what's saved, if anything. Another process may have refreshed
    /// it, and then the refresh token this one has may be spent.
    fn reload(&self, grant: &mut Option<Grant>) {
        if let Some(saved) = load(&self.path, &self.resource) {
            *grant = Some(saved);
        }
    }

    /// Returns another token to try once `sent` is refused, if there's one to be
    /// had without asking the user.
    pub async fn renewed(&self, sent: &str) -> Option<String> {
        let mut grant = self.grant.lock().await;
        self.reload(&mut grant);
        let token = &grant.as_ref()?.tokens.access_token;
        if token != sent {
            return Some(token.clone());
        }
        match self.refresh(&mut grant).await {
            Ok(token) => Some(token),
            Err(error) => {
                tracing::debug!(%error, resource = %self.resource, "refreshing failed");
                None
            }
        }
    }

    /// Has the user authorize, whatever is saved.
    pub async fn log_in(&self) -> anyhow::Result<()> {
        let mut grant = self.grant.lock().await;
        let authorized = self.authorize(&mut grant, &Challenge::default()).await;
        authorized.with_context(|| format!("logging in to {}", self.resource))?;
        Ok(())
    }

    /// Answers a challenge to a request that sent `sent`, returning the
    /// token to retry with: another request's newer token, a refreshed one,
    /// or one the user authorizes.
    pub async fn challenged(
        &self,
        challenge: &Challenge,
        sent: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut grant = self.grant.lock().await;
        if !challenge.insufficient_scope() {
            if let (Some(grant), Some(sent)) = (grant.as_ref(), sent)
                && grant.tokens.access_token != sent
            {
                return Ok(grant.tokens.access_token.clone());
            }
            if grant
                .as_ref()
                .is_some_and(|grant| grant.tokens.refresh_token.is_some())
            {
                match self.refresh(&mut grant).await {
                    Ok(token) => return Ok(token),
                    Err(error) => {
                        tracing::debug!(%error, resource = %self.resource, "refreshing failed");
                    }
                }
            }
        }
        self.authorize(&mut grant, challenge)
            .await
            .with_context(|| format!("authorizing with {}", self.resource))
    }

    async fn refresh(&self, grant: &mut Option<Grant>) -> anyhow::Result<String> {
        let current = grant.as_ref().context("nothing to refresh")?;
        let refresh_token = current
            .tokens
            .refresh_token
            .clone()
            .context("no refresh token")?;
        let response = self
            .exchange(
                &current.token_endpoint,
                &current.client,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh_token),
                    ("resource", &self.resource),
                ],
            )
            .await?;
        let scope = current.tokens.scope.clone();
        let mut next = current.clone();
        next.tokens = Tokens {
            access_token: response.access_token,
            refresh_token: response.refresh_token.or(Some(refresh_token)),
            expires_at: expires_at(response.expires_in),
            scope: response.scope.or(scope),
        };
        let token = next.tokens.access_token.clone();
        self.save(grant, next);
        Ok(token)
    }

    async fn authorize(
        &self,
        grant: &mut Option<Grant>,
        challenge: &Challenge,
    ) -> anyhow::Result<String> {
        let resource = self.discover_resource(challenge).await;
        let issuer = match resource
            .as_ref()
            .and_then(|metadata| metadata.authorization_servers.first())
        {
            Some(issuer) => issuer.clone(),
            None => {
                // Servers written to the 2025-03-26 spec publish no resource
                // metadata, and are their own authorization server.
                let origin = Url::parse(&self.resource)?.origin().ascii_serialization();
                tracing::info!(
                    resource = %self.resource,
                    "no protected resource metadata; trying the server's origin as its issuer"
                );
                origin
            }
        };
        let server = discover_server(&self.http, &issuer).await?;
        let pkce = server
            .code_challenge_methods_supported
            .as_ref()
            .is_some_and(|methods| methods.iter().any(|method| method == "S256"));
        if !pkce {
            anyhow::bail!("`{issuer}` doesn't support PKCE with S256");
        }
        for endpoint in [&server.authorization_endpoint, &server.token_endpoint]
            .into_iter()
            .chain(&server.registration_endpoint)
        {
            if !Url::parse(endpoint).is_ok_and(|url| secure(&url)) {
                anyhow::bail!("`{issuer}` names an endpoint that isn't `https`: {endpoint}");
            }
        }

        let named = resource.as_ref().and_then(|found| found.client_id.as_ref());
        let client_id = self.config.client_id.as_ref().or(named);
        // A client iv registered with this issuer is kept, along with the
        // port its redirect URI names.
        let registered = grant
            .as_ref()
            .filter(|grant| grant.issuer == server.issuer && client_id.is_none())
            .and_then(|grant| {
                let uri = grant.client.registered.as_ref()?;
                Some((grant.client.clone(), Url::parse(uri).ok()?.port()?))
            });
        let port = self
            .config
            .redirect_port
            .or(registered.as_ref().map(|(_, port)| *port))
            .unwrap_or(0);
        let listener = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => listener,
            Err(_) if self.config.redirect_port.is_none() => TcpListener::bind("127.0.0.1:0")
                .await
                .context("binding a loopback port for the redirect")?,
            Err(error) => {
                return Err(error).with_context(|| format!("binding redirect port {port}"));
            }
        };
        let redirect_uri = format!(
            "http://127.0.0.1:{}/callback",
            listener.local_addr()?.port()
        );
        let client = match (client_id, registered) {
            (Some(id), _) => Client {
                id: id.clone(),
                secret: match &self.config.client_secret_env {
                    Some(env) => Some(std::env::var(env).with_context(|| {
                        format!("the client secret variable `{env}` is not set")
                    })?),
                    None => None,
                },
                auth_method: None,
                registered: None,
            },
            (None, Some((client, _))) if client.registered.as_ref() == Some(&redirect_uri) => {
                client
            }
            (None, _) => self.register(&server, &redirect_uri).await?,
        };

        let previous = grant
            .as_ref()
            .filter(|grant| grant.issuer == server.issuer)
            .and_then(|grant| grant.tokens.scope.as_deref());
        let scope = self
            .config
            .scope
            .clone()
            .or_else(|| match (&challenge.scope, previous) {
                (Some(asked), Some(previous)) => Some(union(previous, asked)),
                (Some(asked), None) => Some(asked.clone()),
                (None, _) => resource
                    .as_ref()
                    .and_then(|metadata| metadata.scopes_supported.as_ref())
                    .filter(|scopes| !scopes.is_empty())
                    .map(|scopes| scopes.join(" ")),
            });

        let verifier = random(32)?;
        let state = random(16)?;
        let mut url = Url::parse(&server.authorization_endpoint)?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &client.id)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("state", &state)
                .append_pair(
                    "code_challenge",
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
                )
                .append_pair("code_challenge_method", "S256")
                .append_pair("resource", &self.resource);
            if let Some(scope) = &scope {
                query.append_pair("scope", scope);
            }
        }
        self.browser.open(url.as_str()).await?;
        let code = tokio::time::timeout(AUTHORIZE_TIMEOUT, callback(&listener, &state, &server))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "not authorized within {}s; visit {url}",
                    AUTHORIZE_TIMEOUT.as_secs()
                )
            })??;
        drop(listener);

        let response = self
            .exchange(
                &server.token_endpoint,
                &client,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", &redirect_uri),
                    ("code_verifier", &verifier),
                    ("resource", &self.resource),
                ],
            )
            .await?;
        let tokens = Tokens {
            access_token: response.access_token,
            refresh_token: response.refresh_token,
            expires_at: expires_at(response.expires_in),
            scope: response.scope.or(scope),
        };
        let token = tokens.access_token.clone();
        self.save(
            grant,
            Grant {
                resource: self.resource.clone(),
                issuer: server.issuer,
                token_endpoint: server.token_endpoint,
                client,
                tokens,
            },
        );
        Ok(token)
    }

    /// Finds the resource's metadata: where the challenge says, else at the
    /// well-known URIs, with the server's path and then without.
    async fn discover_resource(&self, challenge: &Challenge) -> Option<ResourceMetadata> {
        let url = Url::parse(&self.resource).ok()?;
        let origin = url.origin().ascii_serialization();
        let path = url.path().trim_end_matches('/');
        let well_known = format!("{origin}/.well-known/oauth-protected-resource");
        let candidates = challenge
            .resource_metadata
            .iter()
            .cloned()
            .chain((!path.is_empty()).then(|| format!("{well_known}{path}")))
            .chain([well_known.clone()]);
        for candidate in candidates {
            if !Url::parse(&candidate).is_ok_and(|url| secure(&url)) {
                tracing::debug!(%candidate, "skipping resource metadata that isn't `https`");
                continue;
            }
            let Some(metadata) = fetch::<ResourceMetadata>(&self.http, &candidate).await else {
                continue;
            };
            if let Some(resource) = &metadata.resource
                && !self.resource.starts_with(resource.trim_end_matches('/'))
            {
                tracing::warn!(
                    %candidate, %resource, ours = %self.resource,
                    "ignoring resource metadata for another resource"
                );
                continue;
            }
            return Some(metadata);
        }
        None
    }

    /// Registers iv with `server` (RFC 7591) as a native client.
    async fn register(
        &self,
        server: &ServerMetadata,
        redirect_uri: &str,
    ) -> anyhow::Result<Client> {
        let endpoint = server.registration_endpoint.as_ref().with_context(|| {
            format!(
                "`{}` doesn't offer dynamic client registration; configure a `client_id`",
                server.issuer
            )
        })?;
        let response = self
            .http
            .post(endpoint)
            .json(&json!({
                "client_name": "iv",
                "redirect_uris": [redirect_uri],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "application_type": "native",
            }))
            .send()
            .await
            .context("registering a client")?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!(
                "registering a client: HTTP {status}: {}",
                body(response).await
            );
        }
        let registration: Registration = response
            .json()
            .await
            .context("reading the client registration")?;
        Ok(Client {
            id: registration.client_id,
            secret: registration.client_secret,
            auth_method: registration.token_endpoint_auth_method,
            registered: Some(redirect_uri.to_owned()),
        })
    }

    /// Posts a token request, authenticating as `client`.
    async fn exchange(
        &self,
        endpoint: &str,
        client: &Client,
        params: &[(&str, &str)],
    ) -> anyhow::Result<TokenResponse> {
        let mut form = params.to_vec();
        let mut request = self
            .http
            .post(endpoint)
            .header("Accept", "application/json");
        match (&client.secret, client.auth_method.as_deref()) {
            (Some(secret), Some("client_secret_post")) => {
                form.extend([("client_id", client.id.as_str()), ("client_secret", secret)]);
            }
            (Some(secret), None | Some("client_secret_basic")) => {
                let encode = |text: &str| {
                    url::form_urlencoded::byte_serialize(text.as_bytes()).collect::<String>()
                };
                request = request.basic_auth(encode(&client.id), Some(encode(secret)));
            }
            _ => form.push(("client_id", &client.id)),
        }
        let response = request
            .form(&form)
            .send()
            .await
            .with_context(|| format!("posting to {endpoint}"))?;
        let status = response.status();
        if !status.is_success() {
            anyhow::bail!(
                "the token endpoint answered HTTP {status}: {}",
                body(response).await
            );
        }
        let tokens: TokenResponse = response
            .json()
            .await
            .context("reading the token response")?;
        if let Some(kind) = &tokens.token_type
            && !kind.eq_ignore_ascii_case("bearer")
        {
            anyhow::bail!("the token endpoint issued a `{kind}` token, not a bearer token");
        }
        Ok(tokens)
    }

    fn save(&self, slot: &mut Option<Grant>, grant: Grant) {
        if let Err(error) = store(&self.path, &grant) {
            tracing::warn!(%error, path = %self.path.display(), "couldn't save an OAuth grant");
        }
        *slot = Some(grant);
    }
}

/// Waits for the redirect carrying `state`, answering others, and returns
/// its code.
async fn callback(
    listener: &TcpListener,
    state: &str,
    server: &ServerMetadata,
) -> anyhow::Result<String> {
    loop {
        let (stream, _) = listener.accept().await?;
        let Some(params) = read_redirect(stream, |params| {
            if params.get("state").map(String::as_str) != Some(state) {
                return (400, "This isn't the authorization iv is waiting for.");
            }
            (200, "iv is authorized. You can close this tab.")
        })
        .await?
        else {
            continue;
        };
        if params.get("state").map(String::as_str) != Some(state) {
            // Not ours; keep waiting for the redirect that is.
            continue;
        }
        // RFC 9207: a mismatched or missing issuer may be a mix-up attack,
        // so its error isn't trusted either.
        match params.get("iss") {
            Some(iss) if *iss != server.issuer => {
                anyhow::bail!("the redirect came from `{iss}`, not `{}`", server.issuer)
            }
            None if server.authorization_response_iss_parameter_supported => {
                anyhow::bail!("the redirect is missing its `iss`")
            }
            _ => {}
        }
        if let Some(error) = params.get("error") {
            match params.get("error_description") {
                Some(description) => anyhow::bail!("authorization failed: {error}: {description}"),
                None => anyhow::bail!("authorization failed: {error}"),
            }
        }
        return params
            .get("code")
            .cloned()
            .context("the redirect has no `code`");
    }
}

/// Reads one request; a `GET /callback` returns its query, answered with
/// what `answer` says. Anything else gets a 404 and returns nothing.
async fn read_redirect(
    stream: TcpStream,
    answer: impl FnOnce(&HashMap<String, String>) -> (u16, &'static str),
) -> anyhow::Result<Option<HashMap<String, String>>> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).await? <= 2 {
            break;
        }
    }
    let target = line.split_whitespace().nth(1).unwrap_or("/");
    let url = Url::parse("http://127.0.0.1")?.join(target)?;
    let mut stream = reader.into_inner();
    if !line.starts_with("GET ") || url.path() != "/callback" {
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(None);
    }
    let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let (status, message) = answer(&params);
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let page = format!("<!DOCTYPE html><title>iv</title><p>{message}</p>\n");
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            )
            .as_bytes(),
        )
        .await?;
    Ok(Some(params))
}

// MARK: Discovery

/// Finds `issuer`'s metadata at the RFC 8414 and OpenID well-known URIs,
/// in the order the MCP spec gives.
pub(crate) async fn discover_server(
    http: &reqwest::Client,
    issuer: &str,
) -> anyhow::Result<ServerMetadata> {
    let url = Url::parse(issuer).with_context(|| format!("issuer `{issuer}` isn't a URL"))?;
    if !secure(&url) {
        anyhow::bail!("issuer `{issuer}` isn't `https`");
    }
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    let candidates = if path.is_empty() {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server"),
            format!("{origin}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server{path}"),
            format!("{origin}/.well-known/openid-configuration{path}"),
            format!("{origin}{path}/.well-known/openid-configuration"),
        ]
    };
    for candidate in &candidates {
        let Some(metadata) = fetch::<ServerMetadata>(http, candidate).await else {
            continue;
        };
        if metadata.issuer != issuer {
            tracing::warn!(
                %candidate, claimed = %metadata.issuer, %issuer,
                "ignoring authorization server metadata for another issuer"
            );
            continue;
        }
        return Ok(metadata);
    }
    anyhow::bail!("found no authorization server metadata for `{issuer}`")
}

/// Returns the metadata at `url`, if it's there and can be read.
async fn fetch<T: serde::de::DeserializeOwned>(http: &reqwest::Client, url: &str) -> Option<T> {
    let response = http
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    match response.json().await {
        Ok(metadata) => Some(metadata),
        Err(error) => {
            tracing::debug!(%url, %error, "ignoring unreadable metadata");
            None
        }
    }
}

// MARK: Helpers

/// Returns whether `url` is safe to send credentials to: `https`, or `http`
/// to a loopback host.
pub(crate) fn secure(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => match url.host() {
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        _ => false,
    }
}

/// Returns a server's canonical URI: lowercase scheme and host, no
/// fragment, and no trailing slash on an empty path.
fn canonical(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    let text = url.to_string();
    if url.path() == "/" && url.query().is_none() {
        text.trim_end_matches('/').to_owned()
    } else {
        text
    }
}

/// Returns the space-separated scopes in `a` and then those only in `b`.
fn union(a: &str, b: &str) -> String {
    let mut scopes: Vec<&str> = a.split_whitespace().collect();
    for scope in b.split_whitespace() {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    scopes.join(" ")
}

/// Returns `bytes` random bytes, base64url-encoded.
pub(crate) fn random(bytes: usize) -> anyhow::Result<String> {
    let mut buffer = vec![0; bytes];
    getrandom::fill(&mut buffer).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

fn expires_at(expires_in: Option<i64>) -> Option<i64> {
    expires_in.map(|seconds| chrono::Utc::now().timestamp() + seconds)
}

async fn body(response: reqwest::Response) -> String {
    let body = response.text().await.unwrap_or_default();
    body.chars().take(200).collect()
}

/// Returns a file name for `text`, which may hold anything.
pub fn digest(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn load(path: &Path, resource: &str) -> Option<Grant> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str::<Grant>(&text) {
        Ok(grant) if grant.resource == resource => Some(grant),
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "ignoring an unreadable OAuth grant");
            None
        }
    }
}

/// Writes `secret` readable only by its owner, replacing the file atomically.
pub fn store(path: &Path, secret: &impl Serialize) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let temporary = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary)?;
    std::io::Write::write_all(&mut file, serde_json::to_string_pretty(secret)?.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parses_bearer_challenges() {
        assert_eq!(
            Challenge::parse(
                r#"Bearer error="insufficient_scope", scope="files:read files:write", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#
            ),
            Challenge {
                error: Some("insufficient_scope".to_owned()),
                scope: Some("files:read files:write".to_owned()),
                resource_metadata: Some(
                    "https://mcp.example.com/.well-known/oauth-protected-resource".to_owned()
                ),
            }
        );
    }

    #[test]
    fn test_parses_bearer_among_other_challenges() {
        let challenge = Challenge::parse(
            r#"Basic realm="x, y", bearer error=invalid_token, realm="a \"b\"", scope="s""#,
        );
        assert_eq!(challenge.error.as_deref(), Some("invalid_token"));
        assert_eq!(challenge.scope.as_deref(), Some("s"));
        assert_eq!(
            Challenge::parse(r#"Basic realm="r", scope="no""#),
            Challenge::default()
        );
        assert_eq!(Challenge::parse("Bearer"), Challenge::default());
    }

    #[test]
    fn test_canonical_uris_drop_fragments_and_bare_slashes() {
        let canon = |url: &str| canonical(&Url::parse(url).unwrap());
        assert_eq!(canon("HTTPS://MCP.Example.com/"), "https://mcp.example.com");
        assert_eq!(
            canon("https://mcp.example.com:8443"),
            "https://mcp.example.com:8443"
        );
        assert_eq!(
            canon("https://mcp.example.com/mcp#x"),
            "https://mcp.example.com/mcp"
        );
        assert_eq!(
            canon("https://mcp.example.com/mcp/"),
            "https://mcp.example.com/mcp/"
        );
    }

    #[test]
    fn test_only_https_and_loopback_are_secure() {
        let secure = |url: &str| secure(&Url::parse(url).unwrap());
        assert!(secure("https://example.com"));
        assert!(secure("http://127.0.0.1:3000/mcp"));
        assert!(secure("http://localhost/mcp"));
        assert!(secure("http://[::1]:80"));
        assert!(!secure("http://example.com"));
        assert!(!secure("http://10.0.0.1"));
    }

    #[test]
    fn test_scope_unions_keep_order_without_repeats() {
        assert_eq!(union("a b", "b c"), "a b c");
        assert_eq!(union("", "c"), "c");
    }
}
