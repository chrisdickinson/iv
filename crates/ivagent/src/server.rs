//! A harness as a server: clients make export instances of the image it runs
//! and call into them, over a connection that needn't last as long as they
//! do.
//!
//! [`Host`] is the harness's end, and [`Client`] a client's. They're joined by
//! a [`Link`]: in one process, a [`pair`] of them, or a WebSocket ([`listen`]
//! and [`dial`]). To other MCP clients, a harness is an MCP server, whose tools
//! are the image's exports.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use axum::Router;
use axum::extract::ws::{self, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Json, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, header, request};
use axum::response::Response;
use axum::routing::{any, post};
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

pub mod client;
mod exports;
pub mod host;
pub mod protocol;
pub mod work;

use crate::mcp;
use exports::Exports;

pub use client::{Client, Notices};
pub use host::{Host, Identity, Options, Resumed};
pub use work::{KeptInstance, Left, WorkStore};

/// Where a harness serves its clients.
pub const PATH: &str = "/iv";

/// How many messages wait to be sent before whoever sends the next waits too.
const QUEUE: usize = 256;

/// The largest message: a session's whole transcript, images and all.
const MESSAGE_LIMIT: usize = 256 * 1024 * 1024;

/// One end of a connection between a client and a harness, carrying JSON-RPC
/// messages. Dropping it hangs up.
pub struct Link {
    pub(crate) sender: mpsc::Sender<Value>,
    pub(crate) receiver: mpsc::Receiver<Value>,
    /// Whether the connection failed, rather than the other end hanging up.
    /// It's known once `receiver` ends.
    pub(crate) dropped: Arc<AtomicBool>,
}

/// Returns the two ends of a connection within the process.
pub fn pair() -> (Link, Link) {
    let (to_host, from_client) = mpsc::channel(QUEUE);
    let (to_client, from_host) = mpsc::channel(QUEUE);
    let client = Link {
        sender: to_host,
        receiver: from_host,
        dropped: Arc::default(),
    };
    let host = Link {
        sender: to_client,
        receiver: from_client,
        dropped: Arc::default(),
    };
    (client, host)
}

impl Host {
    /// Connects a client in this process, named `name`, as `identity`.
    pub async fn connect(
        self: &Arc<Self>,
        identity: Identity,
        name: &str,
    ) -> anyhow::Result<(Client, Notices)> {
        let (client, host) = pair();
        tokio::spawn(self.clone().serve(identity, host));
        Client::connect(client, name).await
    }
}

// MARK: WebSockets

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

/// Serves `host` to clients that connect to `listener`, from [`listen`]: its
/// own at [`PATH`], and MCP's at [`mcp::server::PATH`].
pub async fn serve(listener: TcpListener, host: Arc<Host>) -> std::io::Result<()> {
    let mcp = post(answer).layer(DefaultBodyLimit::max(mcp::server::BODY_LIMIT));
    let router = Router::new()
        .route(PATH, any(upgrade))
        .route(mcp::server::PATH, mcp)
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

async fn answer(
    identity: Identity,
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    mcp::server::answer(Arc::new(Exports::new(host, identity)), &headers, message).await
}

async fn upgrade(
    identity: Identity,
    State(host): State<Arc<Host>>,
    socket: WebSocketUpgrade,
) -> Response {
    socket
        .max_message_size(MESSAGE_LIMIT)
        .max_frame_size(MESSAGE_LIMIT)
        .on_upgrade(move |socket| {
            let link = carry(
                socket,
                |text| ws::Message::Text(text.into()),
                |message| match message {
                    ws::Message::Text(text) => Frame::Text(text.as_str().to_owned()),
                    ws::Message::Close(_) => Frame::Close,
                    _ => Frame::Other,
                },
            );
            host.serve(identity, link)
        })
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

/// Connects to the harness served at `url`, e.g. `ws://127.0.0.1:4100`.
pub async fn dial(url: &str) -> anyhow::Result<Link> {
    let mut url = Url::parse(url).with_context(|| format!("`{url}` isn't a URL"))?;
    anyhow::ensure!(url.scheme() == "ws", "`{url}` isn't a `ws://` URL");
    if url.path() == "/" {
        url.set_path(PATH);
    }
    let addresses = url.socket_addrs(|| None)?;
    // Nothing on the way is encrypted, and the harness serves only its own
    // machine.
    anyhow::ensure!(
        addresses.iter().all(|address| address.ip().is_loopback()),
        "`{url}` isn't on this machine"
    );
    let stream = TcpStream::connect(&*addresses)
        .await
        .with_context(|| format!("connecting to {url} (is `ivsrv serve` running?)"))?;
    stream.set_nodelay(true)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MESSAGE_LIMIT))
        .max_frame_size(Some(MESSAGE_LIMIT));
    let (socket, _) =
        tokio_tungstenite::client_async_with_config(url.as_str(), stream, Some(config))
            .await
            .with_context(|| format!("connecting to {url}"))?;
    Ok(carry(
        socket,
        |text| tungstenite::Message::Text(text.into()),
        |message| match message {
            tungstenite::Message::Text(text) => Frame::Text(text.as_str().to_owned()),
            tungstenite::Message::Close(_) => Frame::Close,
            _ => Frame::Other,
        },
    ))
}

/// What a socket's message is.
enum Frame {
    Text(String),
    /// The other end is hanging up. A connection that ends without one failed.
    Close,
    /// Pings and the like, which are the socket's own.
    Other,
}

/// Returns an end of a connection whose messages `socket` carries, each as
/// text, until either side hangs up.
fn carry<S, M, E>(
    socket: S,
    write: impl Fn(String) -> M + Send + 'static,
    read: impl Fn(M) -> Frame + Send + 'static,
) -> Link
where
    S: Stream<Item = Result<M, E>> + Sink<M> + Send + 'static,
    M: Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let (near, far) = pair();
    let (mut sink, mut stream) = socket.split();
    let Link {
        sender,
        mut receiver,
        ..
    } = far;
    let dropped = near.dropped.clone();
    tokio::spawn(async move {
        while let Some(message) = receiver.recv().await {
            if sink.send(write(message.to_string())).await.is_err() {
                return;
            }
        }
        let _ = sink.close().await;
    });
    tokio::spawn(async move {
        loop {
            // The socket may be quiet when this side hangs up.
            let message = tokio::select! {
                message = stream.next() => message,
                () = sender.closed() => return,
            };
            let text = match message.map(|message| message.map(&read)) {
                Some(Ok(Frame::Text(text))) => text,
                Some(Ok(Frame::Other)) => continue,
                Some(Ok(Frame::Close)) => return,
                failed => {
                    if let Some(Err(error)) = failed {
                        tracing::debug!(%error, "a connection failed");
                    }
                    dropped.store(true, Ordering::Release);
                    return;
                }
            };
            match serde_json::from_str(&text) {
                Ok(message) => {
                    if sender.send(message).await.is_err() {
                        return;
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "hanging up on a message that isn't JSON");
                    return;
                }
            }
        }
    });
    near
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
