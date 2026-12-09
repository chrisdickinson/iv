//! A client for Mistral's chat completions API (La Plateforme).
//!
//! The API is shaped like OpenAI's, with three differences that matter here:
//! a reasoning model's reply is a list of chunks, its `thinking` chunks
//! signed for replay; tool call IDs must be nine alphanumerics; and a reply
//! cut short by the context window finishes with `model_length`.

use std::fmt;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::message::{Message, Native, ToolCall};
use crate::provider::{
    FinishReason, Provider, ProviderError, Request, Response, ToolChoice, Usage,
};

#[derive(Clone, PartialEq)]
pub struct MistralConfig {
    /// E.g. [`MistralConfig::DEFAULT_BASE_URL`]; requests go to
    /// `{base_url}/chat/completions`.
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// E.g. `none` or `high`; which values a model takes varies. Unset, the
    /// model's default applies.
    pub reasoning_effort: Option<String>,
}

impl MistralConfig {
    pub const DEFAULT_BASE_URL: &str = "https://api.mistral.ai/v1";
    pub const DEFAULT_API_KEY_ENV: &str = "MISTRAL_API_KEY";
}

impl fmt::Debug for MistralConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MistralConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"…")
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("reasoning_effort", &self.reasoning_effort)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Mistral {
    name: String,
    config: MistralConfig,
    client: reqwest::Client,
}

impl Mistral {
    pub fn new(name: impl Into<String>, config: MistralConfig) -> Self {
        Self {
            name: name.into(),
            config,
            client: reqwest::Client::new(),
        }
    }

    fn body(&self, request: Request<'_>) -> Value {
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(self.config.model));
        let messages = request.messages.iter().map(wire_message).collect();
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
        Value::Object(body)
    }
}

#[async_trait]
impl Provider for Mistral {
    fn name(&self) -> &str {
        &self.name
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        let url = format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        );
        let response = self
            .client
            .post(url)
            .bearer_auth(&self.config.api_key)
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
        response_from(wire)
    }
}

fn response_from(wire: WireResponse) -> Result<Response, ProviderError> {
    let choice = wire
        .choices
        .into_iter()
        .next()
        .ok_or_else(|| ProviderError::Decode("response has no choices".to_owned()))?;
    let message = choice.message;
    let (content, reasoning, native) = match message.content {
        None => (String::new(), None, None),
        Some(Value::String(text)) => (text, None, None),
        Some(Value::Array(chunks)) => {
            let (text, thoughts) = split_chunks(&chunks)?;
            let native = (!thoughts.is_empty()).then_some(Native::Mistral { content: chunks });
            (
                text.join(""),
                (!thoughts.is_empty()).then(|| thoughts.join("\n\n")),
                native,
            )
        }
        Some(other) => {
            return Err(ProviderError::Decode(format!(
                "message content is neither text nor chunks: {other}"
            )));
        }
    };
    let tool_calls = message
        .tool_calls
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, call)| ToolCall {
            id: call.id.unwrap_or_else(|| wire_id(&format!("call_{index}"))),
            name: call.function.name,
            arguments: parse_arguments(call.function.arguments),
        })
        .collect();
    let usage = wire.usage.map_or_else(Usage::default, |usage| Usage {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
    });
    let finish = match choice.finish_reason.as_deref() {
        None | Some("stop") => FinishReason::Stop,
        Some("tool_calls") => FinishReason::ToolCalls,
        Some("length" | "model_length") => FinishReason::Length,
        Some(other) => FinishReason::Other(other.to_owned()),
    };
    Ok(Response {
        message: Message::Assistant {
            content,
            reasoning,
            tool_calls,
            native,
        },
        finish,
        usage,
    })
}

/// Returns the text of `chunks`' text chunks and of their thinking chunks.
fn split_chunks(chunks: &[Value]) -> Result<(Vec<String>, Vec<String>), ProviderError> {
    let mut text = Vec::new();
    let mut thoughts = Vec::new();
    for chunk in chunks {
        match WireChunk::deserialize(chunk)
            .map_err(|error| ProviderError::Decode(format!("content chunk: {error}")))?
        {
            WireChunk::Text { text: part } => text.push(part),
            WireChunk::Thinking { thinking } => {
                let thought = thinking
                    .into_iter()
                    .filter_map(|part| match part {
                        WireChunk::Text { text } => Some(text),
                        _ => None,
                    })
                    .collect::<String>();
                if !thought.trim().is_empty() {
                    thoughts.push(thought);
                }
            }
            WireChunk::Other => {}
        }
    }
    Ok((text, thoughts))
}

fn parse_arguments(raw: String) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Map::new());
    }
    serde_json::from_str(&raw).unwrap_or(Value::String(raw))
}

/// Maps a tool call ID onto the nine alphanumerics Mistral accepts. Its own
/// IDs pass through; another provider's are hashed, so a call and its result
/// still match.
fn wire_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return id.to_owned();
    }
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    // FNV-1a: stable across runs, unlike `DefaultHasher`.
    let mut hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (0..9)
        .map(|_| {
            let digit = ALPHABET[(hash % 62) as usize];
            hash /= 62;
            char::from(digit)
        })
        .collect()
}

fn wire_message(message: &Message) -> Value {
    match message {
        Message::System { content } => json!({"role": "system", "content": content}),
        Message::User { content, images } if images.is_empty() => {
            json!({"role": "user", "content": content})
        }
        // Mistral's image chunks take the URL bare.
        Message::User { content, images } => {
            let chunks = (!content.is_empty())
                .then(|| json!({"type": "text", "text": content}))
                .into_iter()
                .chain(
                    images
                        .iter()
                        .map(|image| json!({"type": "image_url", "image_url": image.data_url()})),
                );
            json!({"role": "user", "content": chunks.collect::<Vec<_>>()})
        }
        Message::Assistant {
            content,
            tool_calls,
            native,
            ..
        } => {
            // Thinking chunks go back as they came, signatures and all.
            let content = match native {
                Some(Native::Mistral { content }) => json!(content),
                _ => json!(content),
            };
            let mut wire = json!({"role": "assistant", "content": content});
            if !tool_calls.is_empty() {
                wire["tool_calls"] = tool_calls
                    .iter()
                    .map(|call| {
                        let arguments = match &call.arguments {
                            Value::String(raw) => raw.clone(),
                            other => other.to_string(),
                        };
                        json!({
                            "id": wire_id(&call.id),
                            "type": "function",
                            "function": {"name": call.name, "arguments": arguments},
                        })
                    })
                    .collect();
            }
            wire
        }
        Message::Tool {
            call_id,
            name,
            content,
            ..
        } => json!({
            "role": "tool",
            "tool_call_id": wire_id(call_id),
            "name": name,
            "content": content,
        }),
    }
}

// MARK: Wire format

#[derive(Deserialize)]
struct WireResponse {
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
}

#[derive(Deserialize)]
struct WireChoice {
    message: WireMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct WireMessage {
    /// A string, or with reasoning models, a list of chunks.
    content: Option<Value>,
    tool_calls: Option<Vec<WireToolCall>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireChunk {
    Text {
        text: String,
    },
    Thinking {
        thinking: Vec<WireChunk>,
    },
    /// References and other chunks carry nothing to show.
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WireToolCall {
    id: Option<String>,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: String,
}

#[derive(Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> Mistral {
        Mistral::new(
            "mistral",
            MistralConfig {
                base_url: MistralConfig::DEFAULT_BASE_URL.to_owned(),
                model: "mistral-medium-latest".to_owned(),
                api_key: "key".to_owned(),
                max_tokens: Some(1024),
                temperature: None,
                reasoning_effort: Some("high".to_owned()),
            },
        )
    }

    #[test]
    fn test_wire_id_keeps_mistral_ids_and_maps_others_stably() {
        assert_eq!(wire_id("D681PevKs"), "D681PevKs");
        let mapped = wire_id("toolu_01ABC");
        assert_eq!(mapped.len(), 9);
        assert!(mapped.bytes().all(|byte| byte.is_ascii_alphanumeric()));
        assert_eq!(mapped, wire_id("toolu_01ABC"));
        assert_ne!(mapped, wire_id("toolu_01ABD"));
    }

    #[test]
    fn test_response_splits_thinking_and_keeps_chunks_for_replay() {
        let chunks = json!([
            {"type": "thinking", "signature": "sig", "thinking": [
                {"type": "text", "text": "Check the clock."},
            ]},
            {"type": "text", "text": "Let me look."},
        ]);
        let wire: WireResponse = serde_json::from_value(json!({
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": chunks,
                    "tool_calls": [{
                        "id": "D681PevKs",
                        "type": "function",
                        "function": {"name": "now", "arguments": "{}"},
                    }],
                },
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
        }))
        .unwrap();
        let response = response_from(wire).unwrap();
        assert_eq!(response.finish, FinishReason::ToolCalls);
        assert_eq!(response.usage.input_tokens, 10);
        let Message::Assistant {
            content,
            reasoning,
            tool_calls,
            native,
        } = &response.message
        else {
            panic!("not an assistant message");
        };
        assert_eq!(content, "Let me look.");
        assert_eq!(reasoning.as_deref(), Some("Check the clock."));
        assert_eq!(tool_calls[0].id, "D681PevKs");
        assert_eq!(tool_calls[0].arguments, json!({}));

        let replayed = wire_message(&response.message);
        assert_eq!(replayed["content"], chunks);
        assert_eq!(replayed["tool_calls"][0]["id"], "D681PevKs");
        assert!(matches!(native, Some(Native::Mistral { .. })));
    }

    #[test]
    fn test_response_reads_plain_text_and_model_length() {
        let wire: WireResponse = serde_json::from_value(json!({
            "choices": [{
                "finish_reason": "model_length",
                "message": {"role": "assistant", "content": "Hi"},
            }],
        }))
        .unwrap();
        let response = response_from(wire).unwrap();
        assert_eq!(response.finish, FinishReason::Length);
        assert!(matches!(
            response.message,
            Message::Assistant { ref content, native: None, .. } if content == "Hi"
        ));
    }

    #[test]
    fn test_body_maps_foreign_tool_ids_consistently() {
        let messages = [
            Message::user("time?"),
            Message::Assistant {
                content: String::new(),
                reasoning: Some("from another provider".to_owned()),
                tool_calls: vec![ToolCall {
                    id: "toolu_01ABC".to_owned(),
                    name: "now".to_owned(),
                    arguments: json!({}),
                }],
                native: Some(Native::Anthropic { content: vec![] }),
            },
            Message::Tool {
                call_id: "toolu_01ABC".to_owned(),
                name: "now".to_owned(),
                content: "noon".to_owned(),
                error: false,
            },
        ];
        let body = provider().body(Request {
            messages: &messages,
            tools: &[],
            tool_choice: ToolChoice::Auto,
            format: None,
        });
        let wire = body["messages"].as_array().unwrap();
        assert_eq!(wire[1]["content"], "");
        assert_eq!(wire[1]["tool_calls"][0]["id"], wire[2]["tool_call_id"]);
        assert_eq!(wire[2]["name"], "now");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["max_tokens"], 1024);
        assert!(body.get("tools").is_none());
    }

    /// Calls the live API: `MISTRAL_API_KEY=… cargo test -p ivllm -- --ignored
    /// live_mistral`. `MISTRAL_MODEL` picks the model.
    #[tokio::test]
    #[ignore = "calls the Mistral API"]
    async fn live_mistral_tool_round_trip() {
        use crate::message::ToolDefinition;

        let provider = Mistral::new(
            "mistral",
            MistralConfig {
                base_url: MistralConfig::DEFAULT_BASE_URL.to_owned(),
                model: std::env::var("MISTRAL_MODEL")
                    .unwrap_or_else(|_| "mistral-medium-latest".to_owned()),
                api_key: std::env::var(MistralConfig::DEFAULT_API_KEY_ENV).unwrap(),
                max_tokens: Some(2048),
                temperature: None,
                reasoning_effort: std::env::var("MISTRAL_EFFORT").ok(),
            },
        );
        let tools = [ToolDefinition {
            name: "now".to_owned(),
            description: "Returns the current time.".to_owned(),
            parameters: json!({"type": "object", "properties": {}})
                .try_into()
                .unwrap(),
        }];
        let mut messages = vec![
            Message::System {
                content: "Use tools to answer.".to_owned(),
            },
            Message::user("What time is it? Call `now`."),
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
        eprintln!(
            "first: {:?} {:?}\n{:#?}",
            first.finish, first.usage, first.message
        );
        let Message::Assistant { tool_calls, .. } = &first.message else {
            unreachable!()
        };
        let call = tool_calls.first().expect("a tool call").clone();
        messages.push(first.message.clone());
        messages.push(Message::Tool {
            call_id: call.id,
            name: call.name,
            content: "12:00 UTC".to_owned(),
            error: false,
        });
        let second = provider.complete(request(&messages, &tools)).await.unwrap();
        eprintln!(
            "second: {:?} {:?}\n{:#?}",
            second.finish, second.usage, second.message
        );
        assert_eq!(second.finish, FinishReason::Stop);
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
    fn test_images_follow_the_text_as_bare_data_urls() {
        assert_eq!(
            wire_message(&with_image()),
            json!({"role": "user", "content": [
                {"type": "text", "text": "What's this? [image #1]"},
                {"type": "image_url", "image_url": "data:image/png;base64,iVBORw=="},
            ]})
        );
    }
}
