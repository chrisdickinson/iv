//! Apple's on-device Foundation Model, through `fm serve`: the Chat
//! Completions server macOS ships in `/usr/bin/fm`.
//!
//! The server constrains replies to a `json_schema` exactly, but ignores
//! `tools`. So tools are emulated: each request's schema is an `anyOf` of
//! one branch per tool (`{tool, arguments}`) and a reply branch, and the
//! history is flattened to text the model can follow: its calls as the JSON
//! it produced, their results as user messages.
//!
//! Schemas take Apple's dialect, not JSON Schema's: every object and
//! `anyOf` needs a `title`, objects an `x-order`, and nullable types become
//! optional properties.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use ivcore::Schema;
use ivcore::schema::Kind;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::{Child, Command};
use tokio::sync::OnceCell;

use crate::message::{Image, Message, ToolCall, ToolDefinition};
use crate::provider::{
    FinishReason, Provider, ProviderError, Request, Response, ToolChoice, Usage,
};

/// How long a spawned server may take to answer its health check.
const STARTUP: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct AppleConfig {
    /// The `fm` program to spawn.
    pub command: String,
    /// The socket of an `fm serve` already running. With one, nothing is
    /// spawned.
    pub socket: Option<PathBuf>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
}

impl AppleConfig {
    pub const DEFAULT_COMMAND: &str = "fm";
    /// The only model `fm` serves.
    pub const MODEL: &str = "system";
}

impl Default for AppleConfig {
    fn default() -> Self {
        Self {
            command: Self::DEFAULT_COMMAND.to_owned(),
            socket: None,
            max_tokens: None,
            temperature: None,
        }
    }
}

#[derive(Debug)]
pub struct Apple {
    name: String,
    config: AppleConfig,
    /// Started on the first request; a failed start is retried on the next.
    server: OnceCell<Server>,
}

impl Apple {
    pub fn new(name: impl Into<String>, config: AppleConfig) -> Self {
        Self {
            name: name.into(),
            config,
            server: OnceCell::new(),
        }
    }

    async fn server(&self) -> Result<&Server, ProviderError> {
        self.server
            .get_or_try_init(|| Server::start(&self.name, &self.config))
            .await
    }

    fn body(&self, request: Request<'_>) -> Value {
        let tools = match request.tool_choice {
            ToolChoice::Auto => request.tools,
            ToolChoice::None => &[],
        };
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(AppleConfig::MODEL));
        body.insert(
            "messages".to_owned(),
            wire_messages(request.messages, tools),
        );
        body.insert("stream_options".to_owned(), json!({"include_usage": true}));
        let schema = if tools.is_empty() {
            request
                .format
                .map(|format| generation_schema(format, "Reply"))
        } else {
            Some(step_schema(tools, request.format))
        };
        if let Some(schema) = schema {
            body.insert(
                "response_format".to_owned(),
                json!({"type": "json_schema", "json_schema": {"name": "reply", "schema": schema}}),
            );
        }
        if let Some(max_tokens) = self.config.max_tokens {
            body.insert("max_tokens".to_owned(), json!(max_tokens));
        }
        if let Some(temperature) = self.config.temperature {
            body.insert("temperature".to_owned(), json!(temperature));
        }
        Value::Object(body)
    }
}

#[async_trait]
impl Provider for Apple {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        AppleConfig::MODEL
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        let server = self.server().await?;
        let response = server
            .client
            .post("http://fm/v1/chat/completions")
            .json(&self.body(request))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body,
            });
        }
        let stream = Stream::parse(&body)?;
        let calls = request
            .messages
            .iter()
            .map(|message| match message {
                Message::Assistant { tool_calls, .. } => tool_calls.len(),
                _ => 0,
            })
            .sum();
        let emulated = request.tool_choice == ToolChoice::Auto && !request.tools.is_empty();
        let (content, tool_calls) = if emulated {
            step(&stream.content, calls)?
        } else {
            (strip_control(&stream.content), Vec::new())
        };
        let finish = if tool_calls.is_empty() {
            stream
                .finish
                .as_deref()
                .map_or(FinishReason::Stop, FinishReason::from)
        } else {
            FinishReason::ToolCalls
        };
        Ok(Response {
            message: Message::Assistant {
                content,
                reasoning: None,
                tool_calls,
                native: None,
            },
            finish,
            usage: stream.usage,
        })
    }
}

// MARK: Server

/// A connection to `fm serve`, and the server if this process spawned it.
#[derive(Debug)]
struct Server {
    client: reqwest::Client,
    /// Killed when dropped.
    _child: Option<Child>,
    /// Removed when dropped, if spawned.
    _socket: Option<SocketFile>,
}

impl Server {
    async fn start(name: &str, config: &AppleConfig) -> Result<Self, ProviderError> {
        if let Some(socket) = &config.socket {
            let client = client(socket)?;
            health(&client).await?;
            return Ok(Self {
                client,
                _child: None,
                _socket: None,
            });
        }
        let socket = SocketFile::new(name);
        let _ = std::fs::remove_file(&socket.0);
        let mut child = Command::new(&config.command)
            .arg("serve")
            .arg("--socket")
            .arg(&socket.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                ProviderError::Sdk(format!(
                    "couldn't start `{} serve`: {error}",
                    config.command
                ))
            })?;
        let client = client(&socket.0)?;
        let deadline = tokio::time::Instant::now() + STARTUP;
        loop {
            if let Some(status) = child.try_wait().ok().flatten() {
                return Err(ProviderError::Sdk(format!(
                    "`{} serve` exited ({status}); check `fm available`, and that `sudo fm \
                     license` was accepted",
                    config.command
                )));
            }
            match health(&client).await {
                Ok(()) => break,
                Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        tracing::info!(socket = %socket.0.display(), "started fm serve");
        Ok(Self {
            client,
            _child: Some(child),
            _socket: Some(socket),
        })
    }
}

fn client(socket: &Path) -> Result<reqwest::Client, ProviderError> {
    Ok(reqwest::Client::builder().unix_socket(socket).build()?)
}

/// Checks that the server answers and its model is available.
async fn health(client: &reqwest::Client) -> Result<(), ProviderError> {
    #[derive(Deserialize)]
    struct Health {
        models: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        name: String,
        available: bool,
    }
    let health: Health = client
        .get("http://fm/health")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .map_err(|error| ProviderError::Decode(error.to_string()))?;
    if health
        .models
        .iter()
        .any(|model| model.name == AppleConfig::MODEL && model.available)
    {
        Ok(())
    } else {
        Err(ProviderError::Sdk(
            "Apple's on-device model isn't available; `fm available` says why".to_owned(),
        ))
    }
}

/// A socket path private to this process and provider.
#[derive(Debug)]
struct SocketFile(PathBuf);

impl SocketFile {
    fn new(name: &str) -> Self {
        let name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        Self(std::env::temp_dir().join(format!("iv-fm-{}-{name}.sock", std::process::id())))
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// MARK: Requests

/// Flattens `messages` to roles the server accepts, describing `tools` in
/// the system message. Consecutive system or user messages merge, e.g. the
/// results of several calls.
fn wire_messages(messages: &[Message], tools: &[ToolDefinition]) -> Value {
    type Wire<'a> = Vec<(&'static str, String, Vec<&'a Image>)>;
    fn add<'a>(wire: &mut Wire<'a>, role: &'static str, content: String, images: &'a [Image]) {
        match wire.last_mut() {
            Some((last, text, attached)) if *last == role && role != "assistant" => {
                text.push_str("\n\n");
                text.push_str(&content);
                attached.extend(images);
            }
            _ => wire.push((role, content, images.iter().collect())),
        }
    }
    let mut wire: Wire<'_> = Vec::with_capacity(messages.len() + 1);
    let mut push = |role, content, images| add(&mut wire, role, content, images);
    if !tools.is_empty() && !messages.iter().any(|m| matches!(m, Message::System { .. })) {
        push("system", tool_instructions(tools), &[]);
    }
    for message in messages {
        match message {
            Message::System { content } if !tools.is_empty() => {
                push(
                    "system",
                    format!("{content}\n\n{}", tool_instructions(tools)),
                    &[],
                );
            }
            Message::System { content } => push("system", content.clone(), &[]),
            Message::User { content, images } => push("user", content.clone(), images),
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                if tool_calls.is_empty() {
                    push("assistant", content.clone(), &[]);
                } else {
                    let calls = tool_calls
                        .iter()
                        .map(|call| json!({"tool": call.name, "arguments": call.arguments}))
                        .map(|call| call.to_string())
                        .collect::<Vec<_>>()
                        .join("\n");
                    push("assistant", calls, &[]);
                }
            }
            Message::Tool {
                name,
                content,
                error,
                ..
            } => {
                let outcome = if *error { "failed" } else { "returned" };
                push("user", format!("Tool `{name}` {outcome}:\n{content}"), &[]);
            }
        }
    }
    wire.into_iter()
        .map(|(role, content, images)| {
            if images.is_empty() {
                return json!({"role": role, "content": content});
            }
            let parts: Vec<Value> = std::iter::once(json!({"type": "text", "text": content}))
                .chain(images.into_iter().map(
                    |image| json!({"type": "image_url", "image_url": {"url": image.data_url()}}),
                ))
                .collect();
            json!({"role": role, "content": parts})
        })
        .collect()
}

fn tool_instructions(tools: &[ToolDefinition]) -> String {
    let mut text = String::from("You can call these tools:\n");
    for tool in tools {
        text.push_str(&format!("- {}: {}\n", tool.name, tool.description));
    }
    text.push_str(
        "\nTo call a tool, answer with {\"tool\": ..., \"arguments\": ...}. Its result comes \
         back to you. Once you have what you need, answer with {\"reply\": ...}. Never call a \
         tool again for a result you already have.",
    );
    text
}

/// The schema of one step: a call to one of `tools`, or the reply, shaped
/// by `format` if given.
fn step_schema(tools: &[ToolDefinition], format: Option<&Schema>) -> Value {
    let mut branches: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let title = title(&tool.name);
            let arguments = generation_schema(&tool.parameters, &format!("{title}Arguments"));
            object(
                &title,
                Some(&tool.description),
                [
                    ("tool", json!({"type": "string", "enum": [tool.name]})),
                    ("arguments", arguments),
                ],
            )
        })
        .collect();
    let reply = format.map_or_else(
        || json!({"type": "string"}),
        |format| generation_schema(format, "ReplyValue"),
    );
    branches.push(object("Reply", Some("Answer the user"), [("reply", reply)]));
    json!({"title": "Step", "anyOf": branches})
}

fn object<const N: usize>(
    title: &str,
    description: Option<&str>,
    properties: [(&str, Value); N],
) -> Value {
    let keys: Vec<_> = properties.iter().map(|(key, _)| *key).collect();
    let mut schema = json!({
        "title": title,
        "type": "object",
        "properties": properties.into_iter().map(|(k, v)| (k.to_owned(), v)).collect::<Map<_, _>>(),
        "required": keys,
        "x-order": keys,
        "additionalProperties": false,
    });
    if let Some(description) = description {
        schema["description"] = json!(description);
    }
    schema
}

/// Projects `schema` into Apple's generation schema dialect, titling
/// objects and unions after `title` and the path to them.
fn generation_schema(schema: &Schema, title: &str) -> Value {
    let mut out = match &schema.kind {
        // Apple's dialect has no "anything" or bare null; text is the
        // closest thing a model can fill in.
        Kind::Any | Kind::Null | Kind::String => json!({"type": "string"}),
        Kind::Boolean => json!({"type": "boolean"}),
        Kind::Integer => json!({"type": "integer"}),
        Kind::Number => json!({"type": "number"}),
        Kind::Array(items) => {
            json!({"type": "array", "items": generation_schema(items, &format!("{title}Item"))})
        }
        Kind::Enum(values) => {
            let kind = match values.first() {
                Some(Value::Bool(_)) => "boolean",
                Some(Value::Number(n)) if n.is_i64() || n.is_u64() => "integer",
                Some(Value::Number(_)) => "number",
                _ => "string",
            };
            json!({"type": kind, "enum": values})
        }
        Kind::Object(object) => {
            let mut properties = Map::new();
            let mut required = Vec::new();
            for (key, property) in &object.properties {
                let (property, nullable) = without_null(property);
                let path = format!("{title}{}", self::title(key));
                properties.insert(key.clone(), generation_schema(&property, &path));
                if object.required.contains(key) && !nullable {
                    required.push(key.clone());
                }
            }
            let order: Vec<_> = properties.keys().cloned().collect();
            json!({
                "title": title,
                "type": "object",
                "properties": properties,
                "required": required,
                "x-order": order,
                "additionalProperties": false,
            })
        }
        Kind::AnyOf(_) => {
            let (inner, _) = without_null(schema);
            match &inner.kind {
                Kind::AnyOf(variants) => {
                    let variants: Vec<_> = variants
                        .iter()
                        .enumerate()
                        .map(|(index, variant)| {
                            generation_schema(variant, &format!("{title}{index}"))
                        })
                        .collect();
                    json!({"title": title, "anyOf": variants})
                }
                _ => generation_schema(&inner, title),
            }
        }
    };
    if let Some(description) = &schema.description {
        out["description"] = json!(description);
    }
    out
}

/// Returns `schema` without a `null` variant, and whether it had one.
fn without_null(schema: &Schema) -> (Schema, bool) {
    let Kind::AnyOf(variants) = &schema.kind else {
        return (schema.clone(), false);
    };
    let rest: Vec<_> = variants
        .iter()
        .filter(|variant| variant.kind != Kind::Null)
        .cloned()
        .collect();
    if rest.len() == variants.len() {
        return (schema.clone(), false);
    }
    let kind = match <[Schema; 1]>::try_from(rest) {
        Ok([only]) => only.kind,
        Err(rest) => Kind::AnyOf(rest),
    };
    let description = schema.description.clone();
    (Schema { description, kind }, true)
}

/// Turns `name` into a type name: `list_dir` becomes `ListDir`.
fn title(name: &str) -> String {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

// MARK: Responses

/// The server always streams, whatever the request asks.
#[derive(Debug, Default, PartialEq)]
struct Stream {
    content: String,
    finish: Option<String>,
    usage: Usage,
}

impl Stream {
    fn parse(body: &str) -> Result<Self, ProviderError> {
        #[derive(Deserialize)]
        struct Chunk {
            #[serde(default)]
            choices: Vec<Choice>,
            usage: Option<WireUsage>,
        }
        #[derive(Deserialize)]
        struct Choice {
            #[serde(default)]
            delta: Delta,
            finish_reason: Option<String>,
        }
        #[derive(Default, Deserialize)]
        struct Delta {
            content: Option<String>,
        }
        #[derive(Deserialize)]
        struct WireUsage {
            prompt_tokens: u64,
            completion_tokens: u64,
        }
        let mut stream = Stream::default();
        for data in body.lines().filter_map(|line| line.strip_prefix("data:")) {
            let data = data.trim();
            if data == "[DONE]" || data.is_empty() {
                continue;
            }
            let chunk: Chunk = serde_json::from_str(data)
                .map_err(|error| ProviderError::Decode(format!("{error}: {data}")))?;
            for choice in chunk.choices {
                if let Some(content) = choice.delta.content {
                    stream.content.push_str(&content);
                }
                if choice.finish_reason.is_some() {
                    stream.finish = choice.finish_reason;
                }
            }
            if let Some(usage) = chunk.usage {
                stream.usage = Usage {
                    input_tokens: usage.prompt_tokens,
                    output_tokens: usage.completion_tokens,
                };
            }
        }
        Ok(stream)
    }
}

/// Reads a step: a tool call, or the reply. `calls` numbers the call.
fn step(content: &str, calls: usize) -> Result<(String, Vec<ToolCall>), ProviderError> {
    let value: Value = serde_json::from_str(content)
        .map_err(|error| ProviderError::Decode(format!("{error}: {content}")))?;
    if let Some(Value::String(name)) = value.get("tool") {
        let call = ToolCall {
            id: format!("call_{calls}"),
            name: name.clone(),
            arguments: value.get("arguments").cloned().unwrap_or_else(|| json!({})),
        };
        return Ok((String::new(), vec![call]));
    }
    match value.get("reply") {
        Some(Value::String(reply)) => Ok((reply.clone(), Vec::new())),
        Some(reply) => Ok((reply.to_string(), Vec::new())),
        None => Err(ProviderError::Decode(format!(
            "step is neither a call nor a reply: {content}"
        ))),
    }
}

/// Removes the model's control tokens, e.g. `<ctrl46>`, which leak into
/// unconstrained text.
fn strip_control(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<ctrl") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + "<ctrl".len()..];
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && tail[digits..].starts_with('>') {
            rest = &tail[digits + 1..];
        } else {
            out.push_str("<ctrl");
            rest = tail;
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time_tool() -> ToolDefinition {
        ToolDefinition {
            name: "get_time".to_owned(),
            description: "Current time in a timezone".to_owned(),
            parameters: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "tz": {"type": "string"},
                    "limit": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                },
                "required": ["tz", "limit"],
            }))
            .unwrap(),
        }
    }

    #[test]
    fn test_step_schema_titles_objects_and_drops_nulls() {
        let schema = step_schema(&[time_tool()], None);
        assert_eq!(schema["title"], "Step");
        let call = &schema["anyOf"][0];
        assert_eq!(call["title"], "GetTime");
        assert_eq!(call["properties"]["tool"]["enum"], json!(["get_time"]));
        let arguments = &call["properties"]["arguments"];
        assert_eq!(arguments["title"], "GetTimeArguments");
        assert_eq!(arguments["x-order"], json!(["tz", "limit"]));
        // Nullable means optional.
        assert_eq!(arguments["required"], json!(["tz"]));
        assert_eq!(arguments["properties"]["limit"], json!({"type": "integer"}));
        assert_eq!(
            schema["anyOf"][1]["properties"]["reply"],
            json!({"type": "string"})
        );
    }

    #[test]
    fn test_history_flattens_calls_and_results() {
        let messages = [
            Message::system("Be brief."),
            Message::user("Time in Tokyo?"),
            Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: vec![ToolCall {
                    id: "call_0".to_owned(),
                    name: "get_time".to_owned(),
                    arguments: json!({"tz": "Asia/Tokyo"}),
                }],
                native: None,
            },
            Message::Tool {
                call_id: "call_0".to_owned(),
                name: "get_time".to_owned(),
                content: "09:14".to_owned(),
                error: false,
            },
        ];
        let wire = wire_messages(&messages, &[time_tool()]);
        let roles: Vec<_> = wire
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert!(
            wire[0]["content"]
                .as_str()
                .unwrap()
                .contains("- get_time: ")
        );
        assert_eq!(
            wire[2]["content"],
            r#"{"tool":"get_time","arguments":{"tz":"Asia/Tokyo"}}"#
        );
        assert_eq!(wire[3]["content"], "Tool `get_time` returned:\n09:14");
    }

    /// A 32×32 red square.
    const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAKElEQVR4nO3NsQ0AAAzCMP5/un0CNkuZ41wybXsHAAAAAAAAAAAAxR4yw/wuPL6QkAAAAABJRU5ErkJggg==";

    fn red() -> Message {
        Message::User {
            content: "What color is this? One word.".to_owned(),
            images: vec![Image {
                media_type: "image/png".to_owned(),
                data: RED.to_owned(),
            }],
        }
    }

    #[test]
    fn test_images_follow_the_text_as_data_urls() {
        let wire = wire_messages(&[red()], &[]);
        assert_eq!(wire[0]["content"][0]["type"], "text");
        assert_eq!(
            wire[0]["content"][1]["image_url"]["url"],
            format!("data:image/png;base64,{RED}")
        );
    }

    #[test]
    fn test_step_reads_calls_and_replies() {
        let (content, calls) = step(
            r#"{"arguments": {"tz": "Asia/Tokyo"}, "tool": "get_time"}"#,
            3,
        )
        .unwrap();
        assert_eq!(content, "");
        assert_eq!(calls[0].id, "call_3");
        assert_eq!(calls[0].arguments, json!({"tz": "Asia/Tokyo"}));
        assert_eq!(step(r#"{"reply": "09:14"}"#, 0).unwrap().0, "09:14");
        assert_eq!(step(r#"{"reply": {"a": 1}}"#, 0).unwrap().0, r#"{"a":1}"#);
    }

    #[test]
    fn test_stream_collects_deltas_finish_and_usage() {
        let body = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"<ctrl46>Hi\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there<ctrl46>\"}}]}\n\n",
            "data: {\"choices\":[{\"finish_reason\":\"stop\",\"index\":0,\"delta\":{}}],",
            "\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n",
        );
        let stream = Stream::parse(body).unwrap();
        assert_eq!(strip_control(&stream.content), "Hi there");
        assert_eq!(stream.finish.as_deref(), Some("stop"));
        assert_eq!(stream.usage.input_tokens, 7);
        assert_eq!(strip_control("a <ctrlx> b"), "a <ctrlx> b");
    }

    /// Runs Apple's model: `cargo test -p ivllm -- --ignored live_apple`:
    /// a tool round trip, structured output, and an image.
    /// Needs macOS 27 with Apple Intelligence on, and `sudo fm license`.
    #[tokio::test]
    #[ignore = "runs Apple's on-device model"]
    async fn live_apple_tool_round_trip() {
        let provider = Apple::new("apple", AppleConfig::default());
        let tools = [time_tool()];
        let mut messages = vec![
            Message::system("You are a helpful assistant."),
            Message::user("What time is it in Tokyo?"),
        ];
        fn request<'a>(messages: &'a [Message], tools: &'a [ToolDefinition]) -> Request<'a> {
            Request {
                messages,
                tools,
                tool_choice: ToolChoice::Auto,
                format: None,
            }
        }
        let first = provider.complete(request(&messages, &tools)).await.unwrap();
        assert_eq!(first.finish, FinishReason::ToolCalls, "{first:?}");
        let Message::Assistant { tool_calls, .. } = &first.message else {
            unreachable!()
        };
        let call_id = tool_calls[0].id.clone();
        messages.push(first.message.clone());
        messages.push(Message::Tool {
            call_id,
            name: "get_time".to_owned(),
            content: "09:14".to_owned(),
            error: false,
        });
        let second = provider.complete(request(&messages, &tools)).await.unwrap();
        assert_eq!(second.finish, FinishReason::Stop, "{second:?}");
        let Message::Assistant { content, .. } = &second.message else {
            unreachable!()
        };
        assert!(content.contains("9:14"), "{content}");

        let format: Schema = serde_json::from_value(json!({
            "type": "object",
            "properties": {"sentiment": {"enum": ["positive", "negative"]}},
            "required": ["sentiment"],
        }))
        .unwrap();
        let classified = provider
            .complete(Request {
                messages: &[Message::user("Classify: I love this editor.")],
                tools: &[],
                tool_choice: ToolChoice::Auto,
                format: Some(&format),
            })
            .await
            .unwrap();
        let Message::Assistant { content, .. } = &classified.message else {
            unreachable!()
        };
        let value: Value = serde_json::from_str(content).unwrap();
        assert_eq!(value["sentiment"], "positive");
        assert!(classified.usage.input_tokens > 0);

        let seen = provider
            .complete(Request {
                messages: &[red()],
                tools: &[],
                tool_choice: ToolChoice::Auto,
                format: None,
            })
            .await
            .unwrap();
        let Message::Assistant { content, .. } = &seen.message else {
            unreachable!()
        };
        assert!(content.to_lowercase().contains("red"), "{content}");
    }
}
