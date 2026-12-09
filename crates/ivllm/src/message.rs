//! Messages, in a form any provider's schema can be projected from.

use std::fmt;
use std::str::FromStr;

use ivcore::Schema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
        /// Images that go with the text, after it. The text may refer to
        /// them by position, e.g. `[image #1]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    Assistant {
        #[serde(default)]
        content: String,
        /// Reasoning the provider exposed alongside the reply. It is kept
        /// for display and never sent back.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        /// The reply as the provider sent it, for providers that need it
        /// back verbatim. Others ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<Native>,
    },
    Tool {
        call_id: String,
        name: String,
        content: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        error: bool,
    },
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Message::System {
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Message::User {
            content: content.into(),
            images: Vec::new(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Message::Assistant {
            content: content.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            native: None,
        }
    }

    pub fn role(&self) -> &'static str {
        match self {
            Message::System { .. } => "system",
            Message::User { .. } => "user",
            Message::Assistant { .. } => "assistant",
            Message::Tool { .. } => "tool",
        }
    }

    /// Returns the tool calls an assistant message makes.
    pub fn tool_calls(&self) -> &[ToolCall] {
        match self {
            Message::Assistant { tool_calls, .. } => tool_calls,
            _ => &[],
        }
    }
}

/// An image in a user message: its bytes, base64-encoded, and their media
/// type.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`: the types every
    /// provider with image input takes.
    pub media_type: String,
    /// Standard base64, padded.
    pub data: String,
}

impl Image {
    /// The media types providers take.
    pub const MEDIA_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

    /// Returns the image as a `data:` URL, as OpenAI-style APIs take it.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.data)
    }

    /// Returns the media type's subtype, e.g. `png`.
    pub fn format(&self) -> &str {
        self.media_type
            .strip_prefix("image/")
            .unwrap_or(&self.media_type)
    }
}

/// Elides the data, which may be megabytes.
impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image")
            .field("media_type", &self.media_type)
            .field("data", &format_args!("<{} bytes base64>", self.data.len()))
            .finish()
    }
}

/// A request from the model to invoke a tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Links the call to its result.
    pub id: String,
    pub name: String,
    /// The arguments as parsed JSON. Arguments that fail to parse are kept as
    /// the raw string, so validation reports them to the model.
    pub arguments: Value,
}

/// An assistant reply in a provider's wire format.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "snake_case")]
pub enum Native {
    /// Messages API content blocks. Thinking blocks are signed over the
    /// conversation before them, so a reply rebuilt from `content` and
    /// `tool_calls` would invalidate them.
    Anthropic { content: Vec<Value> },
    /// Converse content blocks, in Converse's JSON shape. Reasoning is signed
    /// like Anthropic's thinking.
    Bedrock { content: Vec<Value> },
    /// Chat completion content chunks. Thinking chunks carry signatures for
    /// replay.
    Mistral { content: Vec<Value> },
}

/// A tool as presented to the provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Schema,
}

// MARK: Conversations

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConversationId(Uuid);

impl ConversationId {
    pub fn generate() -> Self {
        Self(Uuid::now_v7())
    }

    #[inline]
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl From<Uuid> for ConversationId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "sqlx",
    sqlx(type_name = "conversation_status", rename_all = "snake_case")
)]
pub enum ConversationStatus {
    InProgress,
    /// Quiesced: no further messages until another prompt is sent.
    Inactive,
    /// Ended by an exit requirement; never resumed.
    Concluded,
}

impl ConversationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConversationStatus::InProgress => "in_progress",
            ConversationStatus::Inactive => "inactive",
            ConversationStatus::Concluded => "concluded",
        }
    }
}

impl fmt::Display for ConversationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConversationStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "in_progress" => Ok(ConversationStatus::InProgress),
            "inactive" => Ok(ConversationStatus::Inactive),
            "concluded" => Ok(ConversationStatus::Concluded),
            other => Err(format!("unknown conversation status `{other}`")),
        }
    }
}
