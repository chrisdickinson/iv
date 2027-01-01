//! Reaching a harness over HTTP, and logging in to one that's hosted.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures::StreamExt;
use reqwest::redirect;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use url::Url;

use crate::attach::Scope;
use crate::mcp::oauth::{self, Browser, Credential, OAuth, SystemBrowser};
use crate::mcp::stateless::{Answer, Channel, Http};

use super::login::METADATA;
use super::{CONTROL, Client, EXPORTS, Notices};

/// The harness wants a login, and there's none, or it's run out.
#[derive(Debug, Error)]
#[error("you need to log in: run `ivcli login --server {0}`")]
pub struct LoggedOut(String);

/// The harness knows who this is, and won't have them. It says why.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct NotAllowed(String);

/// Where a harness is served, and the login kept for it.
#[derive(Clone, Debug)]
pub struct Reach {
    /// As it was given.
    url: String,
    base: Url,
    /// Where logins are kept, if not where iv keeps the others.
    store: Option<PathBuf>,
}

impl Reach {
    /// Returns the harness at `url`: `https`, or `http` if it's on this machine,
    /// e.g. `http://127.0.0.1:4100`.
    pub fn new(url: &str) -> anyhow::Result<Self> {
        let base = Url::parse(url).with_context(|| format!("`{url}` isn't a URL"))?;
        anyhow::ensure!(
            base.scheme() != "ws",
            "harnesses are served over HTTP now, so use `http{}`",
            url.trim_start_matches("ws")
        );
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https"),
            "`{url}` isn't an `https://` URL, or an `http://` one"
        );
        anyhow::ensure!(base.has_host(), "`{url}` names no host");
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            base,
            store: None,
        })
    }

    /// Keeps logins in `store`.
    pub fn keeping(self, store: PathBuf) -> Self {
        let store = Some(store);
        Self { store, ..self }
    }

    /// Connects a client named `name`, with the login that's kept, if any. That
    /// never asks for one: it fails with [`LoggedOut`].
    pub async fn dial(&self, name: &str) -> anyhow::Result<(Client, Notices)> {
        let http = self.http()?;
        let credential = self.credential(&http, None, Arc::new(SystemBrowser::default()))?;
        let at = |path| {
            anyhow::Ok(Carrying {
                http: Http {
                    client: http.clone(),
                    url: self.base.join(path)?,
                },
                credential: credential.clone(),
                url: self.url.clone(),
            })
        };
        let connected = Client::connect(at(EXPORTS)?, at(CONTROL)?, name).await;
        connected.map_err(|error| {
            if error.is::<LoggedOut>() || error.is::<NotAllowed>() {
                return error;
            }
            let url = &self.url;
            error.context(format!(
                "reaching the harness at {url} (is `ivsrv serve` running?)"
            ))
        })
    }

    /// Logs in with `browser`, unless the login that's kept will do, and
    /// connects a client named `name`. `client` is what the provider calls iv,
    /// if the harness doesn't say.
    pub async fn login(
        &self,
        name: &str,
        client: Option<String>,
        browser: Arc<dyn Browser>,
    ) -> anyhow::Result<(Client, Notices)> {
        match self.dial(name).await {
            // Someone who isn't allowed may want to be someone else.
            Err(error) if error.is::<LoggedOut>() || error.is::<NotAllowed>() => {}
            result => return result,
        }
        let http = self.http()?;
        let credential = self
            .credential(&http, client, browser)?
            .with_context(|| format!("`{}` isn't `https`, so a login isn't safe", self.url))?;
        self.check_name(&http).await?;
        credential.log_in().await?;
        self.dial(name).await
    }

    /// Checks that the harness goes by the name it's being reached with: tokens
    /// are for that, so one for any other wouldn't do.
    async fn check_name(&self, http: &reqwest::Client) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Named {
            resource: String,
        }
        let url = self.base.join(&format!("{METADATA}{CONTROL}"))?;
        let response = http.get(url).send().await?.error_for_status();
        let response = response.context("the harness doesn't say how to log in")?;
        let Named { resource } = response.json().await.context("reading how to log in")?;
        let own = self.base.join(CONTROL)?;
        let called = resource.strip_suffix(CONTROL).unwrap_or(&resource);
        anyhow::ensure!(
            resource == own.as_str(),
            "the harness at {} goes by {called}, so log in to that: `ivcli login --server {called}`",
            self.url
        );
        Ok(())
    }

    fn http(&self) -> anyhow::Result<reqwest::Client> {
        // Nothing it asks is served elsewhere, and a login isn't to be sent
        // there.
        let client = reqwest::Client::builder().redirect(redirect::Policy::none());
        if self.base.scheme() == "https" {
            return Ok(client.build()?);
        }
        let host = self.base.host_str().unwrap_or_default();
        let addresses = self.base.socket_addrs(|| None)?;
        // Nothing on the way is encrypted.
        anyhow::ensure!(
            addresses.iter().all(|address| address.ip().is_loopback()),
            "`{}` isn't on this machine, so it has to be `https`",
            self.url
        );
        // To those, whatever the name comes to mean.
        let client = client.no_proxy().resolve_to_addrs(host, &addresses);
        Ok(client.build()?)
    }

    /// Returns the login that's kept, which is for everything the harness
    /// serves. There's none for a URL it wouldn't be safe with.
    fn credential(
        &self,
        http: &reqwest::Client,
        client_id: Option<String>,
        browser: Arc<dyn Browser>,
    ) -> anyhow::Result<Option<Arc<Credential>>> {
        if !oauth::secure(&self.base) {
            return Ok(None);
        }
        let url = self.base.join(CONTROL)?;
        let config = OAuth {
            client_id,
            store: self.store.clone(),
            ..OAuth::default()
        };
        // The provider is asked with it too, which may be by way of a proxy.
        let http = match self.base.scheme() {
            "https" => http.clone(),
            _ => reqwest::Client::builder()
                .redirect(redirect::Policy::none())
                .build()?,
        };
        let credential = Credential::new(http, url.as_str(), config, &Scope::Runner, browser)?;
        Ok(Some(Arc::new(credential)))
    }
}

/// Posts to a harness with the login that's kept for it.
struct Carrying {
    http: Http,
    credential: Option<Arc<Credential>>,
    url: String,
}

impl Carrying {
    async fn send(
        &self,
        mut headers: HeaderMap,
        message: Value,
        token: Option<&str>,
    ) -> anyhow::Result<Answer> {
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        self.http.post(headers, message).await
    }
}

#[async_trait]
impl Channel for Carrying {
    async fn post(&self, headers: HeaderMap, message: Value) -> anyhow::Result<Answer> {
        let credential = self.credential.as_ref();
        let token = match credential {
            Some(credential) => credential.token().await,
            None => None,
        };
        let sent = self.send(headers.clone(), message.clone(), token.as_deref());
        let mut answer = sent.await?;
        if answer.status == StatusCode::UNAUTHORIZED
            && let (Some(credential), Some(token)) = (credential, token)
            && let Some(renewed) = credential.renewed(&token).await
        {
            answer = self.send(headers, message, Some(&renewed)).await?;
        }
        match answer.status {
            StatusCode::UNAUTHORIZED => Err(LoggedOut(self.url.clone()).into()),
            StatusCode::FORBIDDEN => {
                let mut said = Vec::new();
                while let Some(part) = answer.body.next().await {
                    said.extend(part?);
                }
                let said = String::from_utf8_lossy(&said).chars().take(500).collect();
                Err(NotAllowed(said).into())
            }
            _ => Ok(answer),
        }
    }
}
