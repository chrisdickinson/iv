//! Conversation storage, and the events agents publish as they converse.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivcore::{Authority, Principal, RecordId, SessionId, SessionKey};
use ivllm::{ConversationId, ConversationStatus, Delta, Message};
use serde::{Deserialize, Serialize};

use crate::inbox::SaidId;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    /// Who the session belongs to.
    pub owner: Principal,
    pub agent: String,
    pub title: String,
    pub created_at: DateTime<Utc>,
}

/// A message in a session's transcript.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub conversation: ConversationId,
    pub agent: String,
    pub message: Message,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug)]
pub struct NewConversation<'a> {
    pub agent: &'a str,
    pub session: Option<SessionId>,
    /// The facilitator record starting the conversation.
    pub record: RecordId,
    pub provider: &'a str,
    pub model: &'a str,
}

#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn create_session(
        &self,
        owner: &Principal,
        agent: &str,
        title: &str,
    ) -> anyhow::Result<Session>;

    /// Returns `owner`'s sessions, newest first.
    async fn sessions(&self, owner: &Principal) -> anyhow::Result<Vec<Session>>;

    /// Returns a session, if there is one, whoever owns it.
    async fn session(&self, id: SessionId) -> anyhow::Result<Option<Session>>;

    /// Returns the key the session ids given to MCP clients are signed with:
    /// the same one for as long as the sessions are kept.
    async fn session_key(&self) -> anyhow::Result<SessionKey>;

    /// Returns the messages of every conversation in `session`, oldest
    /// first.
    async fn transcript(&self, session: SessionId) -> anyhow::Result<Vec<Entry>>;

    async fn create_conversation(&self, new: NewConversation<'_>)
    -> anyhow::Result<ConversationId>;

    /// Returns the newest inactive conversation `agent` holds in `session`.
    async fn resumable(
        &self,
        session: SessionId,
        agent: &str,
    ) -> anyhow::Result<Option<ConversationId>>;

    /// Returns the conversation the facilitator record `record` holds: the one
    /// it started, or continued.
    async fn held_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>>;

    /// Records that `record` continues the conversation, rather than whichever
    /// held it before.
    async fn hold(&self, conversation: ConversationId, record: RecordId) -> anyhow::Result<()>;

    async fn messages(&self, conversation: ConversationId) -> anyhow::Result<Vec<Message>>;

    async fn append(&self, conversation: ConversationId, message: &Message) -> anyhow::Result<()>;

    /// Appends `message`, which is what was `said` to the conversation's call.
    /// A store that keeps what's said until it's heard forgets it at the same
    /// time, so it's heard once whatever happens.
    async fn hear(
        &self,
        conversation: ConversationId,
        message: &Message,
        _said: SaidId,
    ) -> anyhow::Result<()> {
        self.append(conversation, message).await
    }

    async fn set_status(
        &self,
        conversation: ConversationId,
        status: ConversationStatus,
    ) -> anyhow::Result<()>;
}

/// Published as agents converse, for live display. One channel carries every
/// export instance's, so whoever forwards them checks `authority` first.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    Message {
        conversation: ConversationId,
        session: Option<SessionId>,
        /// The Root Frame of the call the conversation runs in.
        root: RecordId,
        /// Who that call is for and by.
        authority: Authority,
        agent: Arc<str>,
        message: Message,
    },
    /// More of a message its agent's model is writing. The whole message
    /// follows, unless writing it fails.
    Delta {
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        authority: Authority,
        agent: Arc<str>,
        /// How many bytes of the message's part came before this.
        at: usize,
        delta: Delta,
    },
    Status {
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        authority: Authority,
        agent: Arc<str>,
        status: ConversationStatus,
    },
    /// A conversation started running: what the user says while it runs
    /// goes to `inbox`, which it drains at each turn boundary.
    Inbox {
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        authority: Authority,
        agent: Arc<str>,
        inbox: Arc<crate::inbox::Inbox>,
    },
}

impl AgentEvent {
    /// Who the call the event is of is for and by.
    pub fn authority(&self) -> &Authority {
        match self {
            Self::Message { authority, .. }
            | Self::Delta { authority, .. }
            | Self::Status { authority, .. }
            | Self::Inbox { authority, .. } => authority,
        }
    }
}

// MARK: Memory

/// A [`ConversationStore`] that keeps everything in memory.
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
    session_key: Option<SessionKey>,
    sessions: Vec<Session>,
    conversations: IndexMap<ConversationId, Conversation>,
}

#[derive(Debug)]
struct Conversation {
    agent: String,
    record: RecordId,
    session: Option<SessionId>,
    status: ConversationStatus,
    messages: Vec<(Message, DateTime<Utc>)>,
}

impl MemoryStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, Memory> {
        // A panic while holding the lock cannot leave `Memory` inconsistent:
        // every mutation is a single push or assignment.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl ConversationStore for MemoryStore {
    async fn create_session(
        &self,
        owner: &Principal,
        agent: &str,
        title: &str,
    ) -> anyhow::Result<Session> {
        let session = Session {
            id: SessionId::generate(),
            owner: owner.clone(),
            agent: agent.to_owned(),
            title: title.to_owned(),
            created_at: Utc::now(),
        };
        self.lock().sessions.push(session.clone());
        Ok(session)
    }

    async fn sessions(&self, owner: &Principal) -> anyhow::Result<Vec<Session>> {
        let memory = self.lock();
        let sessions = memory.sessions.iter().rev();
        Ok(sessions
            .filter(|session| session.owner == *owner)
            .cloned()
            .collect())
    }

    async fn session(&self, id: SessionId) -> anyhow::Result<Option<Session>> {
        let memory = self.lock();
        Ok(memory.sessions.iter().find(|s| s.id == id).cloned())
    }

    async fn session_key(&self) -> anyhow::Result<SessionKey> {
        let mut memory = self.lock();
        let key = memory.session_key.get_or_insert_with(SessionKey::generate);
        Ok(key.clone())
    }

    async fn transcript(&self, session: SessionId) -> anyhow::Result<Vec<Entry>> {
        let memory = self.lock();
        Ok(memory
            .conversations
            .iter()
            .filter(|(_, conversation)| conversation.session == Some(session))
            .flat_map(|(id, conversation)| {
                conversation.messages.iter().map(|(message, at)| Entry {
                    conversation: *id,
                    agent: conversation.agent.clone(),
                    message: message.clone(),
                    at: *at,
                })
            })
            .collect())
    }

    async fn create_conversation(
        &self,
        new: NewConversation<'_>,
    ) -> anyhow::Result<ConversationId> {
        let id = ConversationId::generate();
        self.lock().conversations.insert(
            id,
            Conversation {
                agent: new.agent.to_owned(),
                record: new.record,
                session: new.session,
                status: ConversationStatus::InProgress,
                messages: Vec::new(),
            },
        );
        Ok(id)
    }

    async fn resumable(
        &self,
        session: SessionId,
        agent: &str,
    ) -> anyhow::Result<Option<ConversationId>> {
        Ok(self
            .lock()
            .conversations
            .iter()
            .rev()
            .find(|(_, conversation)| {
                conversation.session == Some(session)
                    && conversation.agent == agent
                    && conversation.status == ConversationStatus::Inactive
            })
            .map(|(id, _)| *id))
    }

    async fn held_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>> {
        Ok(self
            .lock()
            .conversations
            .iter()
            .find(|(_, conversation)| conversation.record == record)
            .map(|(id, _)| *id))
    }

    async fn hold(&self, conversation: ConversationId, record: RecordId) -> anyhow::Result<()> {
        self.lock()
            .conversations
            .get_mut(&conversation)
            .ok_or_else(|| anyhow::anyhow!("no conversation `{conversation}`"))?
            .record = record;
        Ok(())
    }

    async fn messages(&self, conversation: ConversationId) -> anyhow::Result<Vec<Message>> {
        let memory = self.lock();
        let conversation = memory
            .conversations
            .get(&conversation)
            .ok_or_else(|| anyhow::anyhow!("no conversation `{conversation}`"))?;
        Ok(conversation
            .messages
            .iter()
            .map(|(message, _)| message.clone())
            .collect())
    }

    async fn append(&self, conversation: ConversationId, message: &Message) -> anyhow::Result<()> {
        self.lock()
            .conversations
            .get_mut(&conversation)
            .ok_or_else(|| anyhow::anyhow!("no conversation `{conversation}`"))?
            .messages
            .push((message.clone(), Utc::now()));
        Ok(())
    }

    async fn set_status(
        &self,
        conversation: ConversationId,
        status: ConversationStatus,
    ) -> anyhow::Result<()> {
        self.lock()
            .conversations
            .get_mut(&conversation)
            .ok_or_else(|| anyhow::anyhow!("no conversation `{conversation}`"))?
            .status = status;
        Ok(())
    }
}
