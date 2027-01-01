//! Postgres storage for conversations, the Activation Tree, and instances, and
//! SQLite storage for the first two, for a harness that only one frontend uses.

use std::sync::{Arc, OnceLock};

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ivagent::inbox::SaidId;
use ivagent::{ConversationStore, Entry, NewConversation, Session};
use ivcore::{Principal, RecordId, SessionId, SessionKey, TreeChange, TreeStore};
use ivllm::{ConversationId, ConversationStatus, Message};
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, Executor, PgConnection, PgPool};
use tokio::sync::Mutex;
use uuid::Uuid;

use work::{KEPT, end_call};

mod identities;
mod sqlite;
mod work;

pub use identities::{AllowError, Allowed, Removed};
pub use sqlite::SqliteStore;
pub use work::{PgWork, Place};

#[derive(Clone, Debug)]
pub struct PgStore {
    pool: PgPool,
    /// The connection that holds this process as using the database.
    presence: Arc<Mutex<Option<PgConnection>>>,
    /// Which server this process is, if it's one. See [`PgStore::begin`].
    server: Arc<OnceLock<Uuid>>,
}

/// The advisory lock every process using the database shares, and one takes
/// for itself to clean up after those that are gone.
const PRESENCE: i64 = 0x6976_0001;

/// How long a transaction may sit idle. A server that's frozen or cut off in
/// the middle of one holds its row (see [`PgStore::begin`]), which would keep
/// the others from taking over.
const IDLE: &str = "set idle_in_transaction_session_timeout = '10s'";

/// What [`PgStore::settle`], or opening a [`SqliteStore`], cleaned up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub abandoned: u64,
    pub conversations: u64,
}

impl PgStore {
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .after_connect(|connection, _| {
                Box::pin(async move { connection.execute(IDLE).await.map(drop) })
            })
            .connect(url)
            .await?;
        Ok(Self {
            pool,
            presence: Arc::default(),
            server: Arc::default(),
        })
    }

    pub async fn migrate(&self) -> anyhow::Result<()> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    /// Cleans up after processes that ended with calls running, unless another
    /// is using the database: those may be its calls. Returns `None` if so.
    ///
    /// The database holds this process as using it until the process ends.
    pub async fn settle(&self) -> anyhow::Result<Option<Settled>> {
        // Its session holds the lock, so it never returns to the pool.
        let mut presence = self.pool.acquire().await?.detach();
        let alone: bool = sqlx::query_scalar("select pg_try_advisory_lock($1)")
            .bind(PRESENCE)
            .fetch_one(&mut presence)
            .await?;
        let settled = if alone {
            Some(Settled {
                abandoned: self.abandon_stale_records().await?,
                conversations: self.settle_stale_conversations().await?,
            })
        } else {
            None
        };
        // Waits for another process that's cleaning up.
        sqlx::query("select pg_advisory_lock_shared($1)")
            .bind(PRESENCE)
            .execute(&mut presence)
            .await?;
        if alone {
            sqlx::query("select pg_advisory_unlock($1)")
                .bind(PRESENCE)
                .execute(&mut presence)
                .await?;
        }
        self.presence.lock().await.replace(presence);
        Ok(settled)
    }

    /// Removes records left by a previous process, logging each as abandoned,
    /// and returns how many there were. Those of the calls clients made stay,
    /// for a server to go on with, and so do those that servers of earlier
    /// builds left for theirs.
    async fn abandon_stale_records(&self) -> anyhow::Result<u64> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("delete from detached_instances where expires_at <= now()")
            .execute(&mut *tx)
            .await?;
        let removed = sqlx::query(AssertSqlSafe(format!(
            "{KEPT}, earlier as ( \
               select root as id from detached_calls where outcome is null \
               union all \
               select r.id from activation_records r join earlier on r.parent_id = earlier.id \
             ), gone as ( \
               delete from activation_records r \
               where not exists (select from kept where kept.id = r.id) \
                 and not exists (select from earlier where earlier.id = r.id) \
               returning r.id \
             ) \
             insert into activation_events (record_id, kind) select id, 'abandoned' from gone"
        )))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(removed)
    }
}

impl PgStore {
    /// Marks conversations a previous process left in progress as inactive,
    /// so their sessions can resume them, and returns how many there were.
    async fn settle_stale_conversations(&self) -> anyhow::Result<u64> {
        let settled = sqlx::query(
            "update conversations set status = $1, updated_at = now() \
             where status = $2",
        )
        .bind(ConversationStatus::Inactive)
        .bind(ConversationStatus::InProgress)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(settled)
    }
}

// MARK: Conversations

#[derive(sqlx::FromRow)]
struct SessionRow {
    id: Uuid,
    owner: String,
    agent: String,
    title: String,
    created_at: DateTime<Utc>,
}

impl From<SessionRow> for Session {
    fn from(row: SessionRow) -> Self {
        Self {
            id: row.id.into(),
            owner: row.owner.into(),
            agent: row.agent,
            title: row.title,
            created_at: row.created_at,
        }
    }
}

#[async_trait]
impl ConversationStore for PgStore {
    async fn create_session(
        &self,
        owner: &Principal,
        agent: &str,
        title: &str,
    ) -> anyhow::Result<Session> {
        let row: SessionRow = sqlx::query_as(
            "insert into sessions (id, owner, agent, title) values ($1, $2, $3, $4) \
             returning id, owner, agent, title, created_at",
        )
        .bind(SessionId::generate().as_uuid())
        .bind(owner.as_str())
        .bind(agent)
        .bind(title)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.into())
    }

    async fn sessions(&self, owner: &Principal) -> anyhow::Result<Vec<Session>> {
        let rows: Vec<SessionRow> = sqlx::query_as(
            "select id, owner, agent, title, created_at from sessions \
             where owner = $1 order by created_at desc",
        )
        .bind(owner.as_str())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Session::from).collect())
    }

    async fn session(&self, id: SessionId) -> anyhow::Result<Option<Session>> {
        let row: Option<SessionRow> = sqlx::query_as(
            "select id, owner, agent, title, created_at from sessions where id = $1",
        )
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Session::from))
    }

    async fn session_key(&self) -> anyhow::Result<SessionKey> {
        // Kept by whichever process asks first.
        sqlx::query("insert into session_key (key) values ($1) on conflict do nothing")
            .bind(SessionKey::generate().as_bytes().as_slice())
            .execute(&self.pool)
            .await?;
        let key: Vec<u8> = sqlx::query_scalar("select key from session_key")
            .fetch_one(&self.pool)
            .await?;
        let key: [u8; 32] = key
            .try_into()
            .map_err(|_| anyhow::anyhow!("the session key isn't 32 bytes"))?;
        Ok(key.into())
    }

    async fn transcript(&self, session: SessionId) -> anyhow::Result<Vec<Entry>> {
        let rows: Vec<(Uuid, String, sqlx::types::Json<Message>, DateTime<Utc>)> = sqlx::query_as(
            "select c.id, c.agent, m.body, m.created_at \
                 from messages m join conversations c on c.id = m.conversation_id \
                 where c.session_id = $1 \
                 order by c.created_at, m.seq",
        )
        .bind(session.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(conversation, agent, message, at)| Entry {
                conversation: conversation.into(),
                agent,
                message: message.0,
                at,
            })
            .collect())
    }

    async fn create_conversation(
        &self,
        new: NewConversation<'_>,
    ) -> anyhow::Result<ConversationId> {
        let id = ConversationId::generate();
        let mut tx = self.begin().await?;
        sqlx::query(
            "insert into conversations (id, session_id, agent, record_id, provider, model, status) \
             values ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id.as_uuid())
        .bind(new.session.map(|session| session.as_uuid()))
        .bind(new.agent)
        .bind(new.record.as_uuid())
        .bind(new.provider)
        .bind(new.model)
        .bind(ConversationStatus::InProgress)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn resumable(
        &self,
        session: SessionId,
        agent: &str,
    ) -> anyhow::Result<Option<ConversationId>> {
        let row: Option<(Uuid,)> = sqlx::query_as(
            "select id from conversations \
             where session_id = $1 and agent = $2 and status = $3 \
             order by created_at desc limit 1",
        )
        .bind(session.as_uuid())
        .bind(agent)
        .bind(ConversationStatus::Inactive)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id,)| id.into()))
    }

    async fn held_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>> {
        let row: Option<(Uuid,)> =
            sqlx::query_as("select id from conversations where record_id = $1 limit 1")
                .bind(record.as_uuid())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(id,)| id.into()))
    }

    async fn hold(&self, conversation: ConversationId, record: RecordId) -> anyhow::Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("update conversations set record_id = $2 where id = $1")
            .bind(conversation.as_uuid())
            .bind(record.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn messages(&self, conversation: ConversationId) -> anyhow::Result<Vec<Message>> {
        let rows: Vec<(sqlx::types::Json<Message>,)> =
            sqlx::query_as("select body from messages where conversation_id = $1 order by seq")
                .bind(conversation.as_uuid())
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(|(message,)| message.0).collect())
    }

    async fn append(&self, conversation: ConversationId, message: &Message) -> anyhow::Result<()> {
        let mut tx = self.begin().await?;
        append(&mut tx, conversation, message).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn hear(
        &self,
        conversation: ConversationId,
        message: &Message,
        said: SaidId,
    ) -> anyhow::Result<()> {
        let mut tx = self.begin().await?;
        append(&mut tx, conversation, message).await?;
        sqlx::query("delete from instance_messages where id = $1")
            .bind(said)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn set_status(
        &self,
        conversation: ConversationId,
        status: ConversationStatus,
    ) -> anyhow::Result<()> {
        let mut tx = self.begin().await?;
        sqlx::query("update conversations set status = $2, updated_at = now() where id = $1")
            .bind(conversation.as_uuid())
            .bind(status)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Adds a message to the end of a conversation.
async fn append(
    connection: &mut PgConnection,
    conversation: ConversationId,
    message: &Message,
) -> anyhow::Result<()> {
    sqlx::query(
        "insert into messages (conversation_id, seq, role, body) \
         select $1, coalesce(max(seq) + 1, 0), $2, $3 \
         from messages where conversation_id = $1",
    )
    .bind(conversation.as_uuid())
    .bind(message.role())
    .bind(sqlx::types::Json(message))
    .execute(&mut *connection)
    .await
    .with_context(|| format!("appending to conversation `{conversation}`"))?;
    sqlx::query("update conversations set updated_at = now() where id = $1")
        .bind(conversation.as_uuid())
        .execute(connection)
        .await?;
    Ok(())
}

// MARK: Activation Tree

#[async_trait]
impl TreeStore for PgStore {
    async fn apply(&self, changes: &[TreeChange]) -> anyhow::Result<()> {
        let mut tx = self.begin().await?;
        for change in changes {
            let (record, kind, detail) = match change {
                TreeChange::Resume { id } => (*id, "resumed", None),
                TreeChange::Insert(record) => {
                    sqlx::query(
                        "insert into activation_records \
                         (id, parent_id, patch, node, hook, session_id, caller, input, causes, \
                          via, state, image, owner, actor, server) \
                         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
                    )
                    .bind(record.id.as_uuid())
                    .bind(record.parent.map(|parent| parent.as_uuid()))
                    .bind(record.patch.as_str())
                    .bind(record.node.as_ref().map(|node| node.as_str()))
                    .bind(record.hook.as_ref().map(|hook| hook.as_str()))
                    .bind(record.session.map(|session| session.as_uuid()))
                    .bind(record.caller.as_deref())
                    .bind(sqlx::types::Json(&record.input))
                    .bind(
                        record
                            .causes
                            .iter()
                            .map(RecordId::as_uuid)
                            .collect::<Vec<_>>(),
                    )
                    .bind(record.via.as_deref())
                    .bind(record.state)
                    .bind(record.image.map(|image| image.to_string()))
                    .bind(record.owner.as_ref().map(Principal::as_str))
                    .bind(record.actor.as_ref().map(Principal::as_str))
                    .bind(self.server.get())
                    .execute(&mut *tx)
                    .await?;
                    if record.parent.is_none() {
                        // From here on it's gone on with, not started again.
                        sqlx::query("update instance_calls set started = true where root = $1")
                            .bind(record.id.as_uuid())
                            .execute(&mut *tx)
                            .await?;
                    }
                    let detail = json!({
                        "parent": record.parent,
                        "patch": record.patch,
                        "node": record.node,
                        "hook": record.hook,
                        "image": record.image,
                        "causes": record.causes,
                        "via": record.via,
                        "owner": record.owner,
                        "actor": record.actor,
                    });
                    (record.id, "created", Some(detail))
                }
                TreeChange::State { id, state } => {
                    sqlx::query("update activation_records set state = $2 where id = $1")
                        .bind(id.as_uuid())
                        .bind(state)
                        .execute(&mut *tx)
                        .await?;
                    (*id, state.as_str(), None)
                }
                TreeChange::Remove {
                    id,
                    reason,
                    error,
                    outcome,
                } => {
                    if let Some(outcome) = outcome {
                        end_call(&mut tx, id.as_uuid(), outcome).await?;
                    }
                    sqlx::query("delete from activation_records where id = $1")
                        .bind(id.as_uuid())
                        .execute(&mut *tx)
                        .await?;
                    let detail = error.as_ref().map(|error| json!({"error": error}));
                    (*id, reason.as_str(), detail)
                }
            };
            sqlx::query(
                "insert into activation_events (record_id, kind, detail) values ($1, $2, $3)",
            )
            .bind(record.as_uuid())
            .bind(kind)
            .bind(detail.map(sqlx::types::Json))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
