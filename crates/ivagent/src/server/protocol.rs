//! What a harness and its clients say to each other, beyond MCP.
//!
//! A client's calls are the tools that `/mcp` serves to everyone, made as tasks.
//! Everything else it does is at [`CONTROL`](super::CONTROL), an MCP server too:
//! each [`Method`] is a tool there, and an instance is an event type, whose
//! events are [`Notice`]s. [`Client`](super::Client) makes all of this one
//! connection.

use std::fmt;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivcore::{CallOutcome, ImageHash, InstanceId, NodeId, Principal, RecordId, Schema, SessionId};
use ivcore::{RecordView, TreeSnapshot};
use ivllm::{ConversationId, ConversationStatus, Message, Part};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::address::Side;
use crate::lend::{Lent, LentCall};
use crate::store::{Entry, Session};
use crate::trigger::Trigger;

/// The version of the protocol. A client and a harness of different ones
/// don't talk.
pub const VERSION: u32 = 3;

/// A tool at [`CONTROL`](super::CONTROL), as its arguments.
pub trait Method: Serialize + DeserializeOwned + Send {
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    type Reply: Serialize + DeserializeOwned + Send;
}

macro_rules! methods {
    ($($params:ident => $name:literal -> $reply:ty: $description:literal;)*) => {
        $(impl Method for $params {
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $description;
            type Reply = $reply;
        })*

        /// Every [`Method`]'s name and description.
        pub(super) const METHODS: &[(&str, &str)] = &[$(($name, $description)),*];
    };
}

methods! {
    Describe => "harness.describe" -> Welcome:
        "Says who the client is taken for, and what it can call.";
    MakeInstance => "instances.create" -> Made:
        "Makes an instance of the image's exported world, with what you lend it.";
    ListInstances => "instances.list" -> Vec<InstanceInfo>: "Lists your instances.";
    CloseInstance => "instances.close" -> ():
        "Closes an instance, cancelling what's running in it.";
    TakeLoanCalls => "loans.take" -> Vec<LoanCallId>:
        "Takes calls to what you lent an instance, or says you're still making them.";
    AnswerLoanCall => "loans.answer" -> bool: "Says how a call you took went.";
    SayToCall => "calls.say" -> bool: "Tells a running call's agent something.";
    CreateSession => "sessions.create" -> SessionInfo: "Starts a session.";
    ListSessions => "sessions.list" -> Vec<SessionInfo>: "Lists your sessions.";
    ReadSession => "sessions.read" -> Vec<Entry>: "Reads a session's messages.";
    ReadConversation => "conversations.read" -> Vec<Message>:
        "Reads a conversation that ran in an instance.";
}

/// What the `_meta` of a call to an exported tool may say, by key. They need the
/// call to be a task.
pub mod meta {
    /// The instance to call into, rather than one made for the call.
    pub const INSTANCE: &str = "iv/instance";
    /// The session the call is in, as a [`SessionRef`](super::SessionRef),
    /// whichever profile that's with, or `null` for none.
    pub const SESSION: &str = "iv/session";
    /// What in the client made the call, e.g. `tui` or `trigger:voice`.
    pub const CALLER: &str = "iv/caller";
}

/// The event type of what happens in an instance, which the subscription's
/// arguments, [`Subscribe`], name.
pub const INSTANCE_EVENT: &str = "instance";

/// Subscribes to an instance. The first event is a [`Snapshot`], and the rest are
/// [`Notice`]s.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Subscribe {
    pub instance: InstanceRef,
    /// Whether an instance that lasts as long as a connection lasts as long as
    /// this subscription, in place of any earlier one.
    #[serde(default)]
    pub hold: bool,
}

/// What an instance was like when a client subscribed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Snapshot {
    #[serde(rename = "iv/attached")]
    Attached(Attached),
}

/// Names a session to its owner, who can't make one up. A call that continues a
/// session takes one, and returns it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionRef(String);

impl SessionRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for SessionRef {
    fn from(signed: String) -> Self {
        Self(signed)
    }
}

/// Names an export instance, whichever server runs it. It's only text: each
/// harness that does has an id of its own for the instance.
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
pub struct Describe {}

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
    /// What a client may lend an instance for, by input.
    #[serde(default)]
    pub inputs: IndexMap<String, Input>,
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

/// An instance the image takes, which a client may lend.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Input {
    /// Whether the image can go without it.
    pub optional: bool,
    pub profiles: IndexMap<String, InputProfile>,
}

/// What an [`Input`] needs, or can use.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputProfile {
    pub interface: String,
    /// Whether the image can go without it.
    pub optional: bool,
}

// MARK: Instances

/// How long an export instance lasts, unless it's closed first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Lifetime {
    /// As long as the client that made it is subscribed to it. If that ends,
    /// the instance is kept a little while, for the client to connect again and
    /// take it back with [`ResumeInstance`].
    Connection,
    /// Until its time limit, whoever is connected: `seconds`, or the most the
    /// harness allows, whichever is less.
    Detached { seconds: Option<u64> },
}

/// Makes an instance, without attaching to it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MakeInstance {
    pub lifetime: Lifetime,
    /// What the client lends it, by input.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub lends: IndexMap<String, Lent>,
}

/// An instance, and what its client needs to lend it what it said it would.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Made {
    #[serde(flatten)]
    pub info: InstanceInfo,
    /// By input. Nobody else can make calls in the client's place without it.
    #[serde(default)]
    pub secrets: IndexMap<String, LoanSecret>,
}

/// Makes an instance and attaches to it.
#[derive(Clone, Debug)]
pub struct CreateInstance {
    pub lifetime: Lifetime,
}

/// Makes an instance that's lent something, and attaches to it.
#[derive(Clone, Debug)]
pub struct LendInstance {
    pub lifetime: Lifetime,
    pub lends: IndexMap<String, Lent>,
}

#[derive(Clone, Debug)]
pub struct AttachInstance {
    pub instance: InstanceRef,
}

/// Attaches to an instance in place of the client that made it, which is this
/// one on an earlier connection. One that lasts as long as a connection lasts
/// as long as this one instead, even if the harness hasn't noticed yet that
/// the earlier one dropped.
#[derive(Clone, Debug)]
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
#[derive(Clone, Debug)]
pub struct StartCall {
    pub instance: InstanceRef,
    pub side: Side,
    pub profile: String,
    pub hook: NodeId,
    pub input: Value,
    pub session: Option<SessionRef>,
    /// What in the client made the call, e.g. `tui` or `trigger:voice`.
    pub caller: Option<String>,
}

#[derive(Clone, Debug)]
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

// MARK: Loans

/// The event type of calls to what a client lent an instance, which the
/// subscription's arguments, [`FollowLoan`], name.
pub const LOAN_EVENT: &str = "loan";

/// Lets whoever has it lend what it's for. The harness keeps only its hash.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LoanSecret(String);

impl LoanSecret {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for LoanSecret {
    fn from(secret: String) -> Self {
        Self(secret)
    }
}

impl fmt::Debug for LoanSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LoanSecret(..)")
    }
}

/// What a client lent an instance for its input `input`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loan {
    pub instance: InstanceRef,
    pub input: String,
    pub secret: LoanSecret,
    /// The process that lends it. Of several that have its secret, the last to
    /// follow it does.
    pub lender: Uuid,
}

/// Names a call to something lent.
pub type LoanCallId = Uuid;

/// Follows the calls to what was lent: each event is a [`LoanNotice`]. The calls
/// that an earlier lender took fail, as it may have been partway through them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FollowLoan {
    #[serde(flatten)]
    pub loan: Loan,
}

/// Takes calls, answering with those of them that are the lender's to make. Only
/// those are, and only for as long as it says so again every
/// [`RENEW`](super::loans::RENEW).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TakeLoanCalls {
    #[serde(flatten)]
    pub loan: Loan,
    pub calls: Vec<LoanCallId>,
}

/// Answers a call the lender took. It's refused if the call is over.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnswerLoanCall {
    #[serde(flatten)]
    pub loan: Loan,
    pub call: LoanCallId,
    pub answer: LoanAnswer,
}

/// How a call to something lent went.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoanAnswer {
    Result(Value),
    Error(String),
}

/// What a lender is told.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum LoanNotice {
    /// It's the one that lends from now on. This comes first.
    #[serde(rename = "iv/lending")]
    Lending {},
    /// A call to take.
    #[serde(rename = "iv/call")]
    Call {
        id: LoanCallId,
        #[serde(flatten)]
        call: LentCall,
    },
    /// Nobody waits for the call any longer.
    #[serde(rename = "iv/cancel")]
    Cancel { id: LoanCallId },
    /// It lends nothing any longer, which comes last.
    #[serde(rename = "iv/returned")]
    Returned { reason: Returned },
}

/// Why a loan is over, for a lender.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Returned {
    /// Another process that has its secret lends it now.
    Replaced,
    /// Its instance is closed.
    Closed,
}

// MARK: Sessions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(flatten)]
    pub session: Session,
    pub signed: SessionRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateSession {
    pub profile: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListSessions {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadSession {
    pub session: SessionRef,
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
