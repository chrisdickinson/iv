//! MCP: tools served by a Model Context Protocol server, as a [`Remote`].
//!
//! A client session speaks JSON-RPC over the server's stdio, or over
//! streamable HTTP. It initializes, lists tools (following cursors), calls
//! them, and answers pings. A `notifications/tools/list_changed` marks the
//! session stale, so its attachment lists and checks the tools again; a
//! dropped connection or ended HTTP session marks it closed, so the next use
//! reconnects. A server may require OAuth; see [`oauth`].

pub mod oauth;
pub mod server;
pub mod stateless;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio as Piped;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::Schema;
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot, watch};

use crate::attach::{Connection, Offer, Remote, Route, Scope};
use crate::jobs::{self, Output};

use self::oauth::{Browser, Challenge, Credential, MAX_CHALLENGES, OAuth, SystemBrowser};

/// The protocol version the client asks for.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// How long initializing and listing may take.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a tool call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a tool call on a factory's instance may take: long enough for a
/// clean build of a large workspace.
pub const INSTANCE_CALL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Schema keywords that annotate rather than constrain, and are dropped
/// before an implementation's schema is checked. `format` is an annotation
/// unless a validator opts in.
const ANNOTATIONS: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "title",
    "default",
    "examples",
    "format",
    "deprecated",
    "readOnly",
    "writeOnly",
    "contentMediaType",
    "contentEncoding",
];

/// How to reach a server.
#[derive(Clone, Debug)]
pub enum Transport {
    /// Spawns `command` with `args` in `dir`, speaking over its stdio.
    Stdio {
        command: String,
        args: Vec<String>,
        env: IndexMap<String, String>,
        dir: PathBuf,
    },
    /// Posts to `url` (streamable HTTP).
    Http { url: String, auth: Auth },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Auth {
    #[default]
    None,
    /// Sends `Authorization: Bearer <token>`, reading the token from the
    /// environment variable `env` when connecting.
    Bearer { env: String },
    /// Authorizes with OAuth when the server challenges, through the user's
    /// browser.
    OAuth(OAuth),
}

/// Headers a streamable HTTP server needs beyond [`Auth`]'s, such as a
/// gateway's expiring token.
#[async_trait]
pub trait Headers: std::fmt::Debug + Send + Sync {
    /// Returns the headers for one request, by name.
    async fn headers(&self) -> anyhow::Result<Vec<(String, String)>>;
}

/// An MCP server implementing an interface's tools.
#[derive(Clone, Debug)]
pub struct McpServer {
    transport: Transport,
    browser: Arc<dyn Browser>,
    headers: Option<Arc<dyn Headers>>,
}

impl McpServer {
    pub fn new(transport: Transport) -> Self {
        Self {
            transport,
            browser: Arc::new(SystemBrowser::default()),
            headers: None,
        }
    }

    /// Sends `headers` with each HTTP request.
    #[must_use]
    pub fn with_headers(mut self, headers: Arc<dyn Headers>) -> Self {
        self.headers = Some(headers);
        self
    }

    /// Shows OAuth authorization URLs with `browser` instead of the
    /// system's.
    #[must_use]
    pub fn with_browser(mut self, browser: Arc<dyn Browser>) -> Self {
        self.browser = browser;
        self
    }

    /// Connects to the server for `scope` and initializes a session.
    pub async fn open(&self, scope: &Scope) -> anyhow::Result<Client> {
        let state = Arc::new(State::default());
        let channel = match &self.transport {
            Transport::Stdio {
                command,
                args,
                env,
                dir,
            } => Channel::Stdio(Stdio::spawn(command, args, env, dir, state.clone())?),
            Transport::Http { url, auth } => {
                let client = reqwest::Client::new();
                let auth = match auth {
                    Auth::None => Authorizer::None,
                    Auth::Bearer { env } => Authorizer::Bearer(
                        std::env::var(env)
                            .with_context(|| format!("the token variable `{env}` is not set"))?,
                    ),
                    Auth::OAuth(config) => Authorizer::OAuth(Box::new(Credential::new(
                        client.clone(),
                        url,
                        config.clone(),
                        scope,
                        self.browser.clone(),
                    )?)),
                };
                Channel::Http(Http {
                    client,
                    url: url.clone(),
                    auth,
                    headers: self.headers.clone(),
                    session: SyncMutex::new(None),
                    version: SyncMutex::new(None),
                })
            }
        };
        let session = Session {
            channel,
            state,
            next_id: AtomicU64::new(1),
        };
        session.initialize().await?;
        Ok(Client {
            session: Arc::new(session),
            route: None,
        })
    }
}

#[async_trait]
impl Remote for McpServer {
    fn describe(&self) -> String {
        match &self.transport {
            Transport::Stdio { command, .. } => format!("mcp `{command}`"),
            Transport::Http { url, .. } => format!("mcp {url}"),
        }
    }

    async fn connect(&self, scope: &Scope) -> anyhow::Result<Arc<dyn Connection>> {
        Ok(Arc::new(self.open(scope).await?))
    }
}

// MARK: Sessions

/// What the session and its transport's background work share.
#[derive(Debug, Default)]
struct State {
    stale: AtomicBool,
    closed: AtomicBool,
}

struct Session {
    channel: Channel,
    state: Arc<State>,
    next_id: AtomicU64,
}

enum Channel {
    Stdio(Stdio),
    Http(Http),
}

impl Session {
    async fn initialize(&self) -> anyhow::Result<()> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "iv", "version": env!("CARGO_PKG_VERSION")},
                }),
                LIST_TIMEOUT,
            )
            .await
            .context("initializing")?;
        if result.pointer("/capabilities/tools").is_none() {
            anyhow::bail!("the server doesn't offer tools");
        }
        if let Channel::Http(http) = &self.channel
            && let Some(version) = result.get("protocolVersion").and_then(Value::as_str)
        {
            *http.version.lock().expect("unpoisoned") = Some(version.to_owned());
        }
        self.notify("notifications/initialized").await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // An instance's tool writes to the job it's called for, wherever it
        // runs. Other servers' progress isn't their tools' output.
        if matches!(self.channel, Channel::Stdio(_))
            && jobs::output().is_some()
            && let Some(meta) = message.pointer_mut("/params/_meta")
            && meta.get(Route::INSTANCE).is_some()
        {
            meta["progressToken"] = json!(id);
        }
        let response = match &self.channel {
            Channel::Stdio(stdio) => stdio.request(id, &message, timeout).await?,
            // The timeout applies to each exchange, not to the user's time
            // authorizing in a browser.
            Channel::Http(http) => http.request(id, &message, &self.state, timeout).await?,
        };
        Ok(response?)
    }

    async fn notify(&self, method: &str) -> anyhow::Result<()> {
        let message = json!({"jsonrpc": "2.0", "method": method});
        match &self.channel {
            Channel::Stdio(stdio) => stdio.send(&message).await,
            Channel::Http(http) => http
                .post(&message, &self.state, LIST_TIMEOUT)
                .await
                .map(drop),
        }
    }
}

/// A session with a server, or one profile's share of it.
pub struct Client {
    session: Arc<Session>,
    /// The profile it's narrowed to, if any.
    route: Option<Route>,
}

impl Client {
    /// Makes a request as it is, returning the result as the server gives
    /// it. An error response is an [`RpcError`].
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        self.session.request(method, params, timeout).await
    }

    /// Returns whether the session ended, so another must be opened.
    pub fn is_closed(&self) -> bool {
        self.session.state.closed.load(Ordering::Relaxed)
    }

    /// Returns `params` with the route, if any, as `_meta`.
    fn params(&self, mut params: Value) -> Value {
        if let Some(route) = &self.route {
            params["_meta"] = Value::Object(route.meta());
        }
        params
    }
}

#[async_trait]
impl Connection for Client {
    async fn tools(&self) -> anyhow::Result<Vec<Offer>> {
        if self.route.is_none() {
            // Cleared first, so a change announced while listing isn't lost.
            self.session.state.stale.store(false, Ordering::Relaxed);
        }
        let mut offers = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self
                .request("tools/list", self.params(params), LIST_TIMEOUT)
                .await?;
            let tools = result
                .get("tools")
                .and_then(Value::as_array)
                .context("`tools/list` returned no `tools`")?;
            for tool in tools {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .context("a listed tool has no `name`")?;
                let parameters = match tool.get("inputSchema") {
                    Some(schema) => read_schema(schema.clone()),
                    None => Err("it has no `inputSchema`".to_owned()),
                };
                // A tool without an `outputSchema` returns its content as
                // `{text}` or `{content}`: some object.
                let returns = match tool.get("outputSchema") {
                    Some(schema) => read_schema(schema.clone()),
                    None => Ok(catch_all()),
                };
                offers.push(Offer {
                    name: name.to_owned(),
                    description: tool
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    parameters,
                    returns,
                });
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                return Ok(offers);
            }
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> anyhow::Result<Value> {
        let result = self
            .request(
                "tools/call",
                self.params(json!({"name": tool, "arguments": arguments})),
                match &self.route {
                    Some(_) => INSTANCE_CALL_TIMEOUT,
                    None => CALL_TIMEOUT,
                },
            )
            .await?;
        call_result(result)
    }

    fn stale(&self) -> bool {
        // What the server announces is its own list, not an instance's.
        self.route.is_none() && self.session.state.stale.load(Ordering::Relaxed)
    }

    fn closed(&self) -> bool {
        self.is_closed()
    }

    fn routed(&self, route: Route) -> Arc<dyn Connection> {
        Arc::new(Self {
            session: self.session.clone(),
            route: Some(route),
        })
    }
}

/// A JSON-RPC error response.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message} (code {code})")]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// What the code calls for, for a program to read.
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Returns the error, with `data`.
    #[must_use]
    pub fn with(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Reads the error of a JSON-RPC response.
impl From<&Value> for RpcError {
    fn from(error: &Value) -> Self {
        Self {
            code: error["code"].as_i64().unwrap_or_default(),
            message: error["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_owned(),
            data: error.get("data").cloned(),
        }
    }
}

type Response = Result<Value, RpcError>;

/// Where a request asks to be told of its progress.
const PROGRESS_TOKEN: &str = "/params/_meta/progressToken";

/// What a received message is.
enum Incoming {
    Response {
        id: u64,
        response: Response,
    },
    Request {
        id: Value,
        method: String,
    },
    Notification {
        method: String,
    },
    /// What the call it's a token of wrote since the last.
    Progress {
        token: u64,
        message: String,
    },
    Unknown,
}

impl From<Value> for Incoming {
    fn from(mut message: Value) -> Self {
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = message.get_mut("id").map(Value::take);
        match (method, id) {
            (Some(method), Some(id)) => Incoming::Request { id, method },
            (Some(method), None) if method == "notifications/progress" => {
                let token = message.pointer("/params/progressToken");
                let text = message.pointer("/params/message");
                match (token.and_then(Value::as_u64), text.and_then(Value::as_str)) {
                    (Some(token), Some(message)) => Incoming::Progress {
                        token,
                        message: message.to_owned(),
                    },
                    _ => Incoming::Unknown,
                }
            }
            (Some(method), None) => Incoming::Notification { method },
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else {
                    return Incoming::Unknown;
                };
                let response = match message.get_mut("error") {
                    Some(error) => Err(RpcError::from(&*error)),
                    None => Ok(message
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or_default()),
                };
                Incoming::Response { id, response }
            }
            (None, None) => Incoming::Unknown,
        }
    }
}

impl State {
    fn notified(&self, method: &str) {
        match method {
            "notifications/tools/list_changed" => self.stale.store(true, Ordering::Relaxed),
            other => tracing::debug!(method = other, "ignoring an MCP notification"),
        }
    }
}

/// Returns the reply to a server's request: pings are answered, anything
/// else isn't supported.
fn reply(id: Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("`{method}` isn't supported")},
        })
    }
}

/// Converts a `tools/call` result: structured content if any, else the text
/// content, else the content as JSON. An error result fails the call.
fn call_result(result: Value) -> anyhow::Result<Value> {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let texts: Option<Vec<&str>> = content
        .iter()
        .map(|item| match item.get("type").and_then(Value::as_str) {
            Some("text") => item.get("text").and_then(Value::as_str),
            _ => None,
        })
        .collect();
    let text = texts.map(|texts| texts.join("\n"));
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        anyhow::bail!(
            "{}",
            text.unwrap_or_else(|| Value::Array(content).to_string())
        );
    }
    if let Some(structured) = result.get("structuredContent") {
        return Ok(structured.clone());
    }
    Ok(match text {
        Some(text) => json!({"text": text}),
        None => json!({"content": content}),
    })
}

/// The schema of what a tool without an `outputSchema` returns: an object
/// with any properties.
pub fn catch_all() -> Schema {
    Schema::try_from(json!({"type": "object"})).expect("an open object is a schema")
}

/// Reads a server's input schema, dropping annotations. Keywords iv can't
/// check make the schema unreadable.
fn read_schema(mut schema: Value) -> Result<Schema, String> {
    strip_annotations(&mut schema);
    Schema::try_from(schema).map_err(|error| error.to_string())
}

fn strip_annotations(schema: &mut Value) {
    let Value::Object(map) = schema else {
        return;
    };
    for key in ANNOTATIONS {
        map.remove(*key);
    }
    let each = |map: &mut Map<String, Value>, key: &str| match map.get_mut(key) {
        Some(Value::Array(schemas)) => schemas.iter_mut().for_each(strip_annotations),
        Some(schema) => strip_annotations(schema),
        None => {}
    };
    for key in [
        "items",
        "additionalProperties",
        "not",
        "anyOf",
        "oneOf",
        "allOf",
    ] {
        each(map, key);
    }
    if let Some(Value::Object(properties)) = map.get_mut("properties") {
        properties.values_mut().for_each(strip_annotations);
    }
}

// MARK: Stdio

type Pending = Arc<SyncMutex<HashMap<u64, Waiting>>>;

/// A request waiting for its response.
struct Waiting {
    response: oneshot::Sender<Response>,
    /// Where the server's progress on it goes: the output of the job it's
    /// made for.
    progress: Option<Arc<Output>>,
}

/// How many of the last lines a server wrote to stderr explain its exit.
const LAST_WORDS: usize = 8;

/// A server spawned as a child process, asked to end when the session drops:
/// one serving tools may have processes of its own to end first.
struct Stdio {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
    /// The last lines it wrote to stderr, once that's closed.
    last_words: watch::Receiver<Option<String>>,
    child: Child,
}

impl Drop for Stdio {
    fn drop(&mut self) {
        // It has no id once it's exited.
        let pid = self.child.id();
        if let Some(pid) = pid.and_then(|id| Pid::from_raw(id.cast_signed())) {
            let _ = kill_process(pid, Signal::TERM);
        }
    }
}

impl Stdio {
    fn spawn(
        command: &str,
        args: &[String],
        env: &IndexMap<String, String>,
        dir: &PathBuf,
        state: Arc<State>,
    ) -> anyhow::Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .envs(env)
            .current_dir(dir)
            .stdin(Piped::piped())
            .stdout(Piped::piped())
            .stderr(Piped::piped())
            .spawn()
            .with_context(|| format!("spawning `{command}`"))?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("stdin is piped")));
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let pending: Pending = Arc::default();

        let name = command.to_owned();
        let (said, last_words) = watch::channel(None);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut last = VecDeque::with_capacity(LAST_WORDS);
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server = %name, "{line}");
                if last.len() == LAST_WORDS {
                    last.pop_front();
                }
                last.push_back(line);
            }
            said.send_replace(Some(Vec::from(last).join("\n")));
        });
        let (writer, waiting) = (stdin.clone(), pending.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    tracing::debug!(%line, "ignoring a non-JSON line from an MCP server");
                    continue;
                };
                match Incoming::from(message) {
                    Incoming::Progress { token, message } => {
                        let waiting = waiting.lock().expect("unpoisoned");
                        let request = waiting.get(&token);
                        if let Some(output) = request.and_then(|r| r.progress.as_ref()) {
                            output.write(message.as_bytes());
                        }
                    }
                    Incoming::Response { id, response } => {
                        let request = waiting.lock().expect("unpoisoned").remove(&id);
                        if let Some(request) = request {
                            let _ = request.response.send(response);
                        }
                    }
                    Incoming::Request { id, method } => {
                        let _ = write(&writer, &reply(id, &method)).await;
                    }
                    Incoming::Notification { method } => state.notified(&method),
                    Incoming::Unknown => {}
                }
            }
            state.closed.store(true, Ordering::Relaxed);
            // Dropping the senders fails every request still waiting.
            waiting.lock().expect("unpoisoned").clear();
        });
        Ok(Self {
            stdin,
            pending,
            last_words,
            child,
        })
    }

    async fn request(
        &self,
        id: u64,
        message: &Value,
        timeout: Duration,
    ) -> anyhow::Result<Response> {
        let (sender, receiver) = oneshot::channel();
        let asks = message.pointer(PROGRESS_TOKEN).is_some();
        let request = Waiting {
            response: sender,
            progress: jobs::output().filter(|_| asks),
        };
        self.pending.lock().expect("unpoisoned").insert(id, request);
        // Dropped unanswered, e.g. when the call is cancelled or times out,
        // it tells the server to stop: a tool may be holding a resource,
        // such as the microphone.
        let mut abandon = Abandon {
            id: Some(id),
            stdin: self.stdin.clone(),
            pending: self.pending.clone(),
        };
        self.send(message).await?;
        let response = tokio::time::timeout(timeout, receiver).await;
        if let Ok(Ok(_)) = response {
            abandon.id = None;
        }
        match response {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => Err(self.exited().await),
            Err(_) => anyhow::bail!("no response within {}s", timeout.as_secs()),
        }
    }

    async fn send(&self, message: &Value) -> anyhow::Result<()> {
        match write(&self.stdin, message).await {
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                Err(self.exited().await)
            }
            result => result.context("writing to the server"),
        }
    }

    /// Returns the error for a server that exited, with what it said last.
    async fn exited(&self) -> anyhow::Error {
        let mut last_words = self.last_words.clone();
        // A process it left behind may still hold its stderr.
        let said =
            tokio::time::timeout(Duration::from_secs(1), last_words.wait_for(Option::is_some));
        match said.await.ok().and_then(Result::ok).as_deref() {
            Some(Some(said)) if !said.trim().is_empty() => {
                anyhow::anyhow!("the server exited:\n{}", said.trim())
            }
            _ => anyhow::anyhow!("the server exited"),
        }
    }
}

/// A request in flight. Dropped before its response, it forgets the request
/// and sends the server `notifications/cancelled` for it.
struct Abandon {
    id: Option<u64>,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Pending,
}

impl Drop for Abandon {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        self.pending.lock().expect("unpoisoned").remove(&id);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let stdin = self.stdin.clone();
        let message = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": id, "reason": "cancelled"},
        });
        // The server may have exited; there's no one left to tell.
        runtime.spawn(async move { drop(write(&stdin, &message).await) });
    }
}

async fn write(stdin: &Mutex<ChildStdin>, message: &Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    let mut stdin = stdin.lock().await;
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

// MARK: Streamable HTTP

/// How HTTP requests are authorized.
enum Authorizer {
    None,
    Bearer(String),
    OAuth(Box<Credential>),
}

impl Authorizer {
    async fn token(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Bearer(token) => Some(token.clone()),
            Self::OAuth(credential) => credential.token().await,
        }
    }
}

struct Http {
    client: reqwest::Client,
    url: String,
    auth: Authorizer,
    headers: Option<Arc<dyn Headers>>,
    /// The `Mcp-Session-Id` the server assigned when initialized.
    session: SyncMutex<Option<String>>,
    /// The protocol version negotiated, sent on every later request.
    version: SyncMutex<Option<String>>,
}

impl Http {
    async fn request(
        &self,
        id: u64,
        message: &Value,
        state: &State,
        timeout: Duration,
    ) -> anyhow::Result<Response> {
        for incoming in self.post(message, state, timeout).await? {
            if let Incoming::Response {
                id: answered,
                response,
            } = incoming
                && answered == id
            {
                return Ok(response);
            }
        }
        anyhow::bail!("the server didn't answer request {id}")
    }

    /// Posts `message` and returns the responses received, after handling
    /// the notifications and requests among them.
    async fn post(
        &self,
        message: &Value,
        state: &State,
        timeout: Duration,
    ) -> anyhow::Result<Vec<Incoming>> {
        let late = || anyhow::anyhow!("no response within {}s", timeout.as_secs());
        let mut token = self.auth.token().await;
        let mut challenges = 0;
        let (response, session) = loop {
            let mut request = self
                .client
                .post(&self.url)
                .header("Accept", "application/json, text/event-stream")
                .json(message);
            if let Some(token) = &token {
                request = request.bearer_auth(token);
            }
            if let Some(headers) = &self.headers {
                for (name, value) in headers.headers().await? {
                    request = request.header(name, value);
                }
            }
            let session = self.session.lock().expect("unpoisoned").clone();
            if let Some(session) = &session {
                request = request.header("Mcp-Session-Id", session);
            }
            if let Some(version) = self.version.lock().expect("unpoisoned").clone() {
                request = request.header("MCP-Protocol-Version", version);
            }
            let response = tokio::time::timeout(timeout, request.send())
                .await
                .map_err(|_| late())?
                .with_context(|| format!("posting to {}", self.url))?;
            let challenge = response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .map(Challenge::parse)
                .unwrap_or_default();
            let challenged = match response.status() {
                reqwest::StatusCode::UNAUTHORIZED => true,
                reqwest::StatusCode::FORBIDDEN => challenge.insufficient_scope(),
                _ => false,
            };
            match &self.auth {
                Authorizer::OAuth(credential) if challenged && challenges < MAX_CHALLENGES => {
                    challenges += 1;
                    token = Some(credential.challenged(&challenge, token.as_deref()).await?);
                }
                _ => break (response, session),
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND && session.is_some() {
            state.closed.store(true, Ordering::Relaxed);
            anyhow::bail!("the server ended the session");
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body: String = body.chars().take(200).collect();
            anyhow::bail!("HTTP {status}: {body}");
        }
        if let Some(assigned) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            *self.session.lock().expect("unpoisoned") = Some(assigned.to_owned());
        }
        if status == reqwest::StatusCode::ACCEPTED {
            return Ok(Vec::new());
        }
        let events = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let body = tokio::time::timeout(timeout, response.text())
            .await
            .map_err(|_| late())?
            .context("reading the response")?;
        let messages: Vec<Value> = if events {
            sse_data(&body)
                .into_iter()
                .filter_map(|data| serde_json::from_str(&data).ok())
                .collect()
        } else {
            match serde_json::from_str(&body).context("parsing the response")? {
                Value::Array(batch) => batch,
                single => vec![single],
            }
        };
        let mut responses = Vec::new();
        for message in messages {
            match Incoming::from(message) {
                Incoming::Notification { method } => state.notified(&method),
                Incoming::Progress { .. } => {}
                Incoming::Request { id, method } => {
                    // Best effort: a reply that fails only loses the ping.
                    let _ = Box::pin(self.post(&reply(id, &method), state, LIST_TIMEOUT)).await;
                }
                incoming => responses.push(incoming),
            }
        }
        Ok(responses)
    }
}

/// Returns the data of each server-sent event in `body`.
fn sse_data(body: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in body.lines().chain([""]) {
        if line.is_empty() {
            if !data.is_empty() {
                events.push(data.join("\n"));
                data.clear();
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reads_server_schemas_without_annotations() {
        let schema = read_schema(json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "url": {"type": "string", "format": "uri", "title": "URL"},
                "format": {"type": "string", "default": "json"},
            },
            "required": ["url"],
            "additionalProperties": false,
        }))
        .unwrap();
        assert_eq!(schema.brief().to_string(), "{url, format?}");
    }

    #[test]
    fn test_constraints_make_a_schema_unreadable() {
        let error = read_schema(json!({
            "type": "object",
            "properties": {"count": {"type": "integer", "minimum": 1}},
        }))
        .unwrap_err();
        assert!(error.contains("minimum"), "{error}");
    }

    #[test]
    fn test_call_results_prefer_structured_content() {
        assert_eq!(
            call_result(json!({
                "content": [{"type": "text", "text": "{\"n\":1}"}],
                "structuredContent": {"n": 1},
            }))
            .unwrap(),
            json!({"n": 1})
        );
        assert_eq!(
            call_result(json!({"content": [
                {"type": "text", "text": "a"},
                {"type": "text", "text": "b"},
            ]}))
            .unwrap(),
            json!({"text": "a\nb"})
        );
        let image = json!({"type": "image", "data": "", "mimeType": "image/png"});
        assert_eq!(
            call_result(json!({"content": [image]})).unwrap(),
            json!({"content": [image]})
        );
        assert!(catch_all().validate(&json!({"text": "a"})).is_ok());
        let error = call_result(json!({
            "content": [{"type": "text", "text": "no such issue"}],
            "isError": true,
        }))
        .unwrap_err();
        assert_eq!(error.to_string(), "no such issue");
    }

    #[test]
    fn test_sse_data_joins_lines_per_event() {
        let body = "event: message\ndata: {\"a\":\ndata: 1}\n\n: comment\ndata: {}\n";
        assert_eq!(sse_data(body), ["{\"a\":\n1}", "{}"]);
    }

    /// A server that answers `initialize`, then one call, telling what its tool
    /// writes on the way if it's asked to.
    const TELLS: &str = r#"
        read -r _; echo '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"tools":{}}}}'
        read -r _; read -r call
        case "$call" in *progressToken*)
            echo '{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":2,"progress":3,"message":"one"}}'
            echo '{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":2,"progress":6,"message":"two"}}'
        esac
        echo '{"jsonrpc":"2.0","id":2,"result":{"structuredContent":{}}}'
        read -r _
    "#;

    #[tokio::test]
    async fn test_an_instances_tool_writes_to_the_job_calling_it() {
        for (instance, written) in [(true, "onetwo"), (false, "")] {
            let server = McpServer::new(Transport::Stdio {
                command: "sh".to_owned(),
                args: vec!["-c".to_owned(), TELLS.to_owned()],
                env: IndexMap::new(),
                dir: ".".into(),
            });
            let mut connection = server.connect(&Scope::Runner).await.unwrap();
            if instance {
                connection = connection.routed(Route {
                    instance: ivcore::InstanceId::generate(),
                    handle: Value::Null,
                    profile: "shell".to_owned(),
                    interface: "Shell".to_owned(),
                    binding: json!({}),
                    config: json!({}),
                });
            }
            let output = Arc::new(Output::default());
            let call = connection.call("bash", json!({}));
            jobs::capture(output.clone(), call).await.unwrap();
            assert_eq!(output.read(0, 100), written);
        }
    }
}
