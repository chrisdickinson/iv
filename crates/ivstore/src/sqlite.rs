//! Storage in a SQLite file, for a frontend's own harness. It has nothing to
//! install or run, and no servers to share instances with.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ivagent::{ConversationStore, Entry, NewConversation, Session};
use ivcore::{Principal, RecordId, SessionId, SessionKey, TreeChange, TreeStore};
use ivllm::{ConversationId, ConversationStatus, Message};
use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Settled;

/// Each takes the schema one version further, and `user_version` counts those
/// that ran. Files out there have them, so add to the end.
const MIGRATIONS: &[&str] = &[include_str!("../sqlite/0001_init.sql")];

/// How long to wait for another process that's writing.
const BUSY: Duration = Duration::from_secs(5);

/// Keeps conversations and the Activation Tree in a SQLite file, which several
/// processes on a machine may have open.
#[derive(Clone, Debug)]
pub struct SqliteStore {
    file: Arc<Opened>,
}

#[derive(Debug)]
struct Opened {
    connection: Mutex<Connection>,
    /// Held, shared, for as long as this process uses the file. See
    /// [`SqliteStore::open`].
    _presence: File,
}

impl SqliteStore {
    /// Returns the path in `url`, if it's a `sqlite:` one.
    pub fn path(url: &str) -> Option<&Path> {
        let path = url.strip_prefix("sqlite:")?;
        let path = path.strip_prefix("//").unwrap_or(path);
        (!path.is_empty()).then(|| Path::new(path))
    }

    /// Opens the file at `path`, making it if it isn't there, and bringing its
    /// schema up to date.
    ///
    /// If no other process has it open, this cleans up after those that ended
    /// with calls running. Each holds a shared lock on a file beside it, which
    /// the system releases however the process ends.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Self::opening(path).with_context(|| format!("opening the database `{}`", path.display()))
    }

    fn opening(path: &Path) -> anyhow::Result<Self> {
        let mut lock = OsString::from(path);
        lock.push("-lock");
        let mut options = OpenOptions::new();
        options.write(true);
        // It has what was typed and said. SQLite's other files copy its mode.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let presence = options.clone().create(true).truncate(false).open(lock)?;
        let alone = match presence.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => {
                // Waits for one that's alone to finish what's below.
                presence.lock_shared()?;
                false
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        };
        match options.create_new(true).open(path) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error.into()),
            _ => {}
        }
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(BUSY)?;
        connection.pragma_update(None, "journal_mode", "wal")?;
        connection.pragma_update(None, "synchronous", "normal")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        migrate(&mut connection)?;
        if alone {
            let settled = settle(&mut connection)?;
            tracing::info!(
                path = %path.display(),
                abandoned = settled.abandoned,
                conversations = settled.conversations,
                "cleaned up after previous runs"
            );
            // Another may be alone in between, but this has stored nothing yet.
            presence.unlock()?;
            presence.lock_shared()?;
        }
        Ok(Self {
            file: Arc::new(Opened {
                connection: Mutex::new(connection),
                _presence: presence,
            }),
        })
    }

    /// Runs `work` in a transaction, off the async threads, and commits it if
    /// it succeeds.
    async fn transact<T: Send + 'static>(
        &self,
        behavior: TransactionBehavior,
        work: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let file = self.file.clone();
        let working = tokio::task::spawn_blocking(move || {
            // A panic rolls its transaction back.
            let connection = file.connection.lock();
            let mut connection = connection.unwrap_or_else(PoisonError::into_inner);
            let tx = connection.transaction_with_behavior(behavior)?;
            let done = work(&tx)?;
            tx.commit()?;
            Ok(done)
        });
        working.await?
    }

    async fn read<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.transact(TransactionBehavior::Deferred, work).await
    }

    /// Takes the write lock at the start: a transaction that only takes it
    /// once it's read can't wait for another process's.
    async fn write<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.transact(TransactionBehavior::Immediate, work).await
    }
}

fn migrate(connection: &mut Connection) -> anyhow::Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let missing = MIGRATIONS
        .get(version as usize..)
        .context("a newer build of iv made it")?;
    for migration in missing {
        tx.execute_batch(migration)?;
    }
    tx.pragma_update(None, "user_version", MIGRATIONS.len() as u32)?;
    tx.commit()?;
    Ok(())
}

/// Removes the records of processes that are gone, logging each as abandoned,
/// and lets the conversations they left in progress be resumed.
fn settle(connection: &mut Connection) -> anyhow::Result<Settled> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = Utc::now();
    tx.execute(
        "insert into activation_events (record_id, kind, at) \
         select id, 'abandoned', ?1 from activation_records order by id",
        [now],
    )?;
    let abandoned = tx.execute("delete from activation_records", [])?;
    let conversations = tx.execute(
        "update conversations set status = ?1, updated_at = ?2 where status = ?3",
        params![
            ConversationStatus::Inactive.as_str(),
            now,
            ConversationStatus::InProgress.as_str()
        ],
    )?;
    tx.commit()?;
    Ok(Settled {
        abandoned: abandoned as u64,
        conversations: conversations as u64,
    })
}

// MARK: Conversations

/// Reads an id from a column of text.
fn id<T: From<Uuid>>(row: &Row<'_>, column: usize) -> anyhow::Result<T> {
    let text: String = row.get(column)?;
    Ok(text.parse::<Uuid>()?.into())
}

fn session(row: &Row<'_>) -> anyhow::Result<Session> {
    Ok(Session {
        id: id(row, 0)?,
        owner: row.get::<_, String>(1)?.into(),
        agent: row.get(2)?,
        title: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn message(row: &Row<'_>, column: usize) -> anyhow::Result<Message> {
    let body: String = row.get(column)?;
    Ok(serde_json::from_str(&body)?)
}

#[async_trait]
impl ConversationStore for SqliteStore {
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
        self.write(move |tx| {
            tx.execute(
                "insert into sessions (id, owner, agent, title, created_at) \
                 values (?1, ?2, ?3, ?4, ?5)",
                params![
                    session.id.to_string(),
                    session.owner.as_str(),
                    session.agent,
                    session.title,
                    session.created_at
                ],
            )?;
            Ok(session)
        })
        .await
    }

    async fn sessions(&self, owner: &Principal) -> anyhow::Result<Vec<Session>> {
        let owner = owner.clone();
        self.read(move |tx| {
            // Ids are ordered by time.
            tx.prepare(
                "select id, owner, agent, title, created_at from sessions \
                 where owner = ?1 order by created_at desc, id desc",
            )?
            .query_and_then([owner.as_str()], session)?
            .collect()
        })
        .await
    }

    async fn session(&self, id: SessionId) -> anyhow::Result<Option<Session>> {
        self.read(move |tx| {
            tx.prepare("select id, owner, agent, title, created_at from sessions where id = ?1")?
                .query_and_then([id.to_string()], session)?
                .next()
                .transpose()
        })
        .await
    }

    async fn session_key(&self) -> anyhow::Result<SessionKey> {
        self.write(|tx| {
            // Kept by whichever process asks first.
            tx.execute(
                "insert into session_key (singleton, key) values (1, ?1) on conflict do nothing",
                [SessionKey::generate().as_bytes()],
            )?;
            let key: [u8; 32] =
                tx.query_row("select key from session_key", [], |row| row.get(0))?;
            Ok(key.into())
        })
        .await
    }

    async fn transcript(&self, session: SessionId) -> anyhow::Result<Vec<Entry>> {
        self.read(move |tx| {
            tx.prepare(
                "select c.id, c.agent, m.body, m.created_at \
                 from messages m join conversations c on c.id = m.conversation_id \
                 where c.session_id = ?1 \
                 order by c.created_at, c.id, m.seq",
            )?
            .query_and_then([session.to_string()], |row| {
                Ok(Entry {
                    conversation: id(row, 0)?,
                    agent: row.get(1)?,
                    message: message(row, 2)?,
                    at: row.get(3)?,
                })
            })?
            .collect()
        })
        .await
    }

    async fn create_conversation(
        &self,
        new: NewConversation<'_>,
    ) -> anyhow::Result<ConversationId> {
        let id = ConversationId::generate();
        let session = new.session.map(|session| session.to_string());
        let record = new.record.to_string();
        let [agent, provider, model] = [new.agent, new.provider, new.model].map(str::to_owned);
        self.write(move |tx| {
            tx.execute(
                "insert into conversations \
                 (id, session_id, agent, record_id, provider, model, status, \
                  created_at, updated_at) \
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    id.to_string(),
                    session,
                    agent,
                    record,
                    provider,
                    model,
                    ConversationStatus::InProgress.as_str(),
                    Utc::now()
                ],
            )?;
            Ok(id)
        })
        .await
    }

    async fn resumable(
        &self,
        session: SessionId,
        agent: &str,
    ) -> anyhow::Result<Option<ConversationId>> {
        let agent = agent.to_owned();
        self.read(move |tx| {
            tx.prepare(
                "select id from conversations \
                 where session_id = ?1 and agent = ?2 and status = ?3 \
                 order by created_at desc, id desc limit 1",
            )?
            .query_and_then(
                params![
                    session.to_string(),
                    agent,
                    ConversationStatus::Inactive.as_str()
                ],
                |row| id(row, 0),
            )?
            .next()
            .transpose()
        })
        .await
    }

    async fn held_by(&self, record: RecordId) -> anyhow::Result<Option<ConversationId>> {
        self.read(move |tx| {
            tx.prepare("select id from conversations where record_id = ?1 limit 1")?
                .query_and_then([record.to_string()], |row| id(row, 0))?
                .next()
                .transpose()
        })
        .await
    }

    async fn hold(&self, conversation: ConversationId, record: RecordId) -> anyhow::Result<()> {
        self.write(move |tx| {
            let held = tx.execute(
                "update conversations set record_id = ?2 where id = ?1",
                [conversation.to_string(), record.to_string()],
            )?;
            anyhow::ensure!(held == 1, "no conversation `{conversation}`");
            Ok(())
        })
        .await
    }

    async fn messages(&self, conversation: ConversationId) -> anyhow::Result<Vec<Message>> {
        self.read(move |tx| {
            tx.prepare("select body from messages where conversation_id = ?1 order by seq")?
                .query_and_then([conversation.to_string()], |row| message(row, 0))?
                .collect()
        })
        .await
    }

    async fn append(&self, conversation: ConversationId, message: &Message) -> anyhow::Result<()> {
        let role = message.role();
        let body = serde_json::to_string(message)?;
        self.write(move |tx| {
            let now: DateTime<Utc> = Utc::now();
            tx.execute(
                "insert into messages (conversation_id, seq, role, body, created_at) \
                 select ?1, coalesce(max(seq) + 1, 0), ?2, ?3, ?4 \
                 from messages where conversation_id = ?1",
                params![conversation.to_string(), role, body, now],
            )
            .with_context(|| format!("appending to conversation `{conversation}`"))?;
            tx.execute(
                "update conversations set updated_at = ?2 where id = ?1",
                params![conversation.to_string(), now],
            )?;
            Ok(())
        })
        .await
    }

    async fn set_status(
        &self,
        conversation: ConversationId,
        status: ConversationStatus,
    ) -> anyhow::Result<()> {
        self.write(move |tx| {
            let set = tx.execute(
                "update conversations set status = ?2, updated_at = ?3 where id = ?1",
                params![conversation.to_string(), status.as_str(), Utc::now()],
            )?;
            anyhow::ensure!(set == 1, "no conversation `{conversation}`");
            Ok(())
        })
        .await
    }
}

// MARK: Activation Tree

#[async_trait]
impl TreeStore for SqliteStore {
    async fn apply(&self, changes: &[TreeChange]) -> anyhow::Result<()> {
        let changes = changes.to_vec();
        self.write(move |tx| {
            let now = Utc::now();
            for change in &changes {
                let (record, kind, detail) = store(tx, change, now)?;
                tx.execute(
                    "insert into activation_events (record_id, kind, detail, at) \
                     values (?1, ?2, ?3, ?4)",
                    params![
                        record.to_string(),
                        kind,
                        detail.map(|detail| detail.to_string()),
                        now
                    ],
                )?;
            }
            Ok(())
        })
        .await
    }
}

/// Makes `change` to the live records, returning the event to log: whose it is,
/// its kind, and its detail.
fn store(
    tx: &Transaction<'_>,
    change: &TreeChange,
    now: DateTime<Utc>,
) -> anyhow::Result<(RecordId, &'static str, Option<Value>)> {
    Ok(match change {
        TreeChange::Resume { id } => (*id, "resumed", None),
        TreeChange::Insert(record) => {
            tx.execute(
                "insert into activation_records \
                 (id, parent_id, patch, node, hook, image, session_id, caller, owner, actor, \
                  input, causes, via, state, created_at) \
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    record.id.to_string(),
                    record.parent.map(|parent| parent.to_string()),
                    record.patch.as_str(),
                    record.node.as_ref().map(|node| node.as_str()),
                    record.hook.as_ref().map(|hook| hook.as_str()),
                    record.image.map(|image| image.to_string()),
                    record.session.map(|session| session.to_string()),
                    record.caller,
                    record.owner.as_ref().map(Principal::as_str),
                    record.actor.as_ref().map(Principal::as_str),
                    record.input.to_string(),
                    serde_json::to_string(&record.causes)?,
                    record.via,
                    record.state.as_str(),
                    now
                ],
            )?;
            let mut detail = json!({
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
            // Postgres has a call's input and outcome with its instance.
            if record.parent.is_none() {
                detail["input"] = record.input.clone();
            }
            (record.id, "created", Some(detail))
        }
        TreeChange::State { id, state } => {
            tx.execute(
                "update activation_records set state = ?2 where id = ?1",
                [id.to_string().as_str(), state.as_str()],
            )?;
            (*id, state.as_str(), None)
        }
        TreeChange::Remove {
            id,
            reason,
            error,
            outcome,
        } => {
            tx.execute(
                "delete from activation_records where id = ?1",
                [id.to_string()],
            )?;
            let mut detail = serde_json::Map::new();
            if let Some(error) = error {
                detail.insert("error".to_owned(), json!(error));
            }
            if let Some(outcome) = outcome {
                detail.insert("outcome".to_owned(), json!(outcome));
            }
            let detail = (!detail.is_empty()).then_some(Value::Object(detail));
            (*id, reason.as_str(), detail)
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ivcore::{CallOutcome, RecordState, StoredRecord, tree::Removal};

    use super::*;

    /// Returns a path for a database in an empty directory named for `name`.
    #[track_caller]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("iv-sqlite-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        dir.join("tui.db")
    }

    fn root() -> StoredRecord {
        StoredRecord {
            id: RecordId::generate(),
            parent: None,
            patch: "tidy".into(),
            node: None,
            hook: Some("start".into()),
            image: None,
            session: None,
            caller: None,
            owner: Some(Principal::local()),
            actor: Some(Principal::local()),
            input: json!({"text": "um, hello"}),
            causes: Vec::new(),
            via: None,
            state: RecordState::Running,
        }
    }

    impl SqliteStore {
        fn events(&self) -> Vec<(String, Option<Value>)> {
            let connection = self.file.connection.lock().unwrap();
            let mut events = connection
                .prepare("select kind, detail from activation_events order by seq")
                .unwrap();
            let events = events.query_map([], |row| {
                let detail: Option<String> = row.get(1)?;
                let detail = detail.map(|detail| serde_json::from_str(&detail).unwrap());
                Ok((row.get(0)?, detail))
            });
            events.unwrap().map(Result::unwrap).collect()
        }

        fn kinds(&self) -> Vec<String> {
            self.events().into_iter().map(|(kind, _)| kind).collect()
        }
    }

    #[test]
    fn test_path_takes_only_sqlite_urls() {
        let path = |url| SqliteStore::path(url).map(|path| path.to_str().unwrap());
        assert_eq!(path("sqlite:tui.db"), Some("tui.db"));
        assert_eq!(path("sqlite://tui.db"), Some("tui.db"));
        assert_eq!(path("sqlite:///var/tui.db"), Some("/var/tui.db"));
        assert_eq!(path("sqlite:/var/tui.db"), Some("/var/tui.db"));
        assert_eq!(path("sqlite:"), None);
        assert_eq!(path("postgres://localhost/iv"), None);
    }

    #[tokio::test]
    async fn test_conversations_outlast_the_store() {
        let path = scratch("outlast");
        let store = SqliteStore::open(&path).unwrap();
        let owner = Principal::local();
        let first = store.create_session(&owner, "chat", "one").await.unwrap();
        let second = store.create_session(&owner, "chat", "two").await.unwrap();
        let other = Principal::from("other");
        let others = store.create_session(&other, "chat", "three").await.unwrap();
        let key = store.session_key().await.unwrap();
        let record = RecordId::generate();
        let new = NewConversation {
            agent: "chat",
            session: Some(first.id),
            record,
            provider: "main",
            model: "small",
        };
        let conversation = store.create_conversation(new).await.unwrap();
        let said = [Message::user("hi"), Message::assistant("hello")];
        for message in &said {
            store.append(conversation, message).await.unwrap();
        }
        assert_eq!(store.resumable(first.id, "chat").await.unwrap(), None);
        store
            .set_status(conversation, ConversationStatus::Inactive)
            .await
            .unwrap();
        drop(store);

        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(
            store.sessions(&owner).await.unwrap(),
            [second, first.clone()]
        );
        assert_eq!(store.session(others.id).await.unwrap(), Some(others));
        assert_eq!(store.session(SessionId::generate()).await.unwrap(), None);
        assert_eq!(
            store.session_key().await.unwrap().as_bytes(),
            key.as_bytes()
        );
        assert_eq!(store.messages(conversation).await.unwrap(), said);
        let transcript = store.transcript(first.id).await.unwrap();
        let transcript: Vec<_> = transcript.into_iter().map(|entry| entry.message).collect();
        assert_eq!(transcript, said);
        assert_eq!(
            store.resumable(first.id, "chat").await.unwrap(),
            Some(conversation)
        );
        assert_eq!(store.resumable(first.id, "other").await.unwrap(), None);

        assert_eq!(store.held_by(record).await.unwrap(), Some(conversation));
        let next = RecordId::generate();
        store.hold(conversation, next).await.unwrap();
        assert_eq!(store.held_by(record).await.unwrap(), None);
        assert_eq!(store.held_by(next).await.unwrap(), Some(conversation));
    }

    #[tokio::test]
    async fn test_the_log_has_a_calls_input_and_outcome() {
        let store = SqliteStore::open(&scratch("log")).unwrap();
        let root = root();
        let outcome = CallOutcome::Returned {
            terminal: "reply".into(),
            data: json!({"text": "Hello."}),
        };
        let changes = [
            TreeChange::Insert(root.clone()),
            TreeChange::State {
                id: root.id,
                state: RecordState::Suspended,
            },
            TreeChange::Remove {
                id: root.id,
                reason: Removal::Returned,
                error: None,
                outcome: Some(outcome.clone()),
            },
        ];
        store.apply(&changes).await.unwrap();

        let events = store.events();
        assert_eq!(store.kinds(), ["created", "suspended", "returned"]);
        assert_eq!(events[0].1.as_ref().unwrap()["input"], root.input);
        assert_eq!(events[2].1, Some(json!({"outcome": outcome})));
    }

    #[tokio::test]
    async fn test_changes_are_stored_all_or_none() {
        let store = SqliteStore::open(&scratch("atomic")).unwrap();
        let root = root();
        let twice = [
            TreeChange::Insert(root.clone()),
            TreeChange::Insert(root.clone()),
        ];
        store.apply(&twice).await.unwrap_err();
        assert!(store.events().is_empty());
        store.apply(&twice[..1]).await.unwrap();
        assert_eq!(store.kinds(), ["created"]);
    }

    #[tokio::test]
    async fn test_only_the_first_to_open_it_cleans_up() {
        let path = scratch("settle");
        let store = SqliteStore::open(&path).unwrap();
        let owner = Principal::local();
        let session = store.create_session(&owner, "chat", "one").await;
        let session = session.unwrap().id;
        let new = NewConversation {
            agent: "chat",
            session: Some(session),
            record: RecordId::generate(),
            provider: "main",
            model: "small",
        };
        let conversation = store.create_conversation(new).await.unwrap();
        store.apply(&[TreeChange::Insert(root())]).await.unwrap();

        // Its call may still be running.
        let beside = SqliteStore::open(&path).unwrap();
        assert_eq!(beside.kinds(), ["created"]);
        assert_eq!(beside.resumable(session, "chat").await.unwrap(), None);
        drop(store);
        let third = SqliteStore::open(&path).unwrap();
        assert_eq!(third.kinds(), ["created"]);
        drop((beside, third));

        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.kinds(), ["created", "abandoned"]);
        assert_eq!(
            store.resumable(session, "chat").await.unwrap(),
            Some(conversation)
        );
        drop(store);
        // Once.
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.kinds(), ["created", "abandoned"]);
    }

    #[test]
    fn test_several_can_open_and_write_it_at_once() {
        let path = scratch("several");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread().build();
                    runtime.unwrap().block_on(async {
                        let store = SqliteStore::open(&path).unwrap();
                        for _ in 0..20 {
                            store.apply(&[TreeChange::Insert(root())]).await.unwrap();
                        }
                    });
                });
            }
        });
        let store = SqliteStore::open(&path).unwrap();
        let created = store.kinds().into_iter().filter(|kind| kind == "created");
        assert_eq!(created.count(), 160);
    }

    #[test]
    fn test_refuses_a_newer_schema() {
        let path = scratch("newer");
        let store = SqliteStore::open(&path).unwrap();
        let connection = store.file.connection.lock().unwrap();
        connection
            .pragma_update(None, "user_version", MIGRATIONS.len() as u32 + 1)
            .unwrap();
        drop(connection);
        drop(store);
        let error = SqliteStore::open(&path).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "opening the database `{}`: a newer build of iv made it",
                path.display()
            )
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_only_its_user_can_read_it() {
        use std::os::unix::fs::PermissionsExt;

        let path = scratch("mode");
        let store = SqliteStore::open(&path).unwrap();
        store.apply(&[TreeChange::Insert(root())]).await.unwrap();
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap();
        let files: Vec<_> = files.map(Result::unwrap).collect();
        // The database, its lock, and SQLite's `-wal` and `-shm`.
        assert_eq!(files.len(), 4);
        for file in files {
            let mode = file.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{:?}", file.file_name());
        }
    }
}
