//! A client for OpenAI-compatible chat completion APIs, such as LM Studio's.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::message::{Message, ToolCall};
use crate::provider::{
    FinishReason, Provider, ProviderError, Request, Response, ToolChoice, Usage,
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
    /// Whether to send the model's reasoning back with the rest of its turn,
    /// as models trained for interleaved thinking expect. Without it, such a
    /// model re-plans from scratch after every tool call. Some servers reject
    /// the field.
    pub send_reasoning: bool,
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
        // Reasoning is sent back only within the current turn: the messages
        // after the last user message.
        let turn = request
            .messages
            .iter()
            .rposition(|message| matches!(message, Message::User { .. }))
            .map_or(0, |index| index + 1);
        let messages = request
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                wire_message(message, self.config.send_reasoning && index >= turn)
            })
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
                ToolChoice::Required => "required",
                ToolChoice::None => "none",
            };
            body.insert("tool_choice".to_owned(), json!(choice));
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
impl Provider for OpenAiCompatible {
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
        let mut builder = self.client.post(url).json(&self.body(request));
        if let Some(key) = &self.config.api_key {
            builder = builder.bearer_auth(key);
        }
        let response = builder.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::Status {
                status: status.as_u16(),
                body,
            });
        }
        let wire: WireResponse = response
            .json()
            .await
            .map_err(|error| ProviderError::Decode(error.to_string()))?;
        let choice = wire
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
        let usage = wire.usage.map_or_else(Usage::default, |usage| Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        });
        Ok(Response {
            message: Message::Assistant {
                content: choice.message.content.unwrap_or_default(),
                reasoning: choice
                    .message
                    .reasoning_content
                    .filter(|reasoning| !reasoning.is_empty()),
                tool_calls,
            },
            finish: choice
                .finish_reason
                .as_deref()
                .map_or(FinishReason::Stop, FinishReason::from),
            usage,
        })
    }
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
        Message::User { content } => json!({"role": "user", "content": content}),
        Message::Assistant {
            content,
            reasoning: thought,
            tool_calls,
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
    prompt_tokens: u64,
    completion_tokens: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::message::ToolCall;
    use crate::provider::ToolChoice;

    #[test]
    fn test_body_sends_reasoning_only_within_current_turn() {
        let provider = OpenAiCompatible::new(
            "local",
            OpenAiConfig {
                base_url: "http://localhost".to_owned(),
                model: "model".to_owned(),
                api_key: None,
                max_tokens: None,
                temperature: None,
                reasoning_effort: None,
                send_reasoning: true,
            },
        );
        let thinking = |thought: &str, id: &str| Message::Assistant {
            content: String::new(),
            reasoning: Some(thought.to_owned()),
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: "now".to_owned(),
                arguments: json!({}),
            }],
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
        let body = provider.body(Request {
            messages: &messages,
            tools: &[],
            tool_choice: ToolChoice::Auto,
        });
        let sent: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message.get("reasoning_content").cloned())
            .collect();
        assert_eq!(sent, [None, None, None, None, Some(json!("this turn"))]);
    }
}
