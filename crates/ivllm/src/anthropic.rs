//! A client for Anthropic's Messages API.

use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::message::{Message, Native, ToolCall};
use crate::provider::{
    Deltas, FinishReason, Part, Provider, ProviderError, Request, Response, ToolChoice, Usage,
};
use crate::stream::{self, Blocks};

/// Sent as `anthropic-version`.
const VERSION: &str = "2026-10-21";
/// Lets a request say what happens to thinking blocks whose conversation
/// changed since they were produced.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
/// Lets a request retry a declined turn on another model.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

#[derive(Clone, PartialEq)]
pub struct AnthropicConfig {
    /// E.g. [`AnthropicConfig::DEFAULT_BASE_URL`]; requests go to
    /// `{base_url}/v1/messages`.
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    /// Bounds thinking and reply together.
    pub max_tokens: u32,
    /// `low`, `medium`, `high`, `xhigh` or `max`. Unset, the model's default
    /// applies.
    pub effort: Option<String>,
    /// Whether a request the model declines is retried server-side, on the
    /// model Anthropic recommends for the refusal's category.
    pub fallbacks: bool,
}

impl AnthropicConfig {
    pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
    pub const DEFAULT_MAX_TOKENS: u32 = 16_000;
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"…")
            .field("max_tokens", &self.max_tokens)
            .field("effort", &self.effort)
            .field("fallbacks", &self.fallbacks)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Anthropic {
    name: String,
    config: AnthropicConfig,
    client: reqwest::Client,
}

impl Anthropic {
    pub fn new(name: impl Into<String>, config: AnthropicConfig) -> Self {
        Self {
            name: name.into(),
            config,
            client: reqwest::Client::new(),
        }
    }

    fn betas(&self) -> String {
        let mut betas = vec![THINKING_BINDING_BETA];
        if self.config.fallbacks {
            betas.push(FALLBACK_BETA);
        }
        betas.join(",")
    }

    fn body(&self, request: Request<'_>) -> Value {
        let (system, messages) = project(request.messages);
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(self.config.model));
        body.insert("max_tokens".to_owned(), json!(self.config.max_tokens));
        if !system.is_empty() {
            body.insert("system".to_owned(), json!(system));
        }
        body.insert("messages".to_owned(), Value::Array(messages));
        if !request.tools.is_empty() {
            let tools = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": Value::from(tool.parameters.clone()),
                    })
                })
                .collect();
            body.insert("tools".to_owned(), tools);
            let choice = match request.tool_choice {
                ToolChoice::Auto => "auto",
                ToolChoice::None => "none",
            };
            body.insert("tool_choice".to_owned(), json!({"type": choice}));
        }
        body.insert(
            "thinking".to_owned(),
            json!({
                "type": "adaptive",
                "display": "summarized",
                // A resumed conversation's system prompt is refreshed, which
                // invalidates its earlier thinking. Dropping those blocks
                // loses that reasoning; the default fails the request.
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            }),
        );
        let mut output = Map::new();
        if let Some(effort) = &self.config.effort {
            output.insert("effort".to_owned(), json!(effort));
        }
        if let Some(schema) = request.format {
            output.insert(
                "format".to_owned(),
                json!({"type": "json_schema", "schema": Value::from(schema.clone())}),
            );
        }
        if !output.is_empty() {
            body.insert("output_config".to_owned(), Value::Object(output));
        }
        if self.config.fallbacks {
            body.insert("fallbacks".to_owned(), json!("default"));
        }
        // Caches through the last block, so each turn of an agent loop reads
        // the turns before it from cache.
        body.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
        body.insert("stream".to_owned(), json!(true));
        Value::Object(body)
    }

    fn response(&self, wire: WireResponse) -> Result<Response, ProviderError> {
        for transformation in &wire.input_transformations {
            tracing::warn!(provider = %self.name, %transformation, "request was transformed");
        }
        let fallback = wire.usage.iterations.iter().flatten().any(|iteration| {
            iteration.get("type").and_then(Value::as_str) == Some("fallback_message")
        });
        if fallback {
            tracing::info!(provider = %self.name, model = %wire.model, "served by a fallback model");
        }
        let finish = match wire.stop_reason.as_deref() {
            Some("refusal") => {
                return Err(ProviderError::Refusal {
                    category: wire
                        .stop_details
                        .and_then(|details| details.category)
                        .unwrap_or_else(|| "uncategorized".to_owned()),
                });
            }
            None | Some("end_turn" | "stop_sequence") => FinishReason::Stop,
            Some("tool_use") => FinishReason::ToolCalls,
            Some("max_tokens" | "model_context_window_exceeded") => FinishReason::Length,
            Some(other) => FinishReason::Other(other.to_owned()),
        };
        // Where the model that finished took over. Partway through a stream, the
        // one before it may have thought or called tools, which it didn't see.
        let handover = wire
            .content
            .iter()
            .rposition(|block| block["type"] == "fallback")
            .unwrap_or(0);
        let mut text = Vec::new();
        let mut thoughts = Vec::new();
        let mut tool_calls = Vec::new();
        for (index, block) in wire.content.iter().enumerate() {
            match WireBlock::deserialize(block)
                .map_err(|error| ProviderError::Decode(format!("content block: {error}")))?
            {
                WireBlock::Text { text: part } if !part.is_empty() => text.push(part),
                WireBlock::Thinking { thinking } if !thinking.is_empty() => thoughts.push(thinking),
                WireBlock::ToolUse { id, name, input } if index >= handover => {
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments: input,
                    })
                }
                _ => {}
            }
        }
        let native = wire
            .content
            .iter()
            .enumerate()
            .filter_map(|(index, block)| {
                let kind = block["type"].as_str().unwrap_or_default();
                let unseen = matches!(kind, "thinking" | "redacted_thinking" | "tool_use");
                let mut block = (index >= handover || !unseen).then(|| block.clone())?;
                // Input that was cut short is only text, which the API rejects.
                if kind == "tool_use" && !block["input"].is_object() {
                    block["input"] = json!({});
                }
                Some(block)
            });
        let native: Vec<_> = native.collect();
        let usage = &wire.usage;
        Ok(Response {
            message: Message::Assistant {
                content: text.join("\n\n"),
                reasoning: (!thoughts.is_empty()).then(|| thoughts.join("\n\n")),
                tool_calls,
                native: (!native.is_empty()).then_some(Native::Anthropic { content: native }),
            },
            finish,
            usage: Usage {
                input_tokens: usage.input_tokens
                    + usage.cache_creation_input_tokens.unwrap_or(0)
                    + usage.cache_read_input_tokens.unwrap_or(0),
                output_tokens: usage.output_tokens,
            },
        })
    }
}

#[async_trait]
impl Provider for Anthropic {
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
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let response = self
            .client
            .post(url)
            .header("x-api-key", &self.config.api_key)
            .header("anthropic-version", VERSION)
            .header("anthropic-beta", self.betas())
            .json(&self.body(request))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body,
            });
        }
        if !stream::streams(&response) {
            let wire = response
                .json()
                .await
                .map_err(|error| ProviderError::Decode(error.to_string()))?;
            return self.response(wire);
        }
        let mut written = Written::new(deltas);
        stream::events(response, |data| written.event(data)).await?;
        self.response(written.finish()?)
    }
}

/// A message being streamed, as far as it's written.
struct Written<'a> {
    blocks: Blocks<'a>,
    /// The message, without its content.
    message: Value,
    content: BTreeMap<usize, Value>,
    /// The JSON of each tool call's input, by its block's index.
    inputs: BTreeMap<usize, String>,
    /// Whether the server said it's done.
    done: bool,
}

impl<'a> Written<'a> {
    fn new(deltas: Deltas<'a>) -> Self {
        Self {
            blocks: Blocks::new(deltas),
            message: Value::Null,
            content: BTreeMap::new(),
            inputs: BTreeMap::new(),
            done: false,
        }
    }

    fn event(&mut self, data: &str) -> Result<(), ProviderError> {
        let event = serde_json::from_str(data)
            .map_err(|error| ProviderError::Decode(format!("stream: {error}")))?;
        match event {
            WireEvent::MessageStart { message } => self.message = message,
            WireEvent::ContentBlockStart {
                index,
                content_block,
            } => {
                // Another model took over.
                if content_block["type"] == "fallback" {
                    self.message["model"] = content_block["to"]["model"].clone();
                }
                self.content.insert(index, content_block);
            }
            WireEvent::ContentBlockDelta { index, delta } => self.delta(index, delta)?,
            WireEvent::MessageDelta(changes) => self.change(changes),
            WireEvent::MessageStop => self.done = true,
            WireEvent::Error { error } => {
                return Err(ProviderError::Sdk(format!(
                    "{}: {}",
                    error.kind, error.message
                )));
            }
            WireEvent::Other => {}
        }
        Ok(())
    }

    fn delta(&mut self, index: usize, delta: WireDelta) -> Result<(), ProviderError> {
        let block = self.content.get_mut(&index).ok_or_else(|| {
            ProviderError::Decode(format!("stream: block {index} hasn't started"))
        })?;
        let mut append = |field: &str, more: &str| {
            let text = block[field].as_str().unwrap_or_default();
            block[field] = json!(format!("{text}{more}"));
        };
        match delta {
            WireDelta::TextDelta { text } => {
                append("text", &text);
                self.blocks.tell(index, Part::Content, &text);
            }
            WireDelta::ThinkingDelta { thinking } => {
                append("thinking", &thinking);
                self.blocks.tell(index, Part::Reasoning, &thinking);
            }
            WireDelta::SignatureDelta { signature } => append("signature", &signature),
            WireDelta::InputJsonDelta { partial_json } => {
                self.inputs
                    .entry(index)
                    .or_default()
                    .push_str(&partial_json);
            }
            WireDelta::Other => {}
        }
        Ok(())
    }

    /// Applies `changes`, whose counts are totals.
    fn change(&mut self, changes: WireChanges) {
        for (field, value) in changes.delta {
            self.message[field] = value;
        }
        for (field, value) in changes.usage {
            if !value.is_null() {
                self.message["usage"][field] = value;
            }
        }
        if let Some(transformations) = changes.input_transformations {
            self.message["input_transformations"] = transformations;
        }
    }

    /// Returns the whole message.
    fn finish(mut self) -> Result<WireResponse, ProviderError> {
        if !self.done {
            return Err(stream::cut_off());
        }
        for (index, input) in self.inputs {
            if let Some(block) = self.content.get_mut(&index)
                && !input.is_empty()
            {
                // What the output limit cut short stays as text, so the call
                // fails and says what was sent.
                block["input"] = serde_json::from_str(&input).unwrap_or(Value::String(input));
            }
        }
        self.message["content"] = self.content.into_values().collect();
        serde_json::from_value(self.message)
            .map_err(|error| ProviderError::Decode(format!("stream: {error}")))
    }
}

/// Splits `messages` into the system prompt and the request's messages.
/// Leading system messages become the system prompt; later ones stay in
/// place, as mid-conversation system messages. Consecutive user content
/// (tool results, then any nudge) becomes one user message.
fn project(messages: &[Message]) -> (String, Vec<Value>) {
    let lead = messages
        .iter()
        .take_while(|message| matches!(message, Message::System { .. }))
        .count();
    let system = messages[..lead]
        .iter()
        .filter_map(|message| match message {
            Message::System { content } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut projected = Vec::new();
    let mut user = Vec::new();
    let flush = |projected: &mut Vec<Value>, user: &mut Vec<Value>| {
        if !user.is_empty() {
            projected.push(json!({"role": "user", "content": std::mem::take(user)}));
        }
    };
    for message in &messages[lead..] {
        match message {
            Message::User { content, images } => {
                if !content.trim().is_empty() {
                    user.push(json!({"type": "text", "text": content}));
                }
                user.extend(images.iter().map(|image| {
                    json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": image.media_type,
                            "data": image.data,
                        },
                    })
                }));
            }
            Message::Tool {
                call_id,
                content,
                error,
                ..
            } => {
                let mut block = json!({"type": "tool_result", "tool_use_id": call_id});
                if !content.is_empty() {
                    block["content"] = json!(content);
                }
                if *error {
                    block["is_error"] = json!(true);
                }
                user.push(block);
            }
            Message::System { content } => {
                flush(&mut projected, &mut user);
                projected.push(json!({"role": "system", "content": content}));
            }
            Message::Assistant {
                content,
                tool_calls,
                native,
                ..
            } => {
                flush(&mut projected, &mut user);
                let blocks = match native {
                    Some(Native::Anthropic { content }) => content.clone(),
                    _ => rebuild(content, tool_calls),
                };
                if !blocks.is_empty() {
                    projected.push(json!({"role": "assistant", "content": blocks}));
                }
            }
        }
    }
    flush(&mut projected, &mut user);
    (system, projected)
}

/// Builds content blocks for a reply another provider produced.
fn rebuild(content: &str, tool_calls: &[ToolCall]) -> Vec<Value> {
    let text = (!content.trim().is_empty()).then(|| json!({"type": "text", "text": content}));
    let calls = tool_calls.iter().map(|call| {
        // Arguments that failed to parse are kept as a string, which the
        // API rejects as input; the call's result already says what was sent.
        let input = if call.arguments.is_object() {
            call.arguments.clone()
        } else {
            json!({})
        };
        json!({"type": "tool_use", "id": call.id, "name": call.name, "input": input})
    });
    text.into_iter().chain(calls).collect()
}

// MARK: Wire format

#[derive(Deserialize)]
struct WireResponse {
    /// The model that produced the message, which differs from the one
    /// requested after a fallback.
    model: String,
    /// Kept as sent, to be replayed verbatim.
    content: Vec<Value>,
    stop_reason: Option<String>,
    stop_details: Option<WireStopDetails>,
    usage: WireUsage,
    #[serde(default)]
    input_transformations: Vec<Value>,
}

#[derive(Deserialize)]
struct WireStopDetails {
    category: Option<String>,
}

#[derive(Deserialize)]
struct WireUsage {
    /// Input after the last cache breakpoint.
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    /// One entry per attempt when fallbacks are on.
    iterations: Option<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireBlock {
    Text {
        text: String,
    },
    /// Empty unless the request asks for a summary.
    Thinking {
        thinking: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    #[serde(other)]
    Other,
}

/// A streamed event.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent {
    /// A [`WireResponse`] with no content yet.
    MessageStart {
        message: Value,
    },
    ContentBlockStart {
        index: usize,
        content_block: Value,
    },
    ContentBlockDelta {
        index: usize,
        delta: WireDelta,
    },
    MessageDelta(WireChanges),
    MessageStop,
    Error {
        error: WireError,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WireChanges {
    #[serde(default)]
    delta: Map<String, Value>,
    #[serde(default)]
    usage: Map<String, Value>,
    input_transformations: Option<Value>,
}

#[derive(Deserialize)]
struct WireError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireDelta {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[cfg(test)]
mod tests {
    use ivcore::Schema;

    use super::*;

    use crate::message::ToolDefinition;
    use crate::provider::Delta;
    use crate::stream::testing::{self, Reply, joined};

    fn provider() -> Anthropic {
        at(AnthropicConfig::DEFAULT_BASE_URL.to_owned())
    }

    fn at(base_url: String) -> Anthropic {
        Anthropic::new(
            "claude",
            AnthropicConfig {
                base_url,
                model: "claude-opus-5-5".to_owned(),
                api_key: "key".to_owned(),
                max_tokens: AnthropicConfig::DEFAULT_MAX_TOKENS,
                effort: Some("high".to_owned()),
                fallbacks: true,
            },
        )
    }

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "now".to_owned(),
            arguments: json!({}),
        }
    }

    fn result(id: &str) -> Message {
        Message::Tool {
            call_id: id.to_owned(),
            name: "now".to_owned(),
            content: "noon".to_owned(),
            error: false,
        }
    }

    #[test]
    fn test_body_replays_native_replies_and_merges_user_content() {
        let native = vec![
            json!({"type": "thinking", "thinking": "", "signature": "sig"}),
            json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}}),
        ];
        let messages = [
            Message::system("Be terse."),
            Message::user("What time is it?"),
            Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: vec![call("toolu_1")],
                native: Some(Native::Anthropic {
                    content: native.clone(),
                }),
            },
            result("toolu_1"),
            Message::user("You have used your budget."),
            // From another provider: rebuilt from its parts.
            Message::Assistant {
                content: "Checking.".to_owned(),
                reasoning: Some("not sent".to_owned()),
                tool_calls: vec![call("call_0")],
                native: None,
            },
            result("call_0"),
        ];
        let body = provider().body(Request {
            messages: &messages,
            tools: &[],
            tool_choice: ToolChoice::Auto,
            format: None,
        });
        assert_eq!(body["system"], "Be terse.");
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "What time is it?"}]},
                {"role": "assistant", "content": native},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "noon"},
                    {"type": "text", "text": "You have used your budget."},
                ]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "call_0", "name": "now", "input": {}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_0", "content": "noon"},
                ]},
            ])
        );
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(body["fallbacks"], "default");
    }

    #[test]
    fn test_body_constrains_the_reply_alongside_declared_tools() {
        let tools = [ToolDefinition {
            name: "now".to_owned(),
            description: "Returns the time.".to_owned(),
            parameters: Schema::object([]),
        }];
        let format = Schema::object([("done", Schema::object([("answer", Schema::string())]))]);
        let body = provider().body(Request {
            messages: &[Message::user("hi")],
            tools: &tools,
            tool_choice: ToolChoice::None,
            format: Some(&format),
        });
        assert_eq!(body["tools"][0]["name"], "now");
        assert_eq!(body["tool_choice"], json!({"type": "none"}));
        assert_eq!(
            body["output_config"],
            json!({
                "effort": "high",
                "format": {"type": "json_schema", "schema": Value::from(format)},
            })
        );
    }

    #[test]
    fn test_response_keeps_blocks_and_counts_cached_input() {
        let content = json!([
            {"type": "thinking", "thinking": "The user wants the time.", "signature": "sig"},
            {"type": "text", "text": "Checking the clock."},
            {"type": "tool_use", "id": "toolu_1", "name": "now", "input": {"zone": "UTC"}},
        ]);
        let wire: WireResponse = serde_json::from_value(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": content,
            "stop_reason": "tool_use",
            "stop_details": null,
            "usage": {
                "input_tokens": 10,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 1000,
                "output_tokens": 20,
            },
        }))
        .unwrap();
        let response = provider().response(wire).unwrap();
        assert_eq!(
            response.message,
            Message::Assistant {
                content: "Checking the clock.".to_owned(),
                reasoning: Some("The user wants the time.".to_owned()),
                tool_calls: vec![ToolCall {
                    id: "toolu_1".to_owned(),
                    name: "now".to_owned(),
                    arguments: json!({"zone": "UTC"}),
                }],
                native: Some(Native::Anthropic {
                    content: content.as_array().unwrap().clone(),
                }),
            }
        );
        assert_eq!(response.finish, FinishReason::ToolCalls);
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: 1110,
                output_tokens: 20,
            }
        );
    }

    #[test]
    fn test_refusal_is_an_error() {
        let wire: WireResponse = serde_json::from_value(json!({
            "model": "claude-opus-5-5",
            "content": [],
            "stop_reason": "refusal",
            "stop_details": {"type": "refusal", "category": "cyber", "explanation": null},
            "usage": {"input_tokens": 10, "output_tokens": 0},
        }))
        .unwrap();
        let error = provider().response(wire).unwrap_err();
        assert!(
            matches!(&error, ProviderError::Refusal { category } if category == "cyber"),
            "{error:?}"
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
    fn test_images_follow_the_text_as_base64_sources() {
        let (_, messages) = project(&[with_image()]);
        assert_eq!(
            messages,
            [json!({"role": "user", "content": [
                {"type": "text", "text": "What's this? [image #1]"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": "iVBORw==",
                }},
            ]})]
        );
    }

    // MARK: Streaming

    fn start(index: usize, block: &Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn delta(index: usize, kind: &str, field: &str, text: &str) -> Value {
        let delta = json!({"type": kind, field: text});
        json!({"type": "content_block_delta", "index": index, "delta": delta})
    }

    fn stop(index: usize) -> Value {
        json!({"type": "content_block_stop", "index": index})
    }

    /// Streams a message of `blocks`, ending for `reason`, in small pieces.
    async fn stream(
        blocks: &[Value],
        reason: &str,
        more: Value,
    ) -> (Result<Response, ProviderError>, Vec<Delta>) {
        let mut ending = json!({"stop_reason": reason, "stop_sequence": null});
        for (field, value) in more.as_object().unwrap() {
            ending[field] = value.clone();
        }
        let begin = json!({"type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
            "content": [], "stop_reason": null,
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 1000, "output_tokens": 1},
        }});
        let end = [
            json!({"type": "message_delta", "delta": ending, "usage": {"output_tokens": 20}}),
            json!({"type": "message_stop"}),
        ];
        let ping = json!({"type": "ping"});
        let sent: String = [&begin, &ping]
            .into_iter()
            .chain(blocks)
            .chain(&end)
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        let pieces = sent.as_bytes().chunks(7).collect();
        let (response, deltas, requests) = testing::stream(at, &[Reply::events(pieces)]).await;
        assert!(requests[0].contains(r#""stream":true"#), "{}", requests[0]);
        (response, deltas)
    }

    #[tokio::test]
    async fn test_stream_tells_what_the_message_ends_up_with() {
        let events = [
            start(
                0,
                &json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            delta(0, "thinking_delta", "thinking", "The user "),
            delta(0, "thinking_delta", "thinking", "wants the time."),
            delta(0, "signature_delta", "signature", "sig"),
            stop(0),
            start(1, &json!({"type": "text", "text": ""})),
            delta(1, "text_delta", "text", "Checking the clock."),
            stop(1),
            start(2, &json!({"type": "text", "text": ""})),
            delta(2, "text_delta", "text", "Très "),
            delta(2, "text_delta", "text", "vite."),
            stop(2),
            start(
                3,
                &json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}}),
            ),
            delta(3, "input_json_delta", "partial_json", ""),
            delta(3, "input_json_delta", "partial_json", "{\"zone\":"),
            delta(3, "input_json_delta", "partial_json", " \"UTC\"}"),
            stop(3),
            start(
                4,
                &json!({"type": "tool_use", "id": "toolu_2", "name": "date", "input": {}}),
            ),
            stop(4),
        ];
        let (response, deltas) = stream(&events, "tool_use", json!({})).await;
        let call = |id: &str, name: &str, arguments| ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        };
        let content = "Checking the clock.\n\nTrès vite.";
        assert_eq!(
            response.unwrap(),
            Response {
                message: Message::Assistant {
                    content: content.to_owned(),
                    reasoning: Some("The user wants the time.".to_owned()),
                    tool_calls: vec![
                        call("toolu_1", "now", json!({"zone": "UTC"})),
                        call("toolu_2", "date", json!({})),
                    ],
                    native: Some(Native::Anthropic {
                        content: vec![
                            json!({"type": "thinking", "thinking": "The user wants the time.", "signature": "sig"}),
                            json!({"type": "text", "text": "Checking the clock."}),
                            json!({"type": "text", "text": "Très vite."}),
                            json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {"zone": "UTC"}}),
                            json!({"type": "tool_use", "id": "toolu_2", "name": "date", "input": {}}),
                        ],
                    }),
                },
                finish: FinishReason::ToolCalls,
                usage: Usage {
                    input_tokens: 1010,
                    output_tokens: 20,
                },
            }
        );
        assert_eq!(joined(&deltas, Part::Reasoning), "The user wants the time.");
        assert_eq!(joined(&deltas, Part::Content), content);
    }

    /// The model that took over didn't see the first one's thinking or call,
    /// so neither goes back.
    #[tokio::test]
    async fn test_a_fallback_partway_drops_what_it_didnt_see() {
        let fallback = json!({
            "type": "fallback",
            "from": {"model": "claude-opus-5-5"},
            "to": {"model": "claude-opus-4-8"},
        });
        let events = [
            start(
                0,
                &json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            delta(0, "thinking_delta", "thinking", "Hm."),
            stop(0),
            start(1, &json!({"type": "text", "text": ""})),
            delta(1, "text_delta", "text", "First,"),
            stop(1),
            start(
                2,
                &json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}}),
            ),
            stop(2),
            start(3, &fallback),
            stop(3),
            start(4, &json!({"type": "text", "text": ""})),
            delta(4, "text_delta", "text", "check bounds."),
            stop(4),
        ];
        let (response, deltas) = stream(&events, "end_turn", json!({})).await;
        assert_eq!(
            response.unwrap().message,
            Message::Assistant {
                content: "First,\n\ncheck bounds.".to_owned(),
                reasoning: Some("Hm.".to_owned()),
                tool_calls: vec![],
                native: Some(Native::Anthropic {
                    content: vec![
                        json!({"type": "text", "text": "First,"}),
                        fallback,
                        json!({"type": "text", "text": "check bounds."}),
                    ],
                }),
            }
        );
        assert_eq!(joined(&deltas, Part::Content), "First,\n\ncheck bounds.");
    }

    #[tokio::test]
    async fn test_a_call_cut_short_keeps_what_was_sent() {
        let events = [
            start(
                0,
                &json!({"type": "tool_use", "id": "toolu_1", "name": "now", "input": {}}),
            ),
            delta(0, "input_json_delta", "partial_json", "{\"zone\": \"U"),
        ];
        let (response, _) = stream(&events, "max_tokens", json!({})).await;
        let response = response.unwrap();
        assert_eq!(response.finish, FinishReason::Length);
        let Message::Assistant {
            tool_calls, native, ..
        } = response.message
        else {
            panic!("{response:?}");
        };
        assert_eq!(tool_calls[0].arguments, json!("{\"zone\": \"U"));
        let Some(Native::Anthropic { content }) = native else {
            panic!("{native:?}");
        };
        assert_eq!(content[0]["input"], json!({}));
    }

    #[tokio::test]
    async fn test_a_stream_can_end_in_a_refusal() {
        let events = [
            start(0, &json!({"type": "text", "text": ""})),
            delta(0, "text_delta", "text", "Sure"),
            stop(0),
        ];
        let details = json!({"stop_details": {"type": "refusal", "category": "cyber"}});
        let (response, _) = stream(&events, "refusal", details).await;
        let error = response.unwrap_err();
        assert!(
            matches!(&error, ProviderError::Refusal { category } if category == "cyber"),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn test_a_stream_that_fails_or_is_cut_off_is_an_error() {
        let begun = "data: {\"type\": \"message_start\", \"message\": {}}\n\n";
        let failed = "event: error\ndata: {\"type\": \"error\", \"error\": {\"type\": \"overloaded_error\", \"message\": \"Overloaded\"}}\n\n";
        for (then, expected) in [(failed, "Overloaded"), ("", "cut off")] {
            let reply = Reply::events(vec![begun.as_bytes(), then.as_bytes()]);
            let (response, ..) = testing::stream(at, &[reply]).await;
            let error = response.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }
}
