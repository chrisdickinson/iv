//! Conversation storage, and the events agents publish as they converse.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivcore::{RecordId, SessionId};
use ivllm::{ConversationId, ConversationStatus, Message};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub agent: String,
    pub title: String,
    pub created_at: DateTime<Utc>,
}

/// A message in a session's transcript.
#[derive(Clone, Debug, PartialEq)]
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
    /// The facilitator record that started the conversation.
    pub record: RecordId,
    pub provider: &'a str,
    pub model: &'a str,
}

#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn create_session(&self, agent: &str, title: &str) -> anyhow::Result<SessionId>;

    /// Returns every session, newest first.
    async fn sessions(&self) -> anyhow::Result<Vec<Session>>;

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

    /// Returns the conversation the facilitator record `record` started.
    async fn started_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>>;

    async fn messages(&self, conversation: ConversationId) -> anyhow::Result<Vec<Message>>;

    async fn append(&self, conversation: ConversationId, message: &Message) -> anyhow::Result<()>;

    async fn set_status(
        &self,
        conversation: ConversationId,
        status: ConversationStatus,
    ) -> anyhow::Result<()>;
}

/// Published as agents converse, for live display.
#[derive(Clone, Debug)]
pub enum AgentEvent {
    Message {
        conversation: ConversationId,
        session: Option<SessionId>,
        /// The Root Frame of the call the conversation runs in.
        root: RecordId,
        agent: Arc<str>,
        message: Message,
    },
    Status {
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        agent: Arc<str>,
        status: ConversationStatus,
    },
    /// A conversation started running: what the user says while it runs
    /// goes to `inbox`, which it drains at each turn boundary.
    Inbox {
        conversation: ConversationId,
        session: Option<SessionId>,
        root: RecordId,
        agent: Arc<str>,
        inbox: Arc<crate::inbox::Inbox>,
    },
}

// MARK: Memory

/// A [`ConversationStore`] that keeps everything in memory.
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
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
    async fn create_session(&self, agent: &str, title: &str) -> anyhow::Result<SessionId> {
        let id = SessionId::generate();
        self.lock().sessions.push(Session {
            id,
            agent: agent.to_owned(),
            title: title.to_owned(),
            created_at: Utc::now(),
        });
        Ok(id)
    }

    async fn sessions(&self) -> anyhow::Result<Vec<Session>> {
        Ok(self.lock().sessions.iter().rev().cloned().collect())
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

    async fn started_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>> {
        Ok(self
            .lock()
            .conversations
            .iter()
            .find(|(_, conversation)| conversation.record == record)
            .map(|(id, _)| *id))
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
