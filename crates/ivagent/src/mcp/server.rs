//! Serving tools over MCP: the other end of a [`super::Client`].
//!
//! A [`Handler`] answers `tools/list` and `tools/call`; this module speaks
//! the protocol around it, over stdio or streamable HTTP. It keeps no
//! sessions, so a request may arrive on any connection. A request that's
//! cancelled, or whose connection drops, drops the handler's future.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use futures::stream;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::task::{AbortHandle, JoinSet};

use super::{PROTOCOL_VERSION, RpcError};

/// Where [`router`] serves MCP.
pub const PATH: &str = "/mcp";

/// How often a call still running sends a comment, so nothing between the
/// client and here takes a long build for an idle connection.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The largest request: `write_file` takes a whole file.
const BODY_LIMIT: usize = 64 * 1024 * 1024;

/// What a server offers. Requests and results are MCP's, as JSON, so one
/// server can pass on another's untouched.
#[async_trait]
pub trait Handler: Send + Sync {
    fn name(&self) -> &str;

    /// Checks that it's able to serve. A failure is the client's reason for
    /// not connecting.
    async fn initialize(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Answers `tools/list`.
    async fn list(&self, params: Value) -> anyhow::Result<Value>;

    /// Answers `tools/call`. An error fails the request; a tool's own
    /// failure is a [`tool_result`].
    async fn call(&self, params: Value) -> anyhow::Result<Value>;
}

/// Returns what a tool returned, or why it failed, as a `tools/call` result.
pub fn tool_result(result: anyhow::Result<Value>) -> Value {
    match result {
        Ok(value) => json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
        }),
        Err(error) => json!({
            "content": [{"type": "text", "text": format!("{error:#}")}],
            "isError": true,
        }),
    }
}

/// Returns a request's `_meta`, empty if it has none.
pub fn meta(params: &Value) -> Map<String, Value> {
    params
        .get("_meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Answers request `id`.
async fn respond(handler: &dyn Handler, id: Value, method: &str, params: Value) -> Value {
    let result = match method {
        "initialize" => handler.initialize().await.map(|()| {
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": handler.name(), "version": env!("CARGO_PKG_VERSION")},
            })
        }),
        "ping" => Ok(json!({})),
        "tools/list" => handler.list(params).await,
        "tools/call" => handler.call(params).await,
        _ => Err(RpcError {
            code: -32601,
            message: format!("`{method}` isn't supported"),
        }
        .into()),
    };
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => {
            // One passed on from another server keeps its code.
            let RpcError { code, message } = match error.downcast::<RpcError>() {
                Ok(error) => error,
                Err(error) => RpcError {
                    code: -32603,
                    message: format!("{error:#}"),
                },
            };
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

/// A message's method and params, and its id if it's a request. Responses
/// have no method, and are ignored: the server makes no requests.
fn read(mut message: Value) -> Option<(Option<Value>, String, Value)> {
    let method = message.get("method")?.as_str()?.to_owned();
    let params = message
        .get_mut("params")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    Some((message.get_mut("id").map(Value::take), method, params))
}

// MARK: Stdio

/// Serves `handler` over a pair of streams, a message per line, until the
/// input ends. Requests still running then are dropped.
pub async fn serve(
    handler: Arc<dyn Handler>,
    input: impl AsyncBufRead + Unpin,
    output: impl AsyncWrite + Send + Unpin + 'static,
) -> std::io::Result<()> {
    let output = Arc::new(Mutex::new(output));
    // By id, as JSON text: an id may be a number or a string.
    let running: Arc<SyncMutex<HashMap<String, AbortHandle>>> = Arc::default();
    let mut requests = JoinSet::new();
    let mut lines = input.lines();
    while let Some(line) = lines.next_line().await? {
        while requests.try_join_next().is_some() {}
        let Some((id, method, params)) = serde_json::from_str(&line).ok().and_then(read) else {
            tracing::debug!(%line, "ignoring a line that isn't a request");
            continue;
        };
        let Some(id) = id else {
            if method == "notifications/cancelled"
                && let Some(id) = params.get("requestId")
                && let Some(request) = lock(&running).remove(&id.to_string())
            {
                request.abort();
            }
            continue;
        };
        let key = id.to_string();
        let (handler, output, done) = (handler.clone(), output.clone(), running.clone());
        // Held until the request is listed, so it can't finish first.
        let mut listed = lock(&running);
        let request = requests.spawn(async move {
            let response = respond(handler.as_ref(), id.clone(), &method, params).await;
            // Unlisted before it's written, so a late cancellation can't
            // cut the line short.
            lock(&done).remove(&id.to_string());
            let mut output = output.lock().await;
            let written = async {
                output.write_all(format!("{response}\n").as_bytes()).await?;
                output.flush().await
            };
            if let Err(error) = written.await {
                tracing::debug!(%error, "writing a response");
            }
        });
        listed.insert(key, request);
    }
    Ok(())
}

fn lock<T>(mutex: &SyncMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

// MARK: Streamable HTTP

/// Returns a router serving `handler` at [`PATH`].
///
/// It authenticates no one: whoever serves it decides who can reach it. It
/// refuses requests from web pages, which could otherwise reach a server on
/// the user's own machine.
pub fn router(handler: Arc<dyn Handler>) -> Router {
    Router::new()
        .route(PATH, post(answer))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(handler)
}

async fn answer(
    State(handler): State<Arc<dyn Handler>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "web pages can't use this server").into_response();
    }
    let Some((id, method, params)) = read(message) else {
        return (StatusCode::BAD_REQUEST, "it isn't a JSON-RPC request").into_response();
    };
    // Dropping a request's connection cancels it, so there's nothing to do
    // for `notifications/cancelled`.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    if method != "tools/call" {
        return Json(respond(handler.as_ref(), id, &method, params).await).into_response();
    }
    let response = stream::once(async move {
        let response = respond(handler.as_ref(), id, &method, params).await;
        Ok::<_, Infallible>(Event::default().data(response.to_string()))
    });
    Sse::new(response)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE))
        .into_response()
}
