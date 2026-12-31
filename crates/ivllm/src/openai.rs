//! A client for OpenAI-compatible chat completion APIs, such as LM Studio's.

use std::borrow::Cow;
use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::message::{Message, ToolCall};
use crate::provider::{
    Delta, Deltas, FinishReason, Part, Provider, ProviderError, Request, Response, ToolChoice,
    Usage,
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenAiConfig {
    /// E.g. `http://localhost:1234/v1`.
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<String>,
    pub send_reasoning: SendReasoning,
}

/// Which of the model's earlier reasoning goes back to it. Models trained for
/// interleaved thinking expect at least their current turn's: without it,
/// they re-plan from scratch after every tool call. Some servers reject the
/// field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SendReasoning {
    #[default]
    Never,
    /// Reasoning since the last user message. Dropping a finished turn's
    /// reasoning changes the conversation's prefix, so a server's prompt
    /// cache misses from that turn on: after a long turn, the next request
    /// reprocesses all of it.
    Turn,
    /// All reasoning, so each request extends the last and the prompt cache
    /// always hits, at the cost of the context the reasoning takes.
    Always,
}

#[derive(Clone, Debug)]
pub struct OpenAiCompatible {
    name: String,
    config: OpenAiConfig,
    client: reqwest::Client,
}

impl OpenAiCompatible {
    pub fn new(name: impl Into<String>, config: OpenAiConfig) -> Self {
        Self {
            name: name.into(),
            config,
            client: reqwest::Client::new(),
        }
    }

    fn body(&self, request: Request<'_>) -> Value {
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(self.config.model));
        let from = match self.config.send_reasoning {
            SendReasoning::Never => usize::MAX,
            SendReasoning::Turn => request
                .messages
                .iter()
                .rposition(|message| matches!(message, Message::User { .. }))
                .map_or(0, |index| index + 1),
            SendReasoning::Always => 0,
        };
        let messages = request
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| wire_message(message, index >= from))
            .collect();
        body.insert("messages".to_owned(), messages);
        if !request.tools.is_empty() {
            let tools = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": Value::from(tool.parameters.clone()),
                        },
                    })
                })
                .collect();
            body.insert("tools".to_owned(), tools);
            let choice = match request.tool_choice {
                ToolChoice::Auto => "auto",
                ToolChoice::None => "none",
            };
            body.insert("tool_choice".to_owned(), json!(choice));
        }
        if let Some(schema) = request.format {
            body.insert(
                "response_format".to_owned(),
                json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": "reply",
                        "strict": true,
                        "schema": Value::from(schema.clone()),
                    },
                }),
            );
        }
        if let Some(max_tokens) = self.config.max_tokens {
            body.insert("max_tokens".to_owned(), json!(max_tokens));
        }
        if let Some(temperature) = self.config.temperature {
            body.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(effort) = &self.config.reasoning_effort {
            body.insert("reasoning_effort".to_owned(), json!(effort));
        }
        body.insert("stream".to_owned(), json!(true));
        body.insert("stream_options".to_owned(), json!({"include_usage": true}));
        Value::Object(body)
    }
}

#[async_trait]
impl Provider for OpenAiCompatible {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        self.stream(request, &|_| {}).await
    }

    async fn stream(
        &self,
        request: Request<'_>,
        deltas: Deltas<'_>,
    ) -> Result<Response, ProviderError> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let mut builder = self.client.post(url).json(&self.body(request));
        if let Some(key) = &self.config.api_key {
            builder = builder.bearer_auth(key);
        }
        let mut response = builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body,
            });
        }
        let streams = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        if !streams {
            // Some servers don't, whatever they're asked.
            let wire: WireResponse = response
                .json()
                .await
                .map_err(|error| ProviderError::Decode(error.to_string()))?;
            return wire.into_response();
        }
        let mut written = Written::default();
        let mut unread = Vec::new();
        while let Some(bytes) = response.chunk().await? {
            unread.extend_from_slice(&bytes);
            while let Some(end) = unread.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = unread.drain(..=end).collect();
                written.line(&line, deltas)?;
            }
        }
        written.line(&unread, deltas)?;
        written.finish()
    }
}

/// A message being streamed, as far as it's written.
#[derive(Default)]
struct Written {
    content: String,
    reasoning: String,
    /// By index. A server may send a call's arguments in pieces.
    tool_calls: BTreeMap<usize, WireToolCall>,
    finish_reason: Option<String>,
    usage: Option<WireUsage>,
    /// Whether the server said it's done.
    done: bool,
    /// How much of the content, without its tags, `deltas` was told.
    told: usize,
}

impl Written {
    /// Reads a line of the server's events. Each is one line of JSON.
    fn line(&mut self, line: &[u8], deltas: Deltas<'_>) -> Result<(), ProviderError> {
        let decode = |error: String| ProviderError::Decode(format!("stream: {error}"));
        let line = std::str::from_utf8(line).map_err(|error| decode(error.to_string()))?;
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            return Ok(());
        };
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: WireChunk =
            serde_json::from_str(data).map_err(|error| decode(error.to_string()))?;
        if let Some(error) = chunk.error {
            let message = error.get("message").and_then(Value::as_str);
            let message = message.map_or_else(|| error.to_string(), str::to_owned);
            return Err(ProviderError::Sdk(message));
        }
        self.usage = chunk.usage.or(self.usage.take());
        let Some(choice) = chunk.choices.into_iter().next() else {
            return Ok(());
        };
        self.finish_reason = choice.finish_reason.or(self.finish_reason.take());
        let delta = choice.delta;
        if let Some(text) = delta.reasoning_content.filter(|text| !text.is_empty()) {
            self.reasoning.push_str(&text);
            let part = Part::Reasoning;
            deltas(Delta { part, text });
        }
        if let Some(text) = delta.content.filter(|text| !text.is_empty()) {
            self.content.push_str(&text);
            let shown = untag_partial(&self.content);
            if shown.len() > self.told {
                let text = shown[self.told..].to_owned();
                self.told = shown.len();
                let part = Part::Content;
                deltas(Delta { part, text });
            }
        }
        for piece in delta.tool_calls.unwrap_or_default() {
            self.tool_call(piece);
        }
        Ok(())
    }

    fn tool_call(&mut self, piece: WireToolCallDelta) {
        let last = self.tool_calls.last_key_value().map(|(index, _)| *index);
        let WireFunctionDelta { name, arguments } = piece.function.unwrap_or_default();
        let index = piece.index.unwrap_or_else(|| match (last, &name) {
            // Without an index, a name starts another call.
            (Some(last), Some(_)) => last + 1,
            (Some(last), None) => last,
            (None, _) => 0,
        });
        let call = self.tool_calls.entry(index).or_default();
        call.id = piece.id.filter(|id| !id.is_empty()).or(call.id.take());
        if let Some(name) = name {
            call.function.name.push_str(&name);
        }
        call.function
            .arguments
            .push_str(&arguments.unwrap_or_default());
    }

    /// Returns the whole message. One that ended before the server said so was
    /// cut off, and what it holds can't be trusted.
    fn finish(self) -> Result<Response, ProviderError> {
        if !self.done && self.finish_reason.is_none() {
            return Err(ProviderError::Decode(
                "the reply was cut off before it ended".to_owned(),
            ));
        }
        let message = WireMessage {
            content: Some(self.content),
            reasoning_content: Some(self.reasoning),
            tool_calls: Some(self.tool_calls.into_values().collect()),
        };
        let choice = WireChoice {
            message,
            finish_reason: self.finish_reason,
        };
        let wire = WireResponse {
            choices: vec![choice],
            usage: self.usage,
        };
        wire.into_response()
    }
}

const OPEN: &str = "<think>";
const CLOSE: &str = "</think>";

/// Removes `<think>` tags wrapping the start of `content`. Models sometimes
/// put their note on what they're doing next in them; left in, the tags show
/// up in the transcript and the model copies them into later replies.
fn untag(content: String) -> String {
    let Some(rest) = content.trim_start().strip_prefix(OPEN) else {
        return content;
    };
    let Some((note, reply)) = rest.split_once(CLOSE) else {
        return rest.trim().to_owned();
    };
    [note.trim(), reply.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Returns the start of what [`untag`] will return once `content` is whole,
/// holding back an end that may turn out to be a tag's.
fn untag_partial(content: &str) -> Cow<'_, str> {
    let start = content.trim_start();
    if OPEN.starts_with(start) {
        return Cow::Borrowed("");
    }
    if !start.starts_with(OPEN) {
        return Cow::Borrowed(content);
    }
    let cut = (1..CLOSE.len())
        .rev()
        .find_map(|len| content.strip_suffix(&CLOSE[..len]));
    Cow::Owned(untag(cut.unwrap_or(content).to_owned()))
}

fn parse_arguments(raw: String) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
}

/// Projects `message` onto the wire format, including an assistant's
/// reasoning if `reasoning` is set.
fn wire_message(message: &Message, reasoning: bool) -> Value {
    match message {
        Message::System { content } => json!({"role": "system", "content": content}),
        Message::User { content, images } if images.is_empty() => {
            json!({"role": "user", "content": content})
        }
        Message::User { content, images } => {
            let parts = (!content.is_empty())
                .then(|| json!({"type": "text", "text": content}))
                .into_iter()
                .chain(images.iter().map(
                    |image| json!({"type": "image_url", "image_url": {"url": image.data_url()}}),
                ));
            json!({"role": "user", "content": parts.collect::<Vec<_>>()})
        }
        Message::Assistant {
            content,
            reasoning: thought,
            tool_calls,
            ..
        } => {
            let mut wire = json!({"role": "assistant", "content": content});
            if reasoning && let Some(thought) = thought {
                wire["reasoning_content"] = json!(thought);
            }
            if !tool_calls.is_empty() {
                wire["tool_calls"] = tool_calls
                    .iter()
                    .map(|call| {
                        let arguments = match &call.arguments {
                            Value::String(raw) => raw.clone(),
                            other => other.to_string(),
                        };
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {"name": call.name, "arguments": arguments},
                        })
                    })
                    .collect();
            }
            wire
        }
        Message::Tool {
            call_id, content, ..
        } => json!({"role": "tool", "tool_call_id": call_id, "content": content}),
    }
}

// MARK: Wire format

#[derive(Deserialize)]
struct WireResponse {
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
}

impl WireResponse {
    fn into_response(self) -> Result<Response, ProviderError> {
        let choice = self
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ProviderError::Decode("response has no choices".to_owned()))?;
        let tool_calls = choice
            .message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, call)| ToolCall {
                id: call.id.unwrap_or_else(|| format!("call_{index}")),
                name: call.function.name,
                arguments: parse_arguments(call.function.arguments),
            })
            .collect();
        let usage = self.usage.map_or_else(Usage::default, |usage| Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        });
        Ok(Response {
            message: Message::Assistant {
                content: untag(choice.message.content.unwrap_or_default()),
                reasoning: choice
                    .message
                    .reasoning_content
                    .filter(|reasoning| !reasoning.is_empty()),
                tool_calls,
                native: None,
            },
            finish: choice
                .finish_reason
                .as_deref()
                .map_or(FinishReason::Stop, FinishReason::from),
            usage,
        })
    }
}

#[derive(Deserialize)]
struct WireChoice {
    message: WireMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireMessage {
    content: Option<String>,
    /// LM Studio and several other servers report reasoning here.
    #[serde(alias = "reasoning")]
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Default, Deserialize)]
struct WireToolCall {
    id: Option<String>,
    function: WireFunction,
}

#[derive(Default, Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
}

/// A streamed event.
#[derive(Deserialize)]
struct WireChunk {
    /// Empty in the one that carries `usage`.
    #[serde(default)]
    choices: Vec<WireChunkChoice>,
    usage: Option<WireUsage>,
    /// What went wrong, after the response began.
    error: Option<Value>,
}

#[derive(Deserialize)]
struct WireChunkChoice {
    #[serde(default)]
    delta: WireDelta,
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct WireDelta {
    content: Option<String>,
    #[serde(alias = "reasoning")]
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<WireToolCallDelta>>,
}

#[derive(Deserialize)]
struct WireToolCallDelta {
    index: Option<usize>,
    id: Option<String>,
    function: Option<WireFunctionDelta>,
}

#[derive(Default, Deserialize)]
struct WireFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    use crate::message::ToolCall;
    use crate::provider::ToolChoice;

    #[test]
    fn test_untag_keeps_text_wrapped_in_think_tags() {
        assert_eq!(
            untag("<think>I'll read it.</think>".to_owned()),
            "I'll read it."
        );
        assert_eq!(
            untag("<think>Plan.</think>\n\nDone.".to_owned()),
            "Plan.\n\nDone."
        );
        assert_eq!(untag("<think>cut off".to_owned()), "cut off");
        assert_eq!(untag("Uses <think> tags.".to_owned()), "Uses <think> tags.");
    }

    #[test]
    fn test_body_sends_reasoning_as_configured() {
        let provider = |send_reasoning| {
            OpenAiCompatible::new(
                "local",
                OpenAiConfig {
                    base_url: "http://localhost".to_owned(),
                    model: "model".to_owned(),
                    api_key: None,
                    max_tokens: None,
                    temperature: None,
                    reasoning_effort: None,
                    send_reasoning,
                },
            )
        };
        let thinking = |thought: &str, id: &str| Message::Assistant {
            content: String::new(),
            reasoning: Some(thought.to_owned()),
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: "now".to_owned(),
                arguments: json!({}),
            }],
            native: None,
        };
        let messages = [
            Message::user("one"),
            thinking("earlier turn", "call-1"),
            Message::Tool {
                call_id: "call-1".to_owned(),
                name: "now".to_owned(),
                content: "noon".to_owned(),
                error: false,
            },
            Message::user("two"),
            thinking("this turn", "call-2"),
        ];
        let sent = |send_reasoning| -> Vec<_> {
            let body = provider(send_reasoning).body(Request {
                messages: &messages,
                tools: &[],
                tool_choice: ToolChoice::Auto,
                format: None,
            });
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message.get("reasoning_content").cloned())
                .collect()
        };
        let (earlier, this) = (Some(json!("earlier turn")), Some(json!("this turn")));
        assert_eq!(sent(SendReasoning::Never), [None, None, None, None, None]);
        assert_eq!(
            sent(SendReasoning::Turn),
            [None, None, None, None, this.clone()]
        );
        assert_eq!(
            sent(SendReasoning::Always),
            [None, earlier, None, None, this]
        );
    }

    fn with_image() -> Message {
        Message::User {
            content: "What's this? [image #1]".to_owned(),
            images: vec![crate::message::Image {
                media_type: "image/png".to_owned(),
                data: "iVBORw==".to_owned(),
            }],
        }
    }

    #[test]
    fn test_images_follow_the_text_as_data_urls() {
        assert_eq!(
            wire_message(&with_image(), false),
            json!({"role": "user", "content": [
                {"type": "text", "text": "What's this? [image #1]"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw=="}},
            ]})
        );
        assert_eq!(
            wire_message(&Message::user("hi"), false),
            json!({"role": "user", "content": "hi"})
        );
    }

    // MARK: Streaming

    /// A server's reply, in the pieces it arrives in.
    async fn stream(kind: &str, pieces: &[&[u8]]) -> (Result<Response, ProviderError>, Vec<Delta>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = OpenAiCompatible::new(
            "local",
            OpenAiConfig {
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                model: "model".to_owned(),
                ..OpenAiConfig::default()
            },
        );
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.set_nodelay(true).unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"}") {
                socket.read_buf(&mut request).await.unwrap();
            }
            let head =
                format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\nconnection: close\r\n\r\n");
            socket.write_all(head.as_bytes()).await.unwrap();
            for piece in pieces {
                socket.write_all(piece).await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        let told = Mutex::new(Vec::new());
        let deltas = |delta| told.lock().unwrap().push(delta);
        let messages = [Message::user("hi")];
        let request = Request {
            messages: &messages,
            tools: &[],
            tool_choice: ToolChoice::Auto,
            format: None,
        };
        let (response, ()) = tokio::join!(provider.stream(request, &deltas), serve);
        (response, told.into_inner().unwrap())
    }

    /// The events of `deltas`, then of `finish` and what it cost.
    fn events(deltas: &[Value], finish: &str) -> String {
        let choices = deltas
            .iter()
            .map(|delta| json!({"choices": [{"delta": delta, "finish_reason": null}]}));
        let last = [
            json!({"choices": [{"delta": {}, "finish_reason": finish}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": 3}}),
        ];
        let events = choices
            .chain(last)
            .map(|event| format!("data: {event}\n\n"));
        events.collect::<String>() + "data: [DONE]\n\n"
    }

    /// Joins what `deltas` told of `part`.
    fn joined(deltas: &[Delta], part: Part) -> String {
        let deltas = deltas.iter().filter(|delta| delta.part == part);
        deltas.map(|delta| delta.text.as_str()).collect()
    }

    #[tokio::test]
    async fn test_stream_tells_what_the_message_ends_up_with() {
        let sent = events(
            &[
                json!({"role": "assistant", "reasoning_content": "Hm"}),
                json!({"reasoning_content": "m."}),
                json!({"content": "Caf"}),
                json!({"content": "é ☕"}),
                json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "now", "arguments": ""}}]}),
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"zone\":"}}]}),
                json!({"tool_calls": [{"index": 1, "id": "b", "function": {"name": "date", "arguments": "{}"}}]}),
                json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"utc\"}"}}]}),
            ],
            "tool_calls",
        );
        // Three bytes at a time splits lines, and characters.
        let pieces: Vec<_> = sent.as_bytes().chunks(3).collect();
        let (response, deltas) = stream("text/event-stream", &pieces).await;
        let call = |id: &str, name: &str, arguments| ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        };
        assert_eq!(
            response.unwrap(),
            Response {
                message: Message::Assistant {
                    content: "Café ☕".to_owned(),
                    reasoning: Some("Hmm.".to_owned()),
                    tool_calls: vec![
                        call("a", "now", json!({"zone": "utc"})),
                        call("b", "date", json!({})),
                    ],
                    native: None,
                },
                finish: FinishReason::ToolCalls,
                usage: Usage {
                    input_tokens: 7,
                    output_tokens: 3,
                },
            }
        );
        assert_eq!(joined(&deltas, Part::Reasoning), "Hmm.");
        assert_eq!(joined(&deltas, Part::Content), "Café ☕");
        assert_eq!(deltas.len(), 4);
    }

    #[tokio::test]
    async fn test_a_stream_leaves_out_think_tags() {
        let sent = ["<th", "ink>Plan.</", "think>\n\nDone."].map(|text| json!({"content": text}));
        let sent = events(&sent, "stop");
        let (response, deltas) = stream("text/event-stream", &[sent.as_bytes()]).await;
        let whole = "Plan.\n\nDone.";
        assert_eq!(response.unwrap().message, Message::assistant(whole));
        assert_eq!(joined(&deltas, Part::Content), whole);
    }

    #[tokio::test]
    async fn test_a_stream_cut_off_is_an_error() {
        let whole = events(&[json!({"content": "Half a"})], "stop");
        let (cut, _) = whole.split_once("\n\n").unwrap();
        let (response, deltas) = stream("text/event-stream", &[cut.as_bytes(), b"\n\n"]).await;
        let error = response.unwrap_err().to_string();
        assert!(error.contains("cut off"), "{error}");
        assert_eq!(joined(&deltas, Part::Content), "Half a");
    }

    #[tokio::test]
    async fn test_an_error_in_a_stream_is_the_requests() {
        let sent = b"event: error\ndata: {\"error\": {\"message\": \"out of memory\"}}\n\n";
        let (response, _) = stream("text/event-stream", &[sent]).await;
        let error = response.unwrap_err().to_string();
        assert!(error.contains("out of memory"), "{error}");
    }

    #[tokio::test]
    async fn test_a_server_that_doesnt_stream_is_read_whole() {
        let reply =
            json!({"choices": [{"message": {"content": "hello"}, "finish_reason": "stop"}]});
        let (response, deltas) = stream("application/json", &[reply.to_string().as_bytes()]).await;
        assert_eq!(response.unwrap().message, Message::assistant("hello"));
        assert_eq!(deltas, []);
    }

    /// However the content is split, what's told of it only grows, and into
    /// what the message has.
    #[test]
    fn test_untag_partial_grows_into_untag() {
        for content in [
            "<think>Plan. </think>\n\nDone, <b>really</b>. ",
            "<think>cut off <",
            " <think>I'll read it.</think>",
            "Uses <think> tags.</think>",
            "<this isn't one",
            "  indented",
        ] {
            let whole = untag(content.to_owned());
            let mut told = String::new();
            for (end, _) in content.char_indices().skip(1) {
                let partial = untag_partial(&content[..end]);
                assert!(partial.starts_with(&told), "{partial:?} after {told:?}");
                told = partial.into_owned();
            }
            assert!(whole.starts_with(&told), "{whole:?} after {told:?}");
        }
    }
}
