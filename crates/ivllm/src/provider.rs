//! The provider interface.

use async_trait::async_trait;
use ivcore::Schema;
use serde::{Deserialize, Serialize};

use crate::message::{Message, ToolDefinition};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ToolChoice {
    #[default]
    Auto,
    /// The tools stay declared but can't be called.
    None,
}

#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
    pub tool_choice: ToolChoice,
    /// Constrains the reply's text to JSON this schema accepts, for
    /// providers that declare structured output.
    pub format: Option<&'a Schema>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    /// Always a [`Message::Assistant`].
    pub message: Message,
    pub finish: FinishReason,
    pub usage: Usage,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    Other(String),
}

impl From<&str> for FinishReason {
    fn from(value: &str) -> Self {
        match value {
            "stop" => FinishReason::Stop,
            "tool_calls" => FinishReason::ToolCalls,
            "length" => FinishReason::Length,
            other => FinishReason::Other(other.to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("request to provider failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// A failure in a provider's SDK that isn't a transport error.
    #[error("request to provider failed: {0}")]
    Sdk(String),
    #[error("provider returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("unexpected response from provider: {0}")]
    Decode(String),
    /// The provider declined the request. Resending it gets the same answer.
    #[error("provider declined the request ({category})")]
    Refusal { category: String },
}

/// The next part of a message a provider is still writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delta {
    pub part: Part,
    pub text: String,
}

/// Which text of an assistant message something is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    Reasoning,
    Content,
}

/// Told of each [`Delta`] as it arrives.
pub type Deltas<'a> = &'a (dyn Fn(Delta) + Sync);

/// An LLM provider, configured with a model.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Returns the name the provider was configured under.
    fn name(&self) -> &str;

    fn model(&self) -> &str;

    /// Sends the conversation in `request` and returns the next assistant
    /// message.
    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError>;

    /// Does what [`Provider::complete`] does, telling `deltas` what the model
    /// writes meanwhile. Each part's deltas join into the start of what the
    /// message ends up with. A provider that doesn't stream tells it nothing.
    async fn stream(
        &self,
        request: Request<'_>,
        deltas: Deltas<'_>,
    ) -> Result<Response, ProviderError> {
        let _ = deltas;
        self.complete(request).await
    }
}
