//! A harness served to clients, which may come and go while it runs.
//!
//! A [`Host`] runs a linked harness and answers its clients over MCP: what the
//! image exports at [`EXPORTS`], for anyone, and the rest of what ivtui does at
//! [`CONTROL`]. No connection lasts from one request to the next, except that an
//! instance tells each client attached to it what happens there for as long as
//! the client listens. A [`Client`] makes those one connection, whether it's in
//! the same process or reaches the harness over HTTP.
//!
//! Who a client is depends on the [`Mode`] of the server: whoever runs it, or
//! someone who logged in.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use axum::Router;
use axum::extract::{DefaultBodyLimit, FromRequest, Request};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use futures::{StreamExt, TryStreamExt};
use serde_json::Value;
use tokio::net::TcpListener;
use url::Url;

mod access;
pub mod client;
mod controls;
mod exports;
pub mod host;
mod login;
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
pub use login::{Hosted, Identities, Login};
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
    fn path(self) -> &'static str {
        match self {
            Self::Exports => EXPORTS,
            Self::Control => CONTROL,
        }
    }

    /// Returns what a login can be for and be let into this. One for what ivtui
    /// does is let into all of it. A model's client logs in to the exports, and
    /// can do no more than call them.
    fn entry(self) -> &'static [Self] {
        match self {
            Self::Exports => &[Self::Exports, Self::Control],
            Self::Control => &[Self::Control],
        }
    }

    /// Answers `message`, posted with `headers`, for whoever has `access`.
    async fn answer(self, access: Access, headers: &HeaderMap, message: Value) -> Response {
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
        let access = Access {
            host: self.host.clone(),
            identity: self.identity.clone(),
            pass: None,
        };
        let response = self.served.answer(access, &headers, message).await;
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

/// Whose a server's clients are. It's for the whole server, and never told from
/// where a connection is from: behind a proxy, they're all from this machine.
#[derive(Clone)]
pub enum Mode {
    /// Everyone who can connect is the local user.
    Local,
    /// Everyone logs in.
    Hosted(Arc<Login>),
}

/// An address that's bound for [`serve`], and how clients are let in there.
pub struct Listener {
    socket: TcpListener,
    mode: Mode,
}

impl Listener {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }
}

/// Binds `address`. With [`Mode::Local`] it has to be this machine's own, since
/// that authenticates no one.
pub async fn listen(address: SocketAddr, mode: Mode) -> anyhow::Result<Listener> {
    anyhow::ensure!(
        address.ip().is_loopback() || matches!(mode, Mode::Hosted(_)),
        "{address} can be reached from other machines, and nobody has to log in; use a loopback \
         address, e.g. 127.0.0.1:{}, or have them log in with a `serve` in the runner",
        address.port()
    );
    let socket = TcpListener::bind(address)
        .await
        .with_context(|| format!("listening on {address}"))?;
    Ok(Listener { socket, mode })
}

/// Serves `host` to clients that connect to `listener`, at [`EXPORTS`] and
/// [`CONTROL`].
pub async fn serve(listener: Listener, host: Arc<Host>) -> std::io::Result<()> {
    let Listener { socket, mode } = listener;
    let mut router = Router::new();
    for served in [Served::Exports, Served::Control] {
        let (host, door) = (host.clone(), mode.clone());
        let answer = async move |request: Request| {
            // First, so nobody else can have it read what they send.
            let access = match door.admit(host, served, request.headers()).await {
                Ok(access) => access,
                Err(refused) => return *refused,
            };
            let headers = request.headers().clone();
            match Json::<Value>::from_request(request, &()).await {
                Ok(Json(message)) => served.answer(access, &headers, message).await,
                Err(unreadable) => unreadable.into_response(),
            }
        };
        let answering = post(answer).layer(DefaultBodyLimit::max(mcp::server::BODY_LIMIT));
        router = router.route(served.path(), answering);
        if let Mode::Hosted(login) = &mode {
            let metadata = login.hosted.metadata(served);
            let path = format!("{}{}", login::METADATA, served.path());
            router = router.route(&path, get(async move || Json(metadata)));
        }
    }
    axum::serve(socket, router).await
}

impl Mode {
    /// Returns what whoever sent a request for `served` with `headers` may do,
    /// or the answer that refuses them. Every request goes through this.
    async fn admit(
        &self,
        host: Arc<Host>,
        served: Served,
        headers: &HeaderMap,
    ) -> Result<Access, Box<Response>> {
        let web = (StatusCode::FORBIDDEN, "web pages can't use this server");
        if headers.contains_key(header::ORIGIN) {
            return Err(web.into_response().into());
        }
        match self {
            // Browsers let any page reach this machine, and name the page. A
            // page whose domain resolves here names that as the host.
            Self::Local if !headers.get(header::HOST).is_some_and(loopback) => {
                Err(web.into_response().into())
            }
            Self::Local => Ok(Access {
                host,
                identity: Identity::local(),
                pass: None,
            }),
            Self::Hosted(login) => match login.admit(served, headers).await {
                Ok((owner, pass)) => Ok(Access {
                    host,
                    identity: Identity {
                        actor: owner.clone(),
                        owner,
                    },
                    pass: Some(pass),
                }),
                Err(refused) => Err(refused.answer(&login.hosted, served).into()),
            },
        }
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
        let error = listen("0.0.0.0:0".parse().unwrap(), Mode::Local).await;
        let error = error.err().unwrap();
        assert!(error.to_string().contains("loopback"), "{error}");
    }
}
