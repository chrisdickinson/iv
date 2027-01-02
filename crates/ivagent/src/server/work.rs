//! Where a harness's servers keep the instances they serve: what they are,
//! what clients asked of them, and which server runs each.
//!
//! The store is the record of an instance, and a server only runs it. So a
//! client can ask any server about any instance, and once a server is gone,
//! another goes on with what it was running: the Activation Tree and the
//! conversations are stored as calls run, and this has the rest.
//!
//! Each instance is claimed by one server at a time, and stays with it for as
//! long as that server lasts. Which server claims one that has none is up to
//! [`place`], so that servers agree on it without asking each other. A server
//! that others gave up on can store nothing more, and is told so by [`Lost`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use indexmap::{IndexMap, IndexSet};
use ivcore::{
    CallOutcome, InstanceId, NodeId, Principal, RecordId, SessionId, StoredRecord, TreeChange,
    TreeStore,
};
use ivllm::ConversationId;
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::inbox::SaidId;
use crate::lend::{Lent, LentCall};

use super::protocol::{CallInfo, Closed, InstanceRef, LoanAnswer, LoanCallId, Notice};

/// How long after a server last asked to follow an instance it's published for
/// it.
pub const FOLLOWING: Duration = Duration::from_secs(15);

/// How long what's published is there to be read.
pub const PUBLISHED: Duration = Duration::from_secs(60);

/// How many calls that ended an instance remembers, for clients that attach
/// later.
pub const ENDED: usize = 32;

/// How long an instance made for a [`KeptInstance::single`] call is there once
/// that's over, for its client to ask how it went.
pub const ANSWERED: Duration = Duration::from_secs(5 * 60);

/// Another server took this one's place: it was silent for so long that it
/// seemed to be gone. It can store nothing more, and has to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("this server was silent for too long, and others have taken over its instances")]
pub struct Lost;

/// A server's place among those that share a store.
#[async_trait]
pub trait WorkStore: Send + Sync {
    /// Whether what's stored is there for another server once this one stops.
    fn outlasts(&self) -> bool;

    // MARK: Servers

    /// Says this server is still running. Fails with [`Lost`] if the others
    /// have given up on it.
    async fn beat(&self) -> anyhow::Result<()>;

    /// Leaves everything this server claims to the others, and to the next one.
    async fn leave(&self) -> anyhow::Result<()>;

    // MARK: Instances

    /// Stores a new instance, claimed by this server. If it has no time limit,
    /// it lasts as long as the connection `holder`. Its client lends it `loans`.
    async fn keep(
        &self,
        instance: &KeptInstance,
        holder: Uuid,
        loans: &[KeptLoan],
    ) -> anyhow::Result<()>;

    /// Returns an instance, whichever server runs it, unless it's closing.
    async fn instance(&self, instance: &InstanceRef) -> anyhow::Result<Option<KeptInstance>>;

    /// Returns `owner`'s instances that aren't closing, oldest first.
    async fn instances(&self, owner: &Principal) -> anyhow::Result<Vec<KeptInstance>>;

    /// Makes an instance that lasts as long as a connection last as long as
    /// `holder`, one of this server's, from now on. Returns whether there's
    /// still such an instance.
    async fn hold(&self, instance: &InstanceRef, holder: Uuid) -> anyhow::Result<bool>;

    /// Closes what lasts as long as `holder`, whose client hung up. If its
    /// connection `dropped` instead, that waits a while, for the client to come
    /// back to any server.
    async fn release(&self, holder: Uuid, dropped: bool) -> anyhow::Result<()>;

    /// Asks the server running an instance to close it. One that no server is
    /// running is gone at once.
    async fn close(&self, instance: &InstanceRef, reason: Closed) -> anyhow::Result<()>;

    /// Removes an instance, with its calls and what's left of them.
    async fn forget(&self, instance: &InstanceRef) -> anyhow::Result<()>;

    /// Claims the instances that fall to this server, and returns all it has
    /// claimed, oldest first.
    async fn claim(&self) -> anyhow::Result<Vec<KeptInstance>>;

    /// Closes the instances that the last server here left, returning how many
    /// there were.
    async fn discard(&self) -> anyhow::Result<usize>;

    // MARK: Calls

    /// Asks for a call into an instance, which the server running that will
    /// make. Returns whether there's still such an instance.
    async fn ask(&self, instance: &InstanceRef, call: &AskedCall) -> anyhow::Result<bool>;

    /// Returns an instance's calls, oldest first: those that haven't ended, and
    /// the last [`ENDED`] that have.
    async fn calls(&self, instance: &InstanceRef) -> anyhow::Result<Vec<CallInfo>>;

    /// Returns what a server needs to make a call, or to go on with it.
    async fn call(&self, root: RecordId) -> anyhow::Result<Option<LeftCall>>;

    /// Records how the call `root` ended.
    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()>;

    /// Records how the call `root` ended, and removes the records it left: no
    /// server is running them.
    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()>;

    /// Asks for a call to be cancelled. Returns whether the instance has it.
    async fn cancel(&self, instance: &InstanceRef, root: RecordId) -> anyhow::Result<bool>;

    /// Keeps what a client said to a call until the call's agent has heard it.
    /// Returns whether the call is still running.
    async fn say(&self, instance: &InstanceRef, root: RecordId, text: &str)
    -> anyhow::Result<bool>;

    /// Whether a call in `session` hasn't ended yet.
    async fn answering(&self, session: SessionId) -> anyhow::Result<bool>;

    /// Returns what there is to do for the instances this server claims.
    async fn due(&self) -> anyhow::Result<Due>;

    // MARK: Loans

    /// Returns what an instance was lent.
    async fn loans(&self, instance: &InstanceRef) -> anyhow::Result<Vec<KeptLoan>>;

    /// Makes `lender` the one that lends an instance its `input`. What another
    /// had taken fails with `why`. Returns whether there's still such a loan.
    async fn lend(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        why: &str,
    ) -> anyhow::Result<bool>;

    /// Returns the unanswered calls to an instance's `input`, oldest first, if
    /// it's still `lender` that lends that.
    async fn lent(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
    ) -> anyhow::Result<Option<Vec<LoanCall>>>;

    /// Gives `lender` those of `calls` that nobody has, and says it still has
    /// its own, returning both.
    async fn take(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        calls: &[LoanCallId],
    ) -> anyhow::Result<Vec<LoanCallId>>;

    /// Answers a call that `lender` has, returning whether it still did.
    async fn answer(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        call: LoanCallId,
        answer: &LoanAnswer,
    ) -> anyhow::Result<bool>;

    /// Asks whoever lent an instance its `input` to make a call. Returns whether
    /// there's still such a loan.
    async fn ask_lender(
        &self,
        instance: &InstanceRef,
        input: &str,
        call: &LoanCall,
    ) -> anyhow::Result<bool>;

    /// Returns how far a call to something lent got, unless it was withdrawn.
    async fn loan_call(&self, call: LoanCallId) -> anyhow::Result<Option<LoanState>>;

    /// Removes a call to something lent, or only if nobody has it. Returns
    /// whether it did.
    async fn withdraw(&self, call: LoanCallId, waiting: bool) -> anyhow::Result<bool>;

    /// Removes every call to what an instance was lent: those a server that's
    /// gone was waiting for.
    async fn withdraw_all(&self, instance: &InstanceRef) -> anyhow::Result<()>;

    // MARK: What calls make

    /// Records that `made`, an instance named `name`, was made for a call into
    /// `instance`, and would be lost with this server.
    async fn keep_made(
        &self,
        instance: &InstanceRef,
        made: InstanceId,
        name: &str,
    ) -> anyhow::Result<()>;

    /// Records that `made` is disposed.
    async fn forget_made(&self, made: InstanceId) -> anyhow::Result<()>;

    /// Returns the names of what was made for calls into `instance`.
    async fn made(&self, instance: &InstanceRef) -> anyhow::Result<Vec<String>>;

    /// Forgets everything made for calls into `instance`.
    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()>;

    /// Records that a conversation ran in an instance.
    async fn keep_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<()>;

    async fn has_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<bool>;

    // MARK: Following

    /// Asks the server running an instance to publish what happens in it, for
    /// the next [`FOLLOWING`]: from the start, with what's running in it, if
    /// this is for a `new` client. Returns where what's published from now on
    /// starts.
    async fn follow(&self, instance: &InstanceRef, new: bool) -> anyhow::Result<i64>;

    /// Publishes notices of an instance this server runs.
    async fn publish(&self, instance: &InstanceRef, notices: Vec<Value>) -> anyhow::Result<()>;

    /// Returns what was published after `after`.
    async fn published(&self, instance: &InstanceRef, after: i64) -> anyhow::Result<Published>;
}

/// An instance, as it's stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptInstance {
    pub instance: InstanceRef,
    pub owner: Principal,
    pub created_at: DateTime<Utc>,
    /// Its time limit, unless it lasts as long as a connection.
    pub expires_at: Option<DateTime<Utc>>,
    /// Whether it was made for one call. Its time limit is then no later than
    /// [`ANSWERED`] after that ends.
    pub single: bool,
    /// How many of its calls haven't ended.
    pub running: usize,
    /// Why it's closing, if it is.
    pub closing: Option<Closed>,
}

/// What a client lent an instance, as it's stored.
#[derive(Clone, Debug, PartialEq)]
pub struct KeptLoan {
    pub input: String,
    pub lent: Lent,
    /// The hash of its [`LoanSecret`](super::protocol::LoanSecret).
    pub secret: String,
}

/// A call to something lent.
#[derive(Clone, Debug, PartialEq)]
pub struct LoanCall {
    pub id: LoanCallId,
    pub call: LentCall,
}

/// How far a call to something lent got.
#[derive(Clone, Debug, PartialEq)]
pub enum LoanState {
    /// Nobody has it yet.
    Waiting,
    /// A lender has it, and last said so then.
    Taken(DateTime<Utc>),
    Answered(LoanAnswer),
}

/// A call a client asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct AskedCall {
    pub info: CallInfo,
    pub hook: NodeId,
    pub input: Value,
    pub caller: Option<String>,
    pub actor: Principal,
}

/// A call no server is running yet, or none is any longer.
#[derive(Clone, Debug, PartialEq)]
pub struct LeftCall {
    pub asked: AskedCall,
    pub cancelled: bool,
    /// What the tree held of it, if it was started.
    pub records: Option<Vec<StoredRecord>>,
}

/// What there is to do for the instances a server claims. It says so again
/// until it's done.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Due {
    /// The instances to close, and why.
    pub closing: Vec<(InstanceRef, Closed)>,
    /// The calls that haven't ended, and whether they're to be cancelled.
    pub calls: Vec<(InstanceRef, RecordId, bool)>,
    /// What was said to them that their agents haven't heard.
    pub said: Vec<Said>,
    /// The instances to publish, with when a client last started to follow
    /// each.
    pub followed: Vec<(InstanceRef, DateTime<Utc>)>,
}

/// Something said to a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    pub id: SaidId,
    pub instance: InstanceRef,
    pub root: RecordId,
    pub text: String,
}

/// What a server published of an instance.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Published {
    /// Each notice, with where the ones after it start.
    pub notices: Vec<(i64, Value)>,
    /// Whether the instance is closed.
    pub gone: bool,
}

/// Returns which of `servers` claims an instance that has none, by rendezvous
/// hashing: the one that scores highest with it. When a server goes, only its
/// own instances move, and they spread over the rest.
pub fn place(instance: &InstanceRef, servers: impl IntoIterator<Item = Uuid>) -> Option<Uuid> {
    servers.into_iter().max_by_key(|server| {
        let mut hash = Sha256::new();
        hash.update(server.as_bytes());
        hash.update(instance.as_str());
        <[u8; 32]>::from(hash.finalize())
    })
}

// MARK: Memory

/// A [`WorkStore`] in memory, for a harness that keeps nothing. It keeps the
/// Activation Tree too, so servers in one process can take over from each
/// other.
#[derive(Clone)]
pub struct MemoryWork {
    tables: Arc<Mutex<Tables>>,
    server: Uuid,
    /// How long an instance whose connection dropped is kept.
    grace: Duration,
    shared: bool,
}

#[derive(Default)]
struct Tables {
    servers: IndexSet<Uuid>,
    instances: IndexMap<InstanceRef, Row>,
    records: IndexMap<RecordId, StoredRecord>,
    said: Vec<Said>,
    published: Vec<(i64, InstanceRef, DateTime<Utc>, Value)>,
    /// The last id given to something said or published.
    last: i64,
}

struct Row {
    kept: KeptInstance,
    server: Option<Uuid>,
    /// The connection it lasts as long as, and whose that is.
    holder: Option<(Uuid, Uuid)>,
    /// When to close it if nobody comes back.
    close_at: Option<DateTime<Utc>>,
    calls: IndexMap<RecordId, CallRow>,
    made: IndexMap<InstanceId, String>,
    conversations: HashSet<ConversationId>,
    loans: IndexMap<String, LoanRow>,
    loan_calls: IndexMap<LoanCallId, LoanCallRow>,
    /// When each server last followed it for a new client, and last asked to.
    followers: HashMap<Uuid, (DateTime<Utc>, DateTime<Utc>)>,
}

struct LoanRow {
    kept: KeptLoan,
    lender: Option<Uuid>,
}

struct LoanCallRow {
    input: String,
    call: LentCall,
    taken_by: Option<Uuid>,
    state: LoanState,
}

struct CallRow {
    asked: AskedCall,
    started: bool,
    cancelled: bool,
}

impl MemoryWork {
    /// Returns a store for one server, whose instances last no longer than it.
    pub fn new(grace: Duration) -> Self {
        let server = Uuid::now_v7();
        let mut tables = Tables::default();
        tables.servers.insert(server);
        Self {
            tables: Arc::new(Mutex::new(tables)),
            server,
            grace,
            shared: false,
        }
    }

    /// Returns a store for the servers that [`MemoryWork::join`] adds.
    pub fn shared(grace: Duration) -> Self {
        Self {
            tables: Arc::default(),
            shared: true,
            ..Self::new(grace)
        }
    }

    /// Returns another server's place in the store.
    pub fn join(&self) -> Self {
        let server = Uuid::now_v7();
        self.lock().servers.insert(server);
        Self {
            server,
            ..self.clone()
        }
    }

    /// Gives up on the server, as others do once it has been silent for long.
    pub fn expire(&self) {
        let close_at = self.after(self.grace);
        self.lock().remove(self.server, close_at);
    }

    /// Returns the records of the call `root`.
    pub fn tree(&self, root: RecordId) -> Vec<StoredRecord> {
        self.lock().tree(root)
    }

    fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Locks the store to write to it, unless others gave up on this server.
    fn write(&self) -> Result<MutexGuard<'_, Tables>, Lost> {
        let tables = self.lock();
        match tables.servers.contains(&self.server) {
            true => Ok(tables),
            false => Err(Lost),
        }
    }

    fn after(&self, wait: Duration) -> DateTime<Utc> {
        Utc::now() + TimeDelta::from_std(wait).unwrap_or(TimeDelta::MAX)
    }
}

impl Tables {
    fn tree(&self, root: RecordId) -> Vec<StoredRecord> {
        let within = |record: &&StoredRecord| {
            let mut top = *record;
            while let Some(parent) = top.parent.and_then(|parent| self.records.get(&parent)) {
                top = parent;
            }
            top.id == root
        };
        self.records.values().filter(within).cloned().collect()
    }

    fn call(&mut self, root: RecordId) -> Option<&mut CallRow> {
        let mut rows = self.instances.values_mut();
        rows.find_map(|row| row.calls.get_mut(&root))
    }

    fn end(&mut self, root: RecordId, outcome: &CallOutcome) {
        let mut rows = self.instances.values_mut();
        if let Some(row) = rows.find(|row| row.calls.contains_key(&root)) {
            let ended = &mut row.calls[&root].asked.info.outcome;
            if ended.is_none() && row.kept.single {
                let until = Utc::now() + ANSWERED;
                let until = row.kept.expires_at.map_or(until, |limit| limit.min(until));
                row.kept.expires_at = Some(until);
                row.close_at = Some(until);
            }
            ended.get_or_insert_with(|| outcome.clone());
        }
        self.said.retain(|said| said.root != root);
    }

    fn abandon(&mut self, root: RecordId, outcome: &CallOutcome) {
        for record in self.tree(root) {
            self.records.shift_remove(&record.id);
        }
        self.end(root, outcome);
    }

    /// Removes an instance no server runs.
    fn forget(&mut self, instance: &InstanceRef) {
        let Some(row) = self.instances.get(instance) else {
            return;
        };
        let roots: Vec<RecordId> = row.calls.keys().copied().collect();
        for root in roots {
            self.abandon(root, &CallOutcome::Cancelled);
        }
        self.instances.shift_remove(instance);
    }

    fn close(&mut self, instance: &InstanceRef, reason: Closed) {
        let Some(row) = self.instances.get_mut(instance) else {
            return;
        };
        if row.server.is_some() {
            row.kept.closing.get_or_insert(reason);
            return;
        }
        self.forget(instance);
        self.publish(instance, [closed(instance, reason)]);
    }

    /// Closes what's past its time.
    fn close_late(&mut self) {
        let now = Utc::now();
        let late: Vec<_> = self
            .instances
            .iter()
            .filter(|(_, row)| row.close_at.is_some_and(|at| at <= now))
            .map(|(name, row)| {
                let reason = match row.kept.expires_at {
                    Some(_) => Closed::Expired,
                    None => Closed::Disconnected,
                };
                (name.clone(), reason)
            })
            .collect();
        for (name, reason) in late {
            self.close(&name, reason);
        }
    }

    fn publish(&mut self, instance: &InstanceRef, notices: impl IntoIterator<Item = Value>) {
        let now = Utc::now();
        self.published
            .retain(|(_, _, at, _)| (now - *at).to_std().is_ok_and(|age| age < PUBLISHED));
        for notice in notices {
            self.last += 1;
            let entry = (self.last, instance.clone(), now, notice);
            self.published.push(entry);
        }
    }

    /// Removes a server, whose clients have until `close_at` to come back.
    fn remove(&mut self, server: Uuid, close_at: DateTime<Utc>) {
        self.servers.shift_remove(&server);
        for row in self.instances.values_mut() {
            row.server.take_if(|claimed| *claimed == server);
            if row.holder.take_if(|(_, whose)| *whose == server).is_some() {
                row.close_at = Some(close_at);
            }
        }
    }
}

impl Row {
    fn is_lent_by(&self, input: &str, lender: Uuid) -> bool {
        let loan = self.loans.get(input);
        loan.is_some_and(|loan| loan.lender == Some(lender))
    }

    fn kept(&self) -> KeptInstance {
        let calls = self.calls.values().map(|call| &call.asked.info);
        KeptInstance {
            running: calls.filter(|call| call.outcome.is_none()).count(),
            ..self.kept.clone()
        }
    }
}

/// The notice that an instance no server runs is closed.
pub fn closed(instance: &InstanceRef, reason: Closed) -> Value {
    let notice = Notice::Closed {
        instance: instance.clone(),
        reason,
    };
    notification(&notice)
}

/// Returns `notice` as a client is sent it.
pub(super) fn notification(notice: &Notice) -> Value {
    let mut message = serde_json::to_value(notice).expect("notices are JSON");
    message["jsonrpc"] = "2.0".into();
    message
}

#[async_trait]
impl TreeStore for MemoryWork {
    async fn apply(&self, changes: &[TreeChange]) -> anyhow::Result<()> {
        let mut tables = self.write()?;
        for change in changes {
            match change {
                TreeChange::Insert(record) => {
                    if let Some(call) = tables.call(record.id) {
                        call.started = true;
                    }
                    tables.records.insert(record.id, record.clone());
                }
                TreeChange::State { id, state } => {
                    if let Some(record) = tables.records.get_mut(id) {
                        record.state = *state;
                    }
                }
                TreeChange::Remove { id, outcome, .. } => {
                    tables.records.shift_remove(id);
                    if let Some(outcome) = outcome {
                        tables.end(*id, outcome);
                    }
                }
                TreeChange::Resume { .. } => {}
            }
        }
        Ok(())
    }
}

#[async_trait]
impl WorkStore for MemoryWork {
    fn outlasts(&self) -> bool {
        self.shared
    }

    async fn beat(&self) -> anyhow::Result<()> {
        self.write().map(drop)?;
        Ok(())
    }

    async fn leave(&self) -> anyhow::Result<()> {
        self.expire();
        Ok(())
    }

    async fn keep(
        &self,
        instance: &KeptInstance,
        holder: Uuid,
        loans: &[KeptLoan],
    ) -> anyhow::Result<()> {
        let loans = loans.iter().map(|kept| {
            let (kept, lender) = (kept.clone(), None);
            (kept.input.clone(), LoanRow { kept, lender })
        });
        let row = Row {
            kept: instance.clone(),
            server: Some(self.server),
            holder: instance
                .expires_at
                .is_none()
                .then_some((holder, self.server)),
            close_at: instance.expires_at,
            calls: IndexMap::new(),
            made: IndexMap::new(),
            conversations: HashSet::new(),
            loans: loans.collect(),
            loan_calls: IndexMap::new(),
            followers: HashMap::new(),
        };
        let name = instance.instance.clone();
        self.write()?.instances.insert(name, row);
        Ok(())
    }

    async fn instance(&self, instance: &InstanceRef) -> anyhow::Result<Option<KeptInstance>> {
        let tables = self.lock();
        let kept = tables.instances.get(instance).map(Row::kept);
        Ok(kept.filter(|kept| kept.closing.is_none()))
    }

    async fn instances(&self, owner: &Principal) -> anyhow::Result<Vec<KeptInstance>> {
        let tables = self.lock();
        let kept = tables.instances.values().map(Row::kept);
        Ok(kept
            .filter(|kept| kept.closing.is_none() && kept.owner == *owner)
            .collect())
    }

    async fn hold(&self, instance: &InstanceRef, holder: Uuid) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let Some(row) = tables.instances.get_mut(instance) else {
            return Ok(false);
        };
        if row.kept.expires_at.is_none() {
            row.holder = Some((holder, self.server));
            row.close_at = None;
        }
        Ok(row.kept.closing.is_none())
    }

    async fn release(&self, holder: Uuid, dropped: bool) -> anyhow::Result<()> {
        let close_at = self.after(self.grace);
        let mut tables = self.write()?;
        let mut hung_up = Vec::new();
        for (name, row) in &mut tables.instances {
            if row.holder.take_if(|(held, _)| *held == holder).is_none() {
                continue;
            }
            if dropped {
                row.close_at = Some(close_at);
            } else {
                hung_up.push(name.clone());
            }
        }
        for name in hung_up {
            tables.close(&name, Closed::Disconnected);
        }
        Ok(())
    }

    async fn close(&self, instance: &InstanceRef, reason: Closed) -> anyhow::Result<()> {
        self.write()?.close(instance, reason);
        Ok(())
    }

    async fn forget(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        self.write()?.forget(instance);
        Ok(())
    }

    async fn claim(&self) -> anyhow::Result<Vec<KeptInstance>> {
        let mut tables = self.write()?;
        tables.close_late();
        let servers = tables.servers.clone();
        for (name, row) in &mut tables.instances {
            if row.server.is_none() && place(name, servers.iter().copied()) == Some(self.server) {
                row.server = Some(self.server);
            }
        }
        let claimed = tables.instances.values();
        Ok(claimed
            .filter(|row| row.server == Some(self.server))
            .map(Row::kept)
            .collect())
    }

    async fn discard(&self) -> anyhow::Result<usize> {
        let mut tables = self.write()?;
        let left = tables.instances.iter();
        let left: Vec<InstanceRef> = left
            .filter(|(_, row)| row.server.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        for name in &left {
            tables.close(name, Closed::Asked);
        }
        Ok(left.len())
    }

    async fn ask(&self, instance: &InstanceRef, call: &AskedCall) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let row = tables.instances.get_mut(instance);
        let Some(row) = row.filter(|row| row.kept.closing.is_none()) else {
            return Ok(false);
        };
        let call = CallRow {
            asked: call.clone(),
            started: false,
            cancelled: false,
        };
        row.calls.insert(call.asked.info.root, call);
        Ok(true)
    }

    async fn calls(&self, instance: &InstanceRef) -> anyhow::Result<Vec<CallInfo>> {
        let tables = self.lock();
        let calls = tables.instances.get(instance).map(|row| row.calls.values());
        let calls = calls.into_iter().flatten().map(|call| &call.asked.info);
        let ended = calls.clone().filter(|call| call.outcome.is_some()).count();
        let mut excess = ended.saturating_sub(ENDED);
        Ok(calls
            .filter(|call| {
                let forget = excess > 0 && call.outcome.is_some();
                excess -= usize::from(forget);
                !forget
            })
            .cloned()
            .collect())
    }

    async fn call(&self, root: RecordId) -> anyhow::Result<Option<LeftCall>> {
        let mut tables = self.lock();
        let records = tables.tree(root);
        Ok(tables.call(root).map(|call| LeftCall {
            asked: call.asked.clone(),
            cancelled: call.cancelled,
            records: call.started.then_some(records),
        }))
    }

    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        self.write()?.end(root, outcome);
        Ok(())
    }

    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        self.write()?.abandon(root, outcome);
        Ok(())
    }

    async fn cancel(&self, instance: &InstanceRef, root: RecordId) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let row = tables.instances.get_mut(instance);
        let call = row.and_then(|row| row.calls.get_mut(&root));
        Ok(call.map(|call| call.cancelled = true).is_some())
    }

    async fn say(
        &self,
        instance: &InstanceRef,
        root: RecordId,
        text: &str,
    ) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let row = tables.instances.get(instance);
        let call = row.and_then(|row| row.calls.get(&root));
        if call.is_none_or(|call| call.asked.info.outcome.is_some()) {
            return Ok(false);
        }
        tables.last += 1;
        let said = Said {
            id: tables.last,
            instance: instance.clone(),
            root,
            text: text.to_owned(),
        };
        tables.said.push(said);
        Ok(true)
    }

    async fn answering(&self, session: SessionId) -> anyhow::Result<bool> {
        let tables = self.lock();
        let mut calls = tables.instances.values().flat_map(|row| row.calls.values());
        Ok(calls.any(|CallRow { asked, .. }| {
            asked.info.session == Some(session) && asked.info.outcome.is_none()
        }))
    }

    async fn due(&self) -> anyhow::Result<Due> {
        let mut tables = self.write()?;
        tables.close_late();
        let now = Utc::now();
        let mut due = Due::default();
        for (name, row) in &tables.instances {
            if row.server != Some(self.server) {
                continue;
            }
            due.closing
                .extend(row.kept.closing.map(|reason| (name.clone(), reason)));
            let running = row.calls.iter();
            due.calls.extend(
                running
                    .filter(|(_, call)| call.asked.info.outcome.is_none())
                    .map(|(root, call)| (name.clone(), *root, call.cancelled)),
            );
            let said = tables.said.iter();
            due.said
                .extend(said.filter(|said| said.instance == *name).cloned());
            let since = row
                .followers
                .values()
                .filter(|(_, last)| (now - *last).to_std().is_ok_and(|age| age < FOLLOWING))
                .map(|(since, _)| *since)
                .max();
            due.followed
                .extend(since.map(|since| (name.clone(), since)));
        }
        Ok(due)
    }

    async fn loans(&self, instance: &InstanceRef) -> anyhow::Result<Vec<KeptLoan>> {
        let tables = self.lock();
        let loans = tables.instances.get(instance).map(|row| row.loans.values());
        let loans = loans.into_iter().flatten();
        Ok(loans.map(|loan| loan.kept.clone()).collect())
    }

    async fn lend(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        why: &str,
    ) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let Some(row) = tables.instances.get_mut(instance) else {
            return Ok(false);
        };
        let Some(loan) = row.loans.get_mut(input) else {
            return Ok(false);
        };
        loan.lender = Some(lender);
        for call in row.loan_calls.values_mut() {
            let another = call.taken_by.is_some_and(|by| by != lender);
            if call.input == input && another && matches!(call.state, LoanState::Taken(_)) {
                call.state = LoanState::Answered(LoanAnswer::Error(why.to_owned()));
            }
        }
        Ok(true)
    }

    async fn lent(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
    ) -> anyhow::Result<Option<Vec<LoanCall>>> {
        let tables = self.lock();
        let Some(row) = tables.instances.get(instance) else {
            return Ok(None);
        };
        if !row.is_lent_by(input, lender) {
            return Ok(None);
        }
        let calls = row.loan_calls.iter();
        let calls = calls
            .filter(|(_, row)| row.input == input && !matches!(row.state, LoanState::Answered(_)))
            .map(|(id, row)| LoanCall {
                id: *id,
                call: row.call.clone(),
            });
        Ok(Some(calls.collect()))
    }

    async fn take(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        calls: &[LoanCallId],
    ) -> anyhow::Result<Vec<LoanCallId>> {
        let mut tables = self.write()?;
        let Some(row) = tables.instances.get_mut(instance) else {
            return Ok(Vec::new());
        };
        if !row.is_lent_by(input, lender) {
            return Ok(Vec::new());
        }
        let now = Utc::now();
        let mut taken = Vec::new();
        for id in calls {
            let call = row.loan_calls.get_mut(id).filter(|row| row.input == input);
            let Some(call) = call else { continue };
            let answered = matches!(call.state, LoanState::Answered(_));
            if !answered && *call.taken_by.get_or_insert(lender) == lender {
                call.state = LoanState::Taken(now);
                taken.push(*id);
            }
        }
        Ok(taken)
    }

    async fn answer(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        call: LoanCallId,
        answer: &LoanAnswer,
    ) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let row = tables.instances.get_mut(instance);
        let call = row.and_then(|row| row.loan_calls.get_mut(&call));
        let has = |call: &&mut LoanCallRow| {
            call.input == input
                && call.taken_by == Some(lender)
                && matches!(call.state, LoanState::Taken(_))
        };
        let answered = call
            .filter(has)
            .map(|call| call.state = LoanState::Answered(answer.clone()));
        Ok(answered.is_some())
    }

    async fn ask_lender(
        &self,
        instance: &InstanceRef,
        input: &str,
        call: &LoanCall,
    ) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let row = tables.instances.get_mut(instance);
        let Some(row) = row.filter(|row| row.loans.contains_key(input)) else {
            return Ok(false);
        };
        let asked = LoanCallRow {
            input: input.to_owned(),
            call: call.call.clone(),
            taken_by: None,
            state: LoanState::Waiting,
        };
        row.loan_calls.insert(call.id, asked);
        Ok(true)
    }

    async fn loan_call(&self, call: LoanCallId) -> anyhow::Result<Option<LoanState>> {
        let tables = self.lock();
        let mut rows = tables.instances.values();
        let found = rows.find_map(|row| row.loan_calls.get(&call));
        Ok(found.map(|call| call.state.clone()))
    }

    async fn withdraw(&self, call: LoanCallId, waiting: bool) -> anyhow::Result<bool> {
        let mut tables = self.write()?;
        let mut rows = tables.instances.values_mut();
        let Some(row) = rows.find(|row| row.loan_calls.contains_key(&call)) else {
            return Ok(false);
        };
        if waiting && row.loan_calls[&call].state != LoanState::Waiting {
            return Ok(false);
        }
        row.loan_calls.shift_remove(&call);
        Ok(true)
    }

    async fn withdraw_all(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        if let Some(row) = self.write()?.instances.get_mut(instance) {
            row.loan_calls.clear();
        }
        Ok(())
    }

    async fn keep_made(
        &self,
        instance: &InstanceRef,
        made: InstanceId,
        name: &str,
    ) -> anyhow::Result<()> {
        if let Some(row) = self.write()?.instances.get_mut(instance) {
            row.made.insert(made, name.to_owned());
        }
        Ok(())
    }

    async fn forget_made(&self, made: InstanceId) -> anyhow::Result<()> {
        for row in self.write()?.instances.values_mut() {
            row.made.shift_remove(&made);
        }
        Ok(())
    }

    async fn made(&self, instance: &InstanceRef) -> anyhow::Result<Vec<String>> {
        let tables = self.lock();
        let row = tables.instances.get(instance);
        Ok(row
            .map(|row| row.made.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        if let Some(row) = self.write()?.instances.get_mut(instance) {
            row.made.clear();
        }
        Ok(())
    }

    async fn keep_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<()> {
        if let Some(row) = self.write()?.instances.get_mut(instance) {
            row.conversations.insert(conversation);
        }
        Ok(())
    }

    async fn has_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<bool> {
        let tables = self.lock();
        let row = tables.instances.get(instance);
        Ok(row.is_some_and(|row| row.conversations.contains(&conversation)))
    }

    async fn follow(&self, instance: &InstanceRef, new: bool) -> anyhow::Result<i64> {
        let mut tables = self.write()?;
        let now = Utc::now();
        if let Some(row) = tables.instances.get_mut(instance) {
            let (since, last) = row.followers.entry(self.server).or_insert((now, now));
            *last = now;
            if new {
                *since = now;
            }
        }
        Ok(tables.last)
    }

    async fn publish(&self, instance: &InstanceRef, notices: Vec<Value>) -> anyhow::Result<()> {
        self.write()?.publish(instance, notices);
        Ok(())
    }

    async fn published(&self, instance: &InstanceRef, after: i64) -> anyhow::Result<Published> {
        let tables = self.lock();
        let published = tables.published.iter();
        Ok(Published {
            notices: published
                .filter(|(at, of, _, _)| *at > after && of == instance)
                .map(|(at, _, _, notice)| (*at, notice.clone()))
                .collect(),
            gone: !tables.instances.contains_key(instance),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_a_gone_servers_instances_move() {
        let servers: Vec<Uuid> = (0..4).map(|_| Uuid::now_v7()).collect();
        let names: Vec<InstanceRef> = (0..400).map(|n| format!("instance-{n}").into()).collect();
        let before = names.iter().map(|name| place(name, servers.clone()));
        let before: Vec<_> = before.map(Option::unwrap).collect();
        let (gone, rest) = servers.split_first().unwrap();
        let mut taken = HashSet::new();
        for (name, before) in names.iter().zip(&before) {
            let after = place(name, rest.to_vec()).unwrap();
            if before == gone {
                taken.insert(after);
            } else {
                assert_eq!(after, *before);
            }
        }
        // Whatever it had is shared out.
        assert_eq!(taken.len(), rest.len());
        assert_eq!(place(&names[0], []), None);
    }
}
