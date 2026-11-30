//! Provider-neutral conversations, and clients for LLM providers.

pub mod message;
pub mod openai;
pub mod provider;

pub use message::{ConversationId, ConversationStatus, Message, ToolCall, ToolDefinition};
pub use openai::{OpenAiCompatible, OpenAiConfig, SendReasoning};
pub use provider::{FinishReason, Provider, ProviderError, Request, Response, ToolChoice, Usage};
