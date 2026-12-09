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

/// Removes `<think>` tags wrapping the start of `content`. Models sometimes
/// put their note on what they're doing next in them; left in, the tags show
/// up in the transcript and the model copies them into later replies.
fn untag(content: String) -> String {
    let Some(rest) = content.trim_start().strip_prefix("<think>") else {
        return content;
    };
    let Some((note, reply)) = rest.split_once("</think>") else {
        return rest.trim().to_owned();
    };
    [note.trim(), reply.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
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
}
