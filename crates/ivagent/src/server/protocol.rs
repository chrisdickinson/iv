//! What a harness and its clients say to each other: JSON-RPC 2.0, as MCP
//! is. The harness's methods are named `iv/…`.
//!
//! A client says [`Hello`] first. Then it creates an export instance, or
//! attaches to one, and is sent [`Notice`]s of what happens in it until it
//! disconnects.

use std::fmt;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivcore::{CallOutcome, ImageHash, InstanceId, NodeId, Principal, RecordId, Schema, SessionId};
use ivcore::{RecordView, TreeSnapshot};
use ivllm::{ConversationId, ConversationStatus, Message, Part};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::Side;
use crate::store::{Entry, Session};
use crate::trigger::Trigger;

/// The version of the protocol. A client and a harness of different ones
/// don't talk.
pub const VERSION: u32 = 1;

/// A request, as its params.
pub trait Method: Serialize + DeserializeOwned + Send {
    const NAME: &'static str;
    type Reply: Serialize + DeserializeOwned + Send;
}

macro_rules! methods {
    ($($params:ident => $name:literal -> $reply:ty;)*) => {
        $(impl Method for $params {
            const NAME: &'static str = $name;
            type Reply = $reply;
        })*
    };
}

methods! {
    Hello => "iv/hello" -> Welcome;
    CreateInstance => "iv/instances/create" -> Attached;
    AttachInstance => "iv/instances/attach" -> Attached;
    ResumeInstance => "iv/instances/resume" -> Attached;
    ListInstances => "iv/instances/list" -> Vec<InstanceInfo>;
    CloseInstance => "iv/instances/close" -> ();
    StartCall => "iv/calls/start" -> RecordId;
    CancelCall => "iv/calls/cancel" -> ();
    SayToCall => "iv/calls/say" -> bool;
    CreateSession => "iv/sessions/create" -> Session;
    ListSessions => "iv/sessions/list" -> Vec<Session>;
    ReadSession => "iv/sessions/read" -> Vec<Entry>;
    ReadConversation => "iv/conversations/read" -> Vec<Message>;
}

/// Names an export instance to the harness holding it, and to the one that
/// takes over a detached instance after a restart. It's only text: each harness
/// has an id of its own for the instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceRef(String);

impl InstanceRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<InstanceId> for InstanceRef {
    fn from(id: InstanceId) -> Self {
        Self(id.to_string())
    }
}

impl From<String> for InstanceRef {
    fn from(id: String) -> Self {
        Self(id)
    }
}

impl fmt::Display for InstanceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// MARK: Greeting

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// What the client is, for logs, e.g. `ivtui`.
    pub client: String,
}

/// Who the harness takes the client for, and what it can call.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u32,
    /// Whose instances and sessions the client uses.
    pub owner: Principal,
    /// Who the client's calls are made by.
    pub actor: Principal,
    pub image: ImageHash,
    /// The image's exported profiles, by name.
    pub image_profiles: IndexMap<String, Profile>,
    /// The runner's own patches, by name.
    pub runner_profiles: IndexMap<String, Profile>,
    pub triggers: Vec<Trigger>,
}

impl Welcome {
    /// Returns the profiles `side` offers.
    pub fn profiles(&self, side: Side) -> &IndexMap<String, Profile> {
        match side {
            Side::Image => &self.image_profiles,
            Side::Runner => &self.runner_profiles,
        }
    }
}

/// What a caller sees of an exported profile's patch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub hooks: IndexMap<NodeId, Schema>,
    /// What calling each hook does, where the image says.
    #[serde(default)]
    pub descriptions: IndexMap<NodeId, String>,
    pub terminals: IndexMap<NodeId, Schema>,
    /// Whether every provider its agents run on takes images.
    pub images: bool,
    /// Whether an agent of its can continue a conversation from earlier in the
    /// session.
    #[serde(default)]
    pub continues: bool,
}

// MARK: Instances

/// How long an export instance lasts, unless it's closed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lifetime {
    /// Until the client that made it hangs up. If its connection drops
    /// instead, the instance is kept a little while, for the client to
    /// connect again and take it back with [`ResumeInstance`].
    Connection,
    /// Until its time limit, whoever is connected: `seconds`, or the most the
    /// harness allows, whichever is less.
    Detached { seconds: Option<u64> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateInstance {
    pub lifetime: Lifetime,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachInstance {
    pub instance: InstanceRef,
}

/// Attaches to an instance in place of the client that made it, which is this
/// one on an earlier connection. One that lasts as long as a connection lasts
/// as long as this one instead, even if the harness hasn't noticed yet that
/// the earlier one dropped.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeInstance {
    pub instance: InstanceRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListInstances {}

/// Closes an instance, answering once everything made in it is disposed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CloseInstance {
    pub instance: InstanceRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceInfo {
    pub instance: InstanceRef,
    pub created_at: DateTime<Utc>,
    /// When its time limit is up. One without a limit closes with the
    /// connection that made it.
    pub expires_at: Option<DateTime<Utc>>,
    /// How many calls into it are running.
    pub running: usize,
}

/// An instance the client is sent notices of from now on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attached {
    #[serde(flatten)]
    pub info: InstanceInfo,
    /// The calls made into it, oldest first: those running, and the last few
    /// that ended.
    pub calls: Vec<CallInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallInfo {
    pub root: RecordId,
    pub side: Side,
    pub profile: String,
    pub session: Option<SessionId>,
    /// How it ended, if it has.
    pub outcome: Option<CallOutcome>,
}

// MARK: Calls

/// Calls a patch, answering with its Root Frame once it's started. How it
/// ends comes as [`Notice::Ended`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartCall {
    pub instance: InstanceRef,
    pub side: Side,
    pub profile: String,
    pub hook: NodeId,
    pub input: Value,
    pub session: Option<SessionId>,
    /// What in the client made the call, e.g. `tui` or `trigger:voice`.
    pub caller: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CancelCall {
    pub instance: InstanceRef,
    pub root: RecordId,
}

/// Tells a running call's conversation something, to hear at its next turn.
/// Answers whether there was one to hear it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SayToCall {
    pub instance: InstanceRef,
    pub root: RecordId,
    pub text: String,
}

// MARK: Sessions

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateSession {
    pub profile: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListSessions {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadSession {
    pub session: SessionId,
}

/// Reads a conversation that ran in an instance, e.g. a subagent's, which
/// belongs to no session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadConversation {
    pub instance: InstanceRef,
    pub conversation: ConversationId,
}

// MARK: Notices

/// What a client is told without asking, about an instance it's attached to.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Notice {
    #[serde(rename = "iv/message")]
    Message {
        instance: InstanceRef,
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        agent: String,
        message: Message,
    },
    /// More of a message an agent's model is writing, for showing until the
    /// [`Notice::Message`] with all of it comes. None does if writing it fails.
    /// A client may miss some, or attach partway through: `at` says where the
    /// text goes.
    #[serde(rename = "iv/delta")]
    Delta {
        instance: InstanceRef,
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        agent: String,
        part: Part,
        /// How many bytes of the message's part came before this.
        at: usize,
        text: String,
    },
    #[serde(rename = "iv/status")]
    Status {
        instance: InstanceRef,
        conversation: ConversationId,
        root: RecordId,
        status: ConversationStatus,
    },
    /// What's running in the instance, whenever that changes.
    #[serde(rename = "iv/tree")]
    Tree {
        instance: InstanceRef,
        records: Vec<RecordView>,
    },
    #[serde(rename = "iv/ended")]
    Ended {
        instance: InstanceRef,
        root: RecordId,
        outcome: CallOutcome,
    },
    /// The client fell behind and missed messages, which it can read back.
    #[serde(rename = "iv/missed")]
    Missed { instance: InstanceRef },
    /// The instance is closed, with every call into it. It's the last notice
    /// of it. None comes when the harness stops and keeps the instance for the
    /// next one: the connection just ends.
    #[serde(rename = "iv/closed")]
    Closed {
        instance: InstanceRef,
        reason: Closed,
    },
}

impl Notice {
    pub(crate) fn tree(instance: InstanceRef, tree: TreeSnapshot) -> Self {
        Self::Tree {
            instance,
            records: tree.records,
        }
    }
}

/// Why an instance closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Closed {
    /// A client asked.
    Asked,
    /// The client that made it disconnected.
    Disconnected,
    /// Its time limit was up.
    Expired,
    /// The harness is shutting down.
    Shutdown,
}

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Asked => "it was closed",
            Self::Disconnected => "the client that made it disconnected",
            Self::Expired => "its time limit was up",
            Self::Shutdown => "the harness is shutting down",
        })
    }
}
