//! Logging in to a hosted harness.
//!
//! The harness issues no tokens. It takes those of one OAuth issuer, as an MCP
//! server does (RFC 9728), and checks them itself. A token says who someone is,
//! and whether they may use the harness is for its [`Identities`] to say.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, TimeDelta, Utc};
use ivcore::Principal;
use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse};
use jsonwebtoken::{AlgorithmFamily, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;
use url::Url;

use crate::mcp::oauth;

use super::Served;

/// How far the issuer's clock may be from this one.
const LEEWAY: Duration = Duration::from_secs(30);

/// How long the issuer's keys are used before asking if they've changed.
const KEYS_LAST: Duration = Duration::from_secs(60 * 60);

/// How often the issuer is asked for its keys, at most. Anyone can send a token
/// that names a key it doesn't have.
const KEYS_AGAIN: Duration = Duration::from_secs(5);

/// How long the issuer has to answer.
const ANSWER: Duration = Duration::from_secs(10);

/// Where the metadata of each of the harness's addresses is, before its path.
pub(super) const METADATA: &str = "/.well-known/oauth-protected-resource";

/// Where a harness is hosted, and who says who its users are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hosted {
    url: Url,
    issuer: String,
    client_id: Option<String>,
}

impl Hosted {
    /// Returns a harness that clients reach at `url`, whatever address it
    /// listens at, and log in to with `issuer`. Each is an `https` URL, or an
    /// `http` one on this machine.
    pub fn new(url: &str, issuer: &str) -> anyhow::Result<Self> {
        let parse = |text: &str| {
            let url = Url::parse(text).with_context(|| format!("`{text}` isn't a URL"))?;
            anyhow::ensure!(
                oauth::secure(&url),
                "`{text}` has to be `https`, unless it's on this machine"
            );
            anyhow::Ok(url)
        };
        parse(issuer)?;
        let url = parse(url)?;
        anyhow::ensure!(
            url.as_str() == format!("{}/", url.origin().ascii_serialization()),
            "`{url}` has to be only a scheme, a host and maybe a port"
        );
        Ok(Self {
            url,
            issuer: issuer.to_owned(),
            client_id: None,
        })
    }

    /// Tells `ivcli` that the issuer calls it `client_id`. Otherwise each one
    /// registers itself, if the issuer lets it.
    pub fn with_client(self, client_id: Option<String>) -> Self {
        Self { client_id, ..self }
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Returns who issues the tokens, as they name it.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Returns the URL that `served` is at, which its tokens are issued for.
    fn resource(&self, served: Served) -> String {
        format!(
            "{}{}",
            self.url.origin().ascii_serialization(),
            served.path()
        )
    }

    /// Returns what a client needs to know to log in to `served`.
    pub(super) fn metadata(&self, served: Served) -> Value {
        let mut metadata = json!({
            "resource": self.resource(served),
            "authorization_servers": [self.issuer],
            "bearer_methods_supported": ["header"],
        });
        // It isn't other clients'.
        if let (Served::Control, Some(client_id)) = (served, &self.client_id) {
            metadata["iv_client_id"] = json!(client_id);
        }
        metadata
    }
}

/// Who may use a hosted harness.
#[async_trait]
pub trait Identities: Send + Sync {
    /// Returns the owner that `subject`, as `issuer` calls them, is here, if
    /// they're allowed.
    async fn owner(&self, issuer: &str, subject: &str) -> anyhow::Result<Option<Principal>>;
}

/// Lets in those of a [`Hosted`] harness's users who are allowed.
pub struct Login {
    pub(super) hosted: Hosted,
    identities: Arc<dyn Identities>,
    keys: Arc<Keys>,
}

impl Login {
    pub fn new(hosted: Hosted, identities: Arc<dyn Identities>) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().timeout(ANSWER).build()?;
        let keys = Arc::new(Keys {
            http,
            issuer: hosted.issuer.clone(),
            known: Mutex::default(),
            asking: tokio::sync::Mutex::default(),
        });
        Ok(Self {
            hosted,
            identities,
            keys,
        })
    }

    /// Asks the issuer for its keys, so that one that's misnamed is known
    /// before anyone logs in.
    pub async fn check(&self) -> anyhow::Result<()> {
        let _asking = self.keys.asking.lock().await;
        self.keys.ask().await
    }

    /// Returns who sent a request for `served` with `headers`, and the login
    /// that says so.
    pub(super) async fn admit(
        self: &Arc<Self>,
        served: Served,
        headers: &HeaderMap,
    ) -> Result<(Principal, Pass), Refused> {
        let token = bearer(headers).ok_or(Refused::NoToken)?;
        let claims = self.claims(served, token).await?;
        let expires_at = DateTime::from_timestamp(claims.exp as i64, 0)
            .and_then(|at| at.checked_add_signed(TimeDelta::from_std(LEEWAY).ok()?))
            .ok_or(Refused::Invalid)?;
        let pass = Pass {
            login: self.clone(),
            subject: claims.sub,
            expires_at,
        };
        match pass.owner().await {
            Ok(Some(owner)) => Ok((owner, pass)),
            Ok(None) => Err(Refused::NotAllowed(pass.subject)),
            Err(error) => Err(Refused::Unavailable(error)),
        }
    }

    /// Checks `token`, and returns what it says.
    async fn claims(&self, served: Served, token: &str) -> Result<Claims, Refused> {
        let invalid = |error: jsonwebtoken::errors::Error| {
            tracing::debug!(%error, "refused a token");
            Refused::Invalid
        };
        let header = jsonwebtoken::decode_header(token).map_err(invalid)?;
        let id = header.kid.ok_or(Refused::Invalid)?;
        let key = self.keys.find(&id).await.map_err(Refused::Unavailable)?;
        let key = key.ok_or(Refused::Invalid)?;
        // What the key is for decides this, not the token.
        let mut validation = Validation::new_for_family(key.family());
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.hosted.issuer]);
        // An ID token's audience is its client, so this refuses those too.
        let audiences = served
            .entry()
            .iter()
            .map(|served| self.hosted.resource(*served));
        validation.set_audience(&audiences.collect::<Vec<_>>());
        validation.validate_nbf = true;
        validation.leeway = LEEWAY.as_secs();
        let token = jsonwebtoken::decode(token, &key, &validation).map_err(invalid)?;
        Ok(token.claims)
    }
}

/// What a token says of whoever has it.
#[derive(Deserialize)]
struct Claims {
    sub: String,
    /// It may have a fraction.
    exp: f64,
}

/// Returns the one token `headers` have.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut all = headers.get_all(header::AUTHORIZATION).iter();
    let (Some(only), None) = (all.next(), all.next()) else {
        return None;
    };
    let (scheme, token) = only.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|token| !token.is_empty())
}

/// A login, which lasts until its token expires or its user is removed.
#[derive(Clone)]
pub(super) struct Pass {
    login: Arc<Login>,
    subject: String,
    expires_at: DateTime<Utc>,
}

impl Pass {
    /// Returns who it lets in, as of now.
    pub(super) async fn owner(&self) -> anyhow::Result<Option<Principal>> {
        let Login {
            hosted, identities, ..
        } = &*self.login;
        identities.owner(&hosted.issuer, &self.subject).await
    }

    /// Returns once its token has expired.
    pub(super) async fn expired(self) {
        let left = self.expires_at - Utc::now();
        tokio::time::sleep(left.to_std().unwrap_or_default()).await;
    }
}

// MARK: Refusals

/// Why someone isn't let in.
#[derive(Debug)]
pub(super) enum Refused {
    NoToken,
    Invalid,
    /// It's known who they are, by this subject, but they aren't allowed.
    NotAllowed(String),
    /// What it takes to know can't be reached. Logging in again wouldn't help.
    Unavailable(anyhow::Error),
}

impl Refused {
    /// Returns the answer to a request for `served` of `hosted`.
    pub(super) fn answer(self, hosted: &Hosted, served: Served) -> Response {
        let challenge = |error: &str| {
            let origin = hosted.url.origin().ascii_serialization();
            let path = served.path();
            let challenge =
                format!(r#"Bearer {error}resource_metadata="{origin}{METADATA}{path}""#);
            [(header::WWW_AUTHENTICATE, challenge)]
        };
        let none: Option<[(HeaderName, String); 1]> = None;
        let (status, challenge, message) = match self {
            Self::NoToken => (
                StatusCode::UNAUTHORIZED,
                Some(challenge("")),
                "log in to use this server".to_owned(),
            ),
            Self::Invalid => (
                StatusCode::UNAUTHORIZED,
                Some(challenge(r#"error="invalid_token", "#)),
                "that token is expired, or isn't for this server; log in again".to_owned(),
            ),
            Self::NotAllowed(subject) => (
                StatusCode::FORBIDDEN,
                none,
                format!(
                    "you're logged in, but not allowed to use this server. Ask whoever runs it \
                     to allow your ID, {subject}, with `ivsrv users allow`"
                ),
            ),
            Self::Unavailable(error) => {
                tracing::warn!("couldn't check a login: {error:#}");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    none,
                    "logins can't be checked just now; try again soon".to_owned(),
                )
            }
        };
        match challenge {
            Some(challenge) => (status, challenge, message).into_response(),
            None => (status, message).into_response(),
        }
    }
}

// MARK: Keys

/// The keys an issuer signs with, which it changes from time to time.
struct Keys {
    http: reqwest::Client,
    issuer: String,
    known: Mutex<Known>,
    /// Held while asking the issuer, which one request does for all.
    asking: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Known {
    keys: Arc<[(String, DecodingKey)]>,
    /// When the issuer last gave them.
    given: Option<Instant>,
    /// When it was last asked.
    asked: Option<Instant>,
}

impl Keys {
    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        // Each change is whole.
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, id: &str) -> Option<DecodingKey> {
        let known = self.known();
        let found = known.keys.iter().find(|(known, _)| known == id);
        found.map(|(_, key)| key.clone())
    }

    fn since(at: Option<Instant>) -> Duration {
        at.map_or(Duration::MAX, |at| at.elapsed())
    }

    /// Returns the issuer's key `id`, if it has it.
    async fn find(self: &Arc<Self>, id: &str) -> anyhow::Result<Option<DecodingKey>> {
        if let Some(key) = self.get(id) {
            let stale = Self::since(self.known().given) > KEYS_LAST;
            if stale && self.due() {
                // It'll do meanwhile, and while the issuer is down.
                let keys = self.clone();
                tokio::spawn(async move {
                    let Ok(_asking) = keys.asking.try_lock() else {
                        return;
                    };
                    if let Err(error) = keys.ask().await {
                        tracing::warn!("keeping the login provider's old keys: {error:#}");
                    }
                });
            }
            return Ok(Some(key));
        }
        let _asking = self.asking.lock().await;
        // Another request may have, while this one waited.
        if let Some(key) = self.get(id) {
            return Ok(Some(key));
        }
        if self.due() {
            self.ask().await?;
        }
        anyhow::ensure!(
            self.known().given.is_some(),
            "the login provider's keys aren't known yet"
        );
        Ok(self.get(id))
    }

    /// Returns whether it's been long enough to ask again.
    fn due(&self) -> bool {
        Self::since(self.known().asked) > KEYS_AGAIN
    }

    /// Asks the issuer for its keys. Whoever does holds `asking`.
    async fn ask(&self) -> anyhow::Result<()> {
        self.known().asked = Some(Instant::now());
        let asking = async {
            let server = oauth::discover_server(&self.http, &self.issuer).await?;
            let url = server
                .jwks_uri
                .context("it doesn't say where its keys are")?;
            anyhow::ensure!(
                Url::parse(&url).is_ok_and(|url| oauth::secure(&url)),
                "its keys, at `{url}`, aren't over `https`"
            );
            let response = self.http.get(&url).send().await?.error_for_status()?;
            anyhow::Ok(response.json::<JwkSet>().await?)
        };
        let set = asking.await;
        let set = set.with_context(|| format!("asking `{}` for its keys", self.issuer))?;
        let mut known = self.known();
        known.keys = set.keys.iter().filter_map(usable).collect();
        known.given = Some(Instant::now());
        Ok(())
    }
}

/// Returns `key` and its id, if it's one that signs tokens.
fn usable(key: &Jwk) -> Option<(String, DecodingKey)> {
    let signs = !matches!(key.common.public_key_use, Some(PublicKeyUse::Encryption));
    let id = key.common.key_id.clone().filter(|_| signs)?;
    let key = DecodingKey::from_jwk(key).ok()?;
    // Anyone who could read a shared key could sign with it.
    (key.family() != AlgorithmFamily::Hmac).then_some((id, key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hosted_urls_are_secure_and_have_no_path() {
        let issuer = "https://login.example.com/pool";
        for url in ["https://iv.example.com", "http://localhost:4100/"] {
            assert!(Hosted::new(url, issuer).is_ok(), "{url}");
        }
        for url in [
            "iv.example.com",
            "http://iv.example.com",
            "https://iv.example.com/iv",
            "https://iv.example.com?a=b",
            "https://chris@iv.example.com",
        ] {
            assert!(Hosted::new(url, issuer).is_err(), "{url}");
        }
        assert!(Hosted::new("https://iv.example.com", "http://login.example.com").is_err());
    }

    #[test]
    fn test_bearer_takes_exactly_one_token() {
        let headers = |values: &[&'static str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(
                    header::AUTHORIZATION,
                    header::HeaderValue::from_static(value),
                );
            }
            headers
        };
        assert_eq!(bearer(&headers(&["bearer abc"])), Some("abc"));
        for refused in [
            &[][..],
            &["abc"],
            &["Basic abc"],
            &["Bearer "],
            &["Bearer a", "Bearer b"],
        ] {
            assert_eq!(bearer(&headers(refused)), None, "{refused:?}");
        }
    }
}
