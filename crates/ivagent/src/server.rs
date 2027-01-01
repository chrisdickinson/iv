//! A harness served to clients, which may come and go while it runs.
//!
//! A [`Host`] runs a linked harness and answers its clients over MCP: what the
//! image exports at [`EXPORTS`], for anyone, and the rest of what ivtui does at
//! [`CONTROL`]. No connection lasts from one request to the next, except that an
//! instance tells each client attached to it what happens there for as long as
//! the client listens. A [`Client`] makes those one connection, whether it's in
//! the same process or reaches the harness over HTTP.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequestParts, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, header, request};
use axum::response::{Json, Response};
use axum::routing::post;
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;
use tokio::net::TcpListener;
use url::Url;

mod access;
pub mod client;
mod controls;
mod exports;
pub mod host;
pub mod protocol;
mod tasks;
pub mod work;

use crate::address::Side;
use crate::mcp;
use crate::mcp::stateless::{Answer, Channel, Http};
use access::Access;
use controls::Controls;
use exports::Exports;

pub use client::{Client, Notices};
pub use host::{Host, Identity, Options, Resumed};
pub use work::{Lost, MemoryWork, WorkStore};

/// Where a harness serves what its image exports.
pub const EXPORTS: &str = mcp::server::PATH;

/// Where it serves what ivtui does besides calling those, apart from them so
/// that a model given the exports isn't given this.
pub const CONTROL: &str = "/control";

/// What a harness serves, each at its own address.
#[derive(Clone, Copy, Debug)]
enum Served {
    Exports,
    Control,
}

impl Served {
    /// Answers `message`, which `identity` posted with `headers`.
    async fn answer(
        self,
        host: Arc<Host>,
        identity: Identity,
        headers: &HeaderMap,
        message: Value,
    ) -> Response {
        let access = Access { host, identity };
        let handler: Arc<dyn mcp::server::Handler> = match self {
            Self::Exports => Arc::new(Exports::new(access, Side::Image)),
            Self::Control => Arc::new(Controls::new(access)),
        };
        mcp::server::answer(handler, headers, message).await
    }
}

// MARK: In the same process

/// Reaches a host in this process, as `identity`.
struct Here {
    host: Arc<Host>,
    identity: Identity,
    served: Served,
}

#[async_trait]
impl Channel for Here {
    async fn post(&self, headers: HeaderMap, message: Value) -> anyhow::Result<Answer> {
        let (host, identity) = (self.host.clone(), self.identity.clone());
        let response = self.served.answer(host, identity, &headers, message).await;
        let (parts, body) = response.into_parts();
        let body = body.into_data_stream();
        Ok(Answer {
            status: parts.status,
            headers: parts.headers,
            body: body
                .map_ok(|part| part.to_vec())
                .map_err(Into::into)
                .boxed(),
        })
    }
}

impl Host {
    /// Connects a client in this process, named `name`, as `identity`.
    pub async fn connect(
        self: &Arc<Self>,
        identity: Identity,
        name: &str,
    ) -> anyhow::Result<(Client, Notices)> {
        let here = |served| Here {
            host: self.clone(),
            identity: identity.clone(),
            served,
        };
        Client::connect(here(Served::Exports), here(Served::Control), name).await
    }
}

// MARK: HTTP

/// Binds `address` for [`serve`]. It has to be this machine's own: the
/// harness authenticates no one, and takes every client for the local user.
pub async fn listen(address: SocketAddr) -> anyhow::Result<TcpListener> {
    anyhow::ensure!(
        address.ip().is_loopback(),
        "{address} can be reached from other machines, and there's no way to log in yet; use a \
         loopback address, e.g. 127.0.0.1:{}",
        address.port()
    );
    TcpListener::bind(address)
        .await
        .with_context(|| format!("listening on {address}"))
}

/// Serves `host` to clients that connect to `listener`, from [`listen`], at
/// [`EXPORTS`] and [`CONTROL`].
pub async fn serve(listener: TcpListener, host: Arc<Host>) -> std::io::Result<()> {
    let at = |served: Served| {
        let answer = async move |identity: Identity,
                                 State(host): State<Arc<Host>>,
                                 headers: HeaderMap,
                                 Json(message): Json<Value>| {
            served.answer(host, identity, &headers, message).await
        };
        post(answer).layer(DefaultBodyLimit::max(mcp::server::BODY_LIMIT))
    };
    let router = Router::new()
        .route(EXPORTS, at(Served::Exports))
        .route(CONTROL, at(Served::Control))
        .with_state(host);
    axum::serve(listener, router).await
}

/// Says who a request is from, whatever it's for. Every handler takes one, so
/// this is where logging in would go.
impl<S: Sync> FromRequestParts<S> for Identity {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let headers = &parts.headers;
        // Browsers let any page reach this machine, and name the page. A page
        // whose domain resolves here names that as the host.
        if headers.contains_key(header::ORIGIN) || !headers.get(header::HOST).is_some_and(loopback)
        {
            return Err((StatusCode::FORBIDDEN, "web pages can't use this server"));
        }
        Ok(Self::local())
    }
}

/// Whether a `Host` header names this machine as only it can.
fn loopback(host: &header::HeaderValue) -> bool {
    let Some(authority) = host.to_str().ok().and_then(|h| h.parse::<Authority>().ok()) else {
        return false;
    };
    let name = authority.host();
    let address = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost")
        || address
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Connects a client named `name` to the harness served at `url`, e.g.
/// `http://127.0.0.1:4100`.
pub async fn dial(url: &str, name: &str) -> anyhow::Result<(Client, Notices)> {
    let base = Url::parse(url).with_context(|| format!("`{url}` isn't a URL"))?;
    anyhow::ensure!(
        base.scheme() != "ws",
        "harnesses are served over HTTP now, so use `http{}`",
        url.trim_start_matches("ws")
    );
    anyhow::ensure!(base.scheme() == "http", "`{url}` isn't an `http://` URL");
    let host = base
        .host_str()
        .with_context(|| format!("`{url}` names no host"))?;
    let addresses = base.socket_addrs(|| None)?;
    // Nothing on the way is encrypted, and the harness serves only its own
    // machine.
    anyhow::ensure!(
        addresses.iter().all(|address| address.ip().is_loopback()),
        "`{url}` isn't on this machine"
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        // To those, whatever the name comes to mean.
        .resolve_to_addrs(host, &addresses)
        .build()?;
    let at = |path| {
        let url = base.join(path)?;
        anyhow::Ok(Http {
            client: client.clone(),
            url,
        })
    };
    let connected = Client::connect(at(EXPORTS)?, at(CONTROL)?, name).await;
    connected.with_context(|| format!("reaching the harness at {url} (is `ivsrv serve` running?)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_loopback_hosts_are_this_machine() {
        let host = |name: &'static str| loopback(&header::HeaderValue::from_static(name));
        for own in [
            "localhost:4100",
            "127.0.0.1:4100",
            "[::1]:4100",
            "LOCALHOST",
        ] {
            assert!(host(own), "{own}");
        }
        for other in ["example.com:4100", "localhost.example.com", "10.0.0.1", ""] {
            assert!(!host(other), "{other}");
        }
    }

    #[tokio::test]
    async fn test_listening_beyond_the_machine_is_refused() {
        let error = listen("0.0.0.0:0".parse().unwrap()).await.unwrap_err();
        assert!(error.to_string().contains("loopback"), "{error}");
    }
}
