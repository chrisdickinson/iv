//! Serving tools over MCP: the other end of a [`super::Client`].
//!
//! A [`Handler`] answers `tools/list` and `tools/call`; this module speaks
//! the protocol around it, over stdio or streamable HTTP. It keeps no
//! sessions, so a request may arrive on any connection. A request that's
//! cancelled, or whose connection drops, drops the handler's future.
//!
//! Over HTTP it speaks two versions: [`PROTOCOL_VERSION`], which begins with
//! `initialize`, and [`STATELESS_VERSION`], whose requests each say who they're
//! from. Over stdio it speaks only the first, and a client that asks for the
//! other falls back.
//!
//! A call that asks for progress is told of it: over stdio, what its tool
//! writes as it's written, so a job's output can be read before it ends; over
//! HTTP, whatever the handler tells its [`Progress`].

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
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::{StreamExt, stream};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio::task::{AbortHandle, JoinSet};

use crate::jobs::{self, Output};

use super::{PROTOCOL_VERSION, RpcError};

/// The version whose requests carry what `initialize` used to settle.
pub const STATELESS_VERSION: &str = "2026-07-28";

/// Where [`router`] serves MCP.
pub const PATH: &str = "/mcp";

/// How often a call still running sends a comment, so nothing between the
/// client and here takes a long build for an idle connection.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// The largest request: `write_file` takes a whole file.
pub(crate) const BODY_LIMIT: usize = 64 * 1024 * 1024;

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

    /// Answers a `tools/call` whose client asked for progress, over HTTP. A
    /// handler with none to tell needn't implement it.
    async fn call_telling(&self, params: Value, _progress: Progress) -> anyhow::Result<Value> {
        self.call(params).await
    }
}

/// Tells a client how its call is going, until the call is answered.
pub struct Progress {
    token: Value,
    sender: mpsc::UnboundedSender<Value>,
}

impl Progress {
    /// Tells the client that `message` is how it's going, for a person to
    /// read, with `meta` as the notification's `_meta`. `progress` must be more
    /// than it was the last time.
    pub fn tell(&self, progress: usize, message: &str, meta: Value) {
        let params = json!({
            "progressToken": self.token,
            "progress": progress,
            "message": message,
            "_meta": meta,
        });
        // A client that hung up has no use for it.
        let _ = self.sender.send(progress_notification(params));
    }
}

fn progress_notification(params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": params})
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
    response(id, result(handler, method, params, None).await)
}

/// Returns the result of a request.
async fn result(
    handler: &dyn Handler,
    method: &str,
    params: Value,
    progress: Option<Progress>,
) -> Result<Value, RpcError> {
    let result = match method {
        "initialize" => handler.initialize().await.map(|()| {
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": server_info(handler),
            })
        }),
        "ping" => Ok(json!({})),
        "tools/list" => handler.list(params).await,
        "tools/call" => match progress {
            Some(progress) => handler.call_telling(params, progress).await,
            None => handler.call(params).await,
        },
        _ => Err(RpcError {
            code: -32601,
            message: format!("`{method}` isn't supported"),
        }
        .into()),
    };
    // One passed on from another server keeps its code.
    result.map_err(|error| match error.downcast::<RpcError>() {
        Ok(error) => error,
        Err(error) => RpcError {
            code: -32603,
            message: format!("{error:#}"),
        },
    })
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(RpcError { code, message }) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

/// Answers request `id` as [`respond`] does, writing to `output` what it
/// writes meanwhile, as progress of `token`.
async fn respond_with_progress(
    handler: &dyn Handler,
    id: Value,
    method: &str,
    params: Value,
    token: Value,
    output: &Mutex<impl AsyncWrite + Unpin>,
) -> std::io::Result<Value> {
    let sink = Arc::new(Output::default());
    let mut sent = 0;
    let mut progress = async || {
        let message = sink.advance(&mut sent);
        if message.is_empty() {
            return Ok(());
        }
        let params = json!({"progressToken": token, "progress": sent, "message": message});
        write(output, &progress_notification(params)).await
    };
    let response = jobs::capture(sink.clone(), respond(handler, id, method, params));
    let mut response = std::pin::pin!(response);
    loop {
        tokio::select! {
            response = &mut response => {
                progress().await?;
                return Ok(response);
            }
            () = sink.written() => progress().await?,
        }
    }
}

async fn write(output: &Mutex<impl AsyncWrite + Unpin>, message: &Value) -> std::io::Result<()> {
    let mut output = output.lock().await;
    output.write_all(format!("{message}\n").as_bytes()).await?;
    output.flush().await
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
            let token = params.pointer("/_meta/progressToken").cloned();
            let handler = handler.as_ref();
            let key = id.to_string();
            let written = async {
                let response = match token {
                    Some(token) => {
                        respond_with_progress(handler, id, &method, params, token, &output).await?
                    }
                    None => respond(handler, id, &method, params).await,
                };
                // Unlisted before it's written, so a late cancellation can't
                // cut the line short.
                lock(&done).remove(&key);
                write(&output, &response).await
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
        .route(PATH, post(receive))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(handler)
}

async fn receive(
    State(handler): State<Arc<dyn Handler>>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    if headers.contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "web pages can't use this server").into_response();
    }
    answer(handler, &headers, message).await
}

/// Answers `message`, posted with `headers` by a client that may use
/// `handler`.
pub(crate) async fn answer(
    handler: Arc<dyn Handler>,
    headers: &HeaderMap,
    message: Value,
) -> Response {
    let Some((id, method, params)) = read(message) else {
        return (StatusCode::BAD_REQUEST, "it isn't a JSON-RPC request").into_response();
    };
    // Dropping a request's connection cancels it, so there's nothing to do
    // for `notifications/cancelled`.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let era = match Era::of(headers, &method, &params) {
        Ok(era) => era,
        Err(refusal) => return refusal.respond(id),
    };
    if method != "tools/call" {
        let result = era.result(handler.as_ref(), &method, params).await;
        // A client of the other version takes any other status than success
        // for the server's not being there.
        let status = match (era, &result) {
            (Era::Stateless, Err(RpcError { code: -32601, .. })) => StatusCode::NOT_FOUND,
            _ => StatusCode::OK,
        };
        return (status, Json(response(id, result))).into_response();
    }
    let (sender, mut told) = mpsc::unbounded_channel();
    let progress = params
        .pointer("/_meta/progressToken")
        .cloned()
        .map(|token| Progress {
            token,
            sender: sender.clone(),
        });
    // It answers through the same channel, so the answer comes after all its
    // progress, and ends the stream.
    let call = stream::once(async move {
        let result = result(handler.as_ref(), &method, params, progress).await;
        let result = result.map(|result| era.mark(handler.as_ref(), &method, result));
        let _ = sender.send(response(id, result));
    });
    let events = stream::select(
        stream::poll_fn(move |cx| told.poll_recv(cx)).map(Some),
        call.map(|()| None),
    )
    .filter_map(async |message| message)
    .map(|message| Ok::<_, Infallible>(Event::default().data(message.to_string())));
    let events = Sse::new(events).keep_alive(KeepAlive::new().interval(KEEP_ALIVE));
    // Keeps a proxy from holding events back.
    ([("x-accel-buffering", "no")], events).into_response()
}

/// Which version of the protocol a request over HTTP is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Era {
    /// [`PROTOCOL_VERSION`], or whatever a client asked for in `initialize`.
    Initialized,
    /// [`STATELESS_VERSION`].
    Stateless,
}

/// Why a request that says its version is refused.
struct Refusal {
    error: RpcError,
    data: Option<Value>,
}

impl Refusal {
    fn new(code: i64, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            error: RpcError { code, message },
            data: None,
        }
    }

    fn respond(self, id: Value) -> Response {
        let mut response = response(id, Err(self.error));
        if let Some(data) = self.data {
            response["error"]["data"] = data;
        }
        (StatusCode::BAD_REQUEST, Json(response)).into_response()
    }
}

impl Era {
    const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
    const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
    const SERVER: &str = "io.modelcontextprotocol/serverInfo";

    /// Says which version a request is in, refusing one that says its version
    /// but isn't what that version asks for.
    fn of(headers: &HeaderMap, method: &str, params: &Value) -> Result<Self, Refusal> {
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let in_header = header("mcp-protocol-version");
        let meta = |key: &str| params.get("_meta").and_then(|meta| meta.get(key));
        let version = meta(Self::VERSION).and_then(Value::as_str);
        if version.is_none() && in_header != Some(STATELESS_VERSION) {
            return Ok(Self::Initialized);
        }
        // Something between here and the client may have acted on the headers.
        let agrees = |name: &str, header: Option<&str>, body: Option<&str>| {
            if header.is_some() && header == body {
                return Ok(());
            }
            let or_none = |value: Option<&str>| value.unwrap_or("nothing").to_owned();
            let (header, body) = (or_none(header), or_none(body));
            let message = format!("header `{name}` says `{header}`, and the body `{body}`");
            Err(Refusal::new(-32020, message))
        };
        agrees("MCP-Protocol-Version", in_header, version)?;
        if version != Some(STATELESS_VERSION) {
            return Err(Refusal {
                data: Some(json!({
                    "supported": [STATELESS_VERSION, PROTOCOL_VERSION],
                    "requested": version,
                })),
                ..Refusal::new(-32022, "the server doesn't speak that version")
            });
        }
        agrees("Mcp-Method", header("mcp-method"), Some(method))?;
        if method == "tools/call" {
            let name = header("mcp-name").map(decode);
            let called = params.get("name").and_then(Value::as_str);
            agrees("Mcp-Name", name.as_deref(), called)?;
        }
        if !meta(Self::CAPABILITIES).is_some_and(Value::is_object) {
            let message = format!("the request's `_meta` has no `{}`", Self::CAPABILITIES);
            return Err(Refusal::new(-32602, message));
        }
        Ok(Self::Stateless)
    }

    /// Returns the result of any request but `tools/call`.
    async fn result(
        self,
        handler: &dyn Handler,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let result = match (self, method) {
            (Self::Initialized, _) | (_, "tools/list") => {
                result(handler, method, params, None).await?
            }
            (_, "server/discover") => {
                // For its reason not to serve, if it has one.
                result(handler, "initialize", params, None).await?;
                json!({
                    "supportedVersions": [STATELESS_VERSION, PROTOCOL_VERSION],
                    "capabilities": {"tools": {}},
                })
            }
            _ => {
                return Err(RpcError {
                    code: -32601,
                    message: format!("`{method}` isn't supported"),
                });
            }
        };
        Ok(self.mark(handler, method, result))
    }

    /// Adds what the version has in every result of `method`.
    fn mark(self, handler: &dyn Handler, method: &str, mut result: Value) -> Value {
        if self == Self::Initialized {
            return result;
        }
        result["resultType"] = json!("complete");
        result["_meta"][Self::SERVER] = server_info(handler);
        if method != "tools/call" {
            // It may be another image the next time the server starts.
            result["ttlMs"] = json!(0);
            result["cacheScope"] = json!("private");
        }
        result
    }
}

fn server_info(handler: &dyn Handler) -> Value {
    json!({"name": handler.name(), "version": env!("CARGO_PKG_VERSION")})
}

/// Reads a header's value, which is in base64 if it wouldn't do as it is.
fn decode(value: &str) -> String {
    value
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="))
        .and_then(|value| STANDARD.decode(value).ok())
        .and_then(|value| String::from_utf8(value).ok())
        .unwrap_or_else(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;
    use tokio::sync::Notify;

    use super::*;

    /// Writes `é` in two parts, waiting between them to be let go on.
    struct Writing(Notify);

    #[async_trait]
    impl Handler for Writing {
        fn name(&self) -> &str {
            "writing"
        }

        async fn list(&self, _params: Value) -> anyhow::Result<Value> {
            Ok(json!({"tools": []}))
        }

        async fn call(&self, _params: Value) -> anyhow::Result<Value> {
            let output = jobs::output().expect("it's asked for progress");
            output.write(b"caf\xc3");
            self.0.notified().await;
            output.write(b"\xa9");
            Ok(json!({}))
        }
    }

    #[tokio::test]
    async fn test_progress_is_told_as_its_written_in_whole_characters() {
        let writing = Arc::new(Writing(Notify::new()));
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "write", "_meta": {"progressToken": "t"}},
        });
        let (mut input, served_input) = tokio::io::duplex(4096);
        let (served_output, output) = tokio::io::duplex(4096);
        tokio::spawn(serve(
            writing.clone(),
            BufReader::new(served_input),
            served_output,
        ));
        let line = format!("{request}\n");
        input.write_all(line.as_bytes()).await.unwrap();
        let mut lines = BufReader::new(output).lines();
        let mut next = async || -> Value {
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
        let first = next().await;
        assert_eq!(first["params"]["message"], "caf");
        assert_eq!(first["params"]["progressToken"], "t");
        writing.0.notify_one();
        assert_eq!(next().await["params"]["message"], "é");
        assert_eq!(
            next().await,
            json!({"jsonrpc": "2.0", "id": 7, "result": {}})
        );
    }
}
