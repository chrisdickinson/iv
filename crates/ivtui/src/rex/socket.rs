//! A client for the Rex server's control API: JSON messages over a
//! WebSocket, on the Unix socket `$REX_SERVER` names.
//!
//! Rex documents the methods (`rex api list`), but not this framing, which is
//! as its own CLI speaks it. The subprotocol and `API_REVISION` name what's
//! spoken here.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

const PROTOCOL: &str = "rex.control.v1";

/// The revision of Rex's control API this was written against.
const API_REVISION: u64 = 16;

/// How long connecting, or one call, may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A connection to a Rex server. Calls are made one at a time.
pub(super) struct Connection {
    socket: WebSocketStream<UnixStream>,
    calls: u64,
}

impl Connection {
    /// Connects to `address`, as `$REX_SERVER` gives it.
    pub(super) async fn open(address: &str) -> anyhow::Result<Self> {
        let path = path(address)?;
        within("connecting", async {
            let stream = UnixStream::connect(&path)
                .await
                .with_context(|| format!("connecting to Rex at `{}`", path.display()))?;
            let mut request = "ws://rex/api/control".into_client_request()?;
            request
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", HeaderValue::from_static(PROTOCOL));
            let (socket, _) = tokio_tungstenite::client_async(request, stream)
                .await
                .context("Rex refused the connection")?;
            let mut connection = Self { socket, calls: 0 };
            connection
                .send(&json!({
                    "type": "hello",
                    "client": {
                        "kind": "cli",
                        "platform": if cfg!(target_os = "macos") { "macos" } else { "linux" },
                        "name": "iv",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "api_revision": API_REVISION,
                }))
                .await?;
            let welcome = connection.receive().await?;
            anyhow::ensure!(
                welcome["type"] == "welcome",
                "Rex answered `hello` with `{}`",
                welcome["type"]
            );
            Ok(connection)
        })
        .await
    }

    /// Calls `method`, and returns its result.
    pub(super) async fn call(&mut self, method: &str, payload: Value) -> anyhow::Result<Value> {
        self.calls += 1;
        let id = format!("iv-{}", self.calls);
        within(method, async {
            self.send(&json!({
                "type": "request",
                "id": id,
                "method": method,
                "payload": payload,
            }))
            .await?;
            loop {
                let mut message = self.receive().await?;
                // Events, and the answer to a call that was given up on.
                if message["type"] != "response" || message["id"] != id.as_str() {
                    continue;
                }
                if let Some(error) = message.get("error") {
                    let error = error["message"].as_str().unwrap_or("unknown error");
                    anyhow::bail!("Rex's `{method}` failed: {error}");
                }
                return Ok(message["payload"].take());
            }
        })
        .await
    }

    async fn send(&mut self, message: &Value) -> anyhow::Result<()> {
        let message = Message::text(message.to_string());
        Ok(self.socket.send(message).await?)
    }

    async fn receive(&mut self) -> anyhow::Result<Value> {
        loop {
            match self.socket.next().await {
                Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
                Some(Ok(Message::Close(_))) | None => anyhow::bail!("Rex closed the connection"),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.into()),
            }
        }
    }
}

async fn within<T>(
    doing: &str,
    future: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|_| anyhow::anyhow!("Rex didn't answer within {TIMEOUT:?} ({doing})"))?
}

/// The socket `address`, a `unix://` URL, names.
fn path(address: &str) -> anyhow::Result<PathBuf> {
    let path = address
        .strip_prefix("unix://")
        .with_context(|| format!("`{address}` isn't a Unix socket (`unix://…`)"))?;
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .with_context(|| format!("`{address}` isn't UTF-8"))?;
    Ok(PathBuf::from(path.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_addresses_are_percent_encoded_unix_urls() {
        assert_eq!(
            path("unix:///Users/a/Application%20Support/rex/server.sock").unwrap(),
            PathBuf::from("/Users/a/Application Support/rex/server.sock")
        );
        assert!(path("https://devbox:7391").is_err());
    }

    /// Answers one connection as Rex does, with an event before the result.
    #[tokio::test]
    async fn test_calls_skip_events_and_report_errors() {
        let dir = std::env::temp_dir().join(format!("iv-rex-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            #[expect(clippy::result_large_err, reason = "tungstenite's callback type")]
            let accept = |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                          mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                assert_eq!(request.uri().path(), "/api/control");
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    request.headers()["Sec-WebSocket-Protocol"].clone(),
                );
                Ok(response)
            };
            let mut rex = tokio_tungstenite::accept_hdr_async(stream, accept)
                .await
                .unwrap();
            while let Some(Ok(Message::Text(text))) = rex.next().await {
                let message: Value = serde_json::from_str(&text).unwrap();
                let replies = match message["method"].as_str() {
                    None => vec![json!({"type": "welcome"})],
                    Some("good") => vec![
                        json!({"type": "event", "seq": 1, "payload": {}}),
                        json!({"type": "response", "id": message["id"], "payload": {"ok": 1}}),
                    ],
                    Some(_) => vec![json!({
                        "type": "response", "id": message["id"], "error": {"message": "no handler"},
                    })],
                };
                for reply in replies {
                    rex.send(Message::text(reply.to_string())).await.unwrap();
                }
            }
        });
        let mut connection = Connection::open(&format!("unix://{}", socket.display()))
            .await
            .unwrap();
        let good = connection.call("good", json!({})).await.unwrap();
        assert_eq!(good, json!({"ok": 1}));
        let bad = connection.call("bad", json!({})).await.unwrap_err();
        assert!(bad.to_string().contains("no handler"), "{bad}");
        drop(connection);
        server.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
