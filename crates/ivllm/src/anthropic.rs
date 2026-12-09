//! A client for Anthropic's Messages API.

use std::fmt;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::message::{Message, Native, ToolCall};
use crate::provider::{
    FinishReason, Provider, ProviderError, Request, Response, ToolChoice, Usage,
};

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
    /// Requests aren't streamed, so they stay small enough to finish well
    /// within HTTP timeouts.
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
        let mut text = Vec::new();
        let mut thoughts = Vec::new();
        let mut tool_calls = Vec::new();
        for block in &wire.content {
            match WireBlock::deserialize(block)
                .map_err(|error| ProviderError::Decode(format!("content block: {error}")))?
            {
                WireBlock::Text { text: part } if !part.is_empty() => text.push(part),
                WireBlock::Thinking { thinking } if !thinking.is_empty() => thoughts.push(thinking),
                WireBlock::ToolUse { id, name, input } => tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: input,
                }),
                _ => {}
            }
        }
        let usage = &wire.usage;
        Ok(Response {
            message: Message::Assistant {
                content: text.join("\n\n"),
                reasoning: (!thoughts.is_empty()).then(|| thoughts.join("\n\n")),
                tool_calls,
                native: (!wire.content.is_empty()).then(|| Native::Anthropic {
                    content: wire.content.clone(),
                }),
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
        let wire = response
            .json()
            .await
            .map_err(|error| ProviderError::Decode(error.to_string()))?;
        self.response(wire)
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

#[cfg(test)]
mod tests {
    use ivcore::Schema;

    use super::*;

    use crate::message::ToolDefinition;

    fn provider() -> Anthropic {
        Anthropic::new(
            "claude",
            AnthropicConfig {
                base_url: AnthropicConfig::DEFAULT_BASE_URL.to_owned(),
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
}
