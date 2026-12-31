//! The harness: holds the Activation Tree and runs its leaves as tasks.
//!
//! A single actor owns the tree. Calls, task completions, and cancellations
//! arrive as commands; each is applied to completion before the next, so tree
//! transitions never interleave.

use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use crate::action::{ActionContext, Emission, Intrinsic};
use crate::name::{InstanceId, NodeId, OUT, OutputName, Principal, RecordId, SessionId};
use crate::patch::{Edge, NodeKind, Patch};
use crate::schema::SchemaError;
use crate::tree::{
    ActivationRecord, ActivationTree, Frame, RecordState, Removal, ResumeError, StoredRecord,
    TreeChange, TreeSnapshot, TreeStore, rebuild,
};

/// Who a call is for and by, which everything it starts inherits: patches its
/// tools call, jobs, intercepts, and imported modules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Authority {
    /// Whose sessions and credentials the call uses. It's fixed when an
    /// export instance is made.
    pub owner: Principal,
    /// Who made the call. An instance may outlive the client that made it and
    /// be used from others, so each call has its own.
    pub actor: Principal,
    /// The export instance a consumer called into, rather than one of a module
    /// or of the runner's patches below it.
    pub instance: Option<InstanceId>,
}

/// Metadata a caller attaches to its Root Frame.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallOptions {
    pub session: Option<SessionId>,
    /// The caller's identity, for tracing, e.g. a tool invocation.
    pub caller: Option<String>,
    pub authority: Authority,
}

/// How a call ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CallOutcome {
    /// A Terminal Action was reached; `data` is its input.
    Returned { terminal: NodeId, data: Value },
    /// Every thread was removed without reaching a Terminal Action.
    Exhausted,
    /// The Root Frame was cancelled.
    Cancelled,
    /// An action in the call failed.
    Failed { action: String, error: String },
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum CallError {
    #[error("patch `{patch}` has no hook `{hook}`")]
    UnknownHook { patch: String, hook: NodeId },
    #[error("invalid input for `{hook}`: {error}")]
    InvalidInput { hook: NodeId, error: SchemaError },
    #[error("the harness has stopped")]
    Stopped,
}

impl Patch {
    /// Checks that a call can enter the patch through `hook` with `input`.
    pub fn check(&self, hook: &NodeId, input: &Value) -> Result<(), CallError> {
        let schema = self.hook(hook).ok_or_else(|| CallError::UnknownHook {
            patch: self.name().to_string(),
            hook: hook.clone(),
        })?;
        schema
            .validate(input)
            .map_err(|error| CallError::InvalidInput {
                hook: hook.clone(),
                error,
            })
    }
}

/// The action a [`CallOutcome::Failed`] names when the harness stopped running
/// the call.
pub const HARNESS: &str = "harness";

/// A call in flight.
#[derive(Debug)]
pub struct Call {
    /// The call's Root Frame.
    pub root: RecordId,
    outcome: oneshot::Receiver<CallOutcome>,
}

impl Call {
    pub async fn outcome(self) -> CallOutcome {
        self.outcome.await.unwrap_or_else(|_| CallOutcome::Failed {
            action: HARNESS.to_owned(),
            error: "the harness stopped before the call completed".to_owned(),
        })
    }
}

enum Command {
    Call {
        root: RecordId,
        patch: Arc<Patch>,
        hook: NodeId,
        input: Value,
        options: CallOptions,
        reply: oneshot::Sender<CallOutcome>,
    },
    Completed {
        record: RecordId,
        result: anyhow::Result<Vec<Emission>>,
    },
    Cancel {
        record: RecordId,
    },
    Resume {
        root: RecordId,
        records: Vec<ActivationRecord>,
        reply: oneshot::Sender<CallOutcome>,
    },
    Suspend {
        root: RecordId,
    },
    Flush {
        reply: oneshot::Sender<()>,
    },
}

/// What the actor sends the persistence task, in order.
enum Journal {
    /// Every change of one command, stored together: a tree cut off between
    /// them would hold both a record and what replaced it. The sender hears
    /// whether they were, if anything waits for it.
    Changes(Vec<TreeChange>, Option<watch::Sender<Saved>>),
    /// Acknowledged once every earlier change has been applied.
    Flush(oneshot::Sender<()>),
}

/// Whether changes are in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Saved {
    NotYet,
    Yes,
    Failed,
}

/// How long to wait before storing changes again, each time that fails.
const RETRIES: [Duration; 3] = [
    Duration::from_millis(50),
    Duration::from_millis(250),
    Duration::from_secs(1),
];

/// A cloneable handle for calling into the harness.
#[derive(Clone, Debug)]
pub struct HarnessHandle {
    commands: mpsc::UnboundedSender<Command>,
    tree: watch::Receiver<TreeSnapshot>,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Call { root, hook, .. } => write!(f, "Call({root}, {hook})"),
            Command::Completed { record, .. } => write!(f, "Completed({record})"),
            Command::Cancel { record } => write!(f, "Cancel({record})"),
            Command::Resume { root, .. } => write!(f, "Resume({root})"),
            Command::Suspend { root } => write!(f, "Suspend({root})"),
            Command::Flush { .. } => f.write_str("Flush"),
        }
    }
}

/// Starts a harness on the current Tokio runtime. When `store` is given,
/// every tree transition is persisted to it in order, and an action runs only
/// once its record is: whatever it does, a harness that takes over from this
/// one knows that it may have.
pub fn spawn(store: Option<Arc<dyn TreeStore>>) -> HarnessHandle {
    let (commands, receiver) = mpsc::unbounded_channel();
    let (snapshot, tree) = watch::channel(TreeSnapshot::default());
    let journal = store.map(|store| {
        let (sender, changes) = mpsc::unbounded_channel();
        tokio::spawn(persist(store, changes));
        sender
    });
    let actor = Actor {
        tree: ActivationTree::default(),
        tasks: HashMap::new(),
        callers: HashMap::new(),
        queue: VecDeque::new(),
        commands: commands.downgrade(),
        journal,
        changes: Vec::new(),
        saving: None,
        snapshot,
        dirty: false,
    };
    tokio::spawn(actor.run(receiver));
    HarnessHandle { commands, tree }
}

impl HarnessHandle {
    /// Calls `hook` of `patch`, creating a Root Frame. The input is
    /// type-checked against the hook's schema before the call starts.
    pub fn call(
        &self,
        patch: &Arc<Patch>,
        hook: impl Into<NodeId>,
        input: Value,
        options: CallOptions,
    ) -> Result<Call, CallError> {
        let (call, ()) = self.call_with(patch, hook, input, options, |_| ())?;
        Ok(call)
    }

    /// Calls as [`HarnessHandle::call`] does, running `prepare` with the Root
    /// Frame's id before any of its actions can, to set up what they look up
    /// by it.
    pub fn call_with<T>(
        &self,
        patch: &Arc<Patch>,
        hook: impl Into<NodeId>,
        input: Value,
        options: CallOptions,
        prepare: impl FnOnce(RecordId) -> T,
    ) -> Result<(Call, T), CallError> {
        self.call_as(RecordId::generate(), patch, hook, input, options, prepare)
    }

    /// Calls as [`HarnessHandle::call_with`] does, making `root` the Root
    /// Frame's id, which has to be new.
    pub fn call_as<T>(
        &self,
        root: RecordId,
        patch: &Arc<Patch>,
        hook: impl Into<NodeId>,
        input: Value,
        options: CallOptions,
        prepare: impl FnOnce(RecordId) -> T,
    ) -> Result<(Call, T), CallError> {
        let hook = hook.into();
        patch.check(&hook, &input)?;
        let prepared = prepare(root);
        let (reply, outcome) = oneshot::channel();
        self.commands
            .send(Command::Call {
                root,
                patch: patch.clone(),
                hook,
                input,
                options,
                reply,
            })
            .map_err(|_| CallError::Stopped)?;
        Ok((Call { root, outcome }, prepared))
    }

    /// Cancels `record` and its descendants. Cancelling a Root Frame ends its
    /// call with [`CallOutcome::Cancelled`].
    pub fn cancel(&self, record: RecordId) {
        // A stopped harness has nothing left to cancel.
        let _ = self.commands.send(Command::Cancel { record });
    }

    /// Goes on with a call to `patch` that another harness was running when it
    /// stopped, from `stored`: its Root Frame and everything under that. Its
    /// ids stay the same. An action that was executing decides what to do
    /// about it: see [`Intrinsic::resume`]. `prepare` is as
    /// [`HarnessHandle::call_with`] has it.
    pub fn resume_with<T>(
        &self,
        patch: &Arc<Patch>,
        stored: Vec<StoredRecord>,
        authority: Authority,
        prepare: impl FnOnce(RecordId) -> T,
    ) -> Result<(Call, T), ResumeError> {
        let records = rebuild(patch, stored, authority)?;
        let root = records
            .iter()
            .find(|record| record.parent.is_none())
            .ok_or(ResumeError::Missing)?
            .id;
        let prepared = prepare(root);
        let (reply, outcome) = oneshot::channel();
        self.commands
            .send(Command::Resume {
                root,
                records,
                reply,
            })
            .map_err(|_| ResumeError::Stopped)?;
        Ok((Call { root, outcome }, prepared))
    }

    /// Stops running the call `root`, leaving its records in the store for
    /// another harness to resume. Here, it ends as if the harness had stopped.
    pub fn suspend(&self, root: RecordId) {
        // A stopped harness has nothing left to suspend.
        let _ = self.commands.send(Command::Suspend { root });
    }

    /// Waits until every tree transition so far has been persisted. Callers
    /// about to exit use this so the store does not miss the final changes.
    pub async fn flush(&self) {
        let (reply, done) = oneshot::channel();
        if self.commands.send(Command::Flush { reply }).is_ok() {
            // A stopped harness has nothing left to flush.
            let _ = done.await;
        }
    }

    /// Returns a receiver that observes the Activation Tree as it changes.
    pub fn tree(&self) -> watch::Receiver<TreeSnapshot> {
        self.tree.clone()
    }
}

async fn persist(store: Arc<dyn TreeStore>, mut journal: mpsc::UnboundedReceiver<Journal>) {
    let mut entries = Vec::new();
    let mut changes = Vec::new();
    let mut waiting = Vec::new();
    while journal.recv_many(&mut entries, 256).await > 0 {
        for entry in entries.drain(..) {
            match entry {
                Journal::Changes(more, waiter) => {
                    changes.extend(more);
                    waiting.extend(waiter);
                }
                Journal::Flush(reply) => {
                    save(&*store, &mut changes, &mut waiting).await;
                    let _ = reply.send(());
                }
            }
        }
        save(&*store, &mut changes, &mut waiting).await;
    }
}

/// Stores `changes`, telling `waiting` whether it did.
async fn save(
    store: &dyn TreeStore,
    changes: &mut Vec<TreeChange>,
    waiting: &mut Vec<watch::Sender<Saved>>,
) {
    let mut saved = Saved::Yes;
    if !changes.is_empty()
        && let Err(error) = apply(store, changes).await
    {
        tracing::error!(
            error = format!("{error:#}"),
            "failed to persist tree changes"
        );
        saved = Saved::Failed;
    }
    changes.clear();
    for waiter in waiting.drain(..) {
        waiter.send_replace(saved);
    }
}

async fn apply(store: &dyn TreeStore, changes: &[TreeChange]) -> anyhow::Result<()> {
    for delay in RETRIES {
        match store.apply(changes).await {
            Ok(()) => return Ok(()),
            Err(error) => tracing::warn!("couldn't persist tree changes yet: {error:#}"),
        }
        tokio::time::sleep(delay).await;
    }
    store.apply(changes).await
}

struct Actor {
    tree: ActivationTree,
    tasks: HashMap<RecordId, AbortHandle>,
    callers: HashMap<RecordId, oneshot::Sender<CallOutcome>>,
    /// Records created but not yet dispatched. Creating every sibling before
    /// dispatching any keeps a Wait from firing before its peers exist.
    queue: VecDeque<RecordId>,
    /// Weak, so that the actor stops once every handle and task is gone.
    commands: mpsc::WeakUnboundedSender<Command>,
    journal: Option<mpsc::UnboundedSender<Journal>>,
    /// What the command being handled changed so far.
    changes: Vec<TreeChange>,
    /// Hears when those are stored, if an action waits for it.
    saving: Option<watch::Sender<Saved>>,
    snapshot: watch::Sender<TreeSnapshot>,
    dirty: bool,
}

impl Actor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = commands.recv().await {
            self.handle(command);
            while let Ok(command) = commands.try_recv() {
                self.handle(command);
            }
            if std::mem::take(&mut self.dirty) {
                self.snapshot.send_replace(self.tree.snapshot());
            }
        }
    }

    fn handle(&mut self, command: Command) {
        tracing::trace!(?command, "harness command");
        match command {
            Command::Call {
                root,
                patch,
                hook,
                input,
                options,
                reply,
            } => {
                self.callers.insert(root, reply);
                let frame = Frame::Root {
                    patch: patch.clone(),
                    hook: hook.clone(),
                    options,
                };
                self.insert(root, frame, input.clone(), None, Vec::new(), None);
                self.set_state(root, RecordState::Suspended);
                self.create(&patch, &hook, input, root, Vec::new(), None);
            }
            Command::Completed { record, result } => self.complete(record, result),
            Command::Cancel { record } => self.cancel(record),
            Command::Resume {
                root,
                records,
                reply,
            } => {
                self.callers.insert(root, reply);
                self.resume(root, records);
            }
            Command::Suspend { root } => self.suspend(root),
            Command::Flush { reply } => match &self.journal {
                Some(journal) => {
                    let _ = journal.send(Journal::Flush(reply));
                }
                None => {
                    let _ = reply.send(());
                }
            },
        }
        while let Some(id) = self.queue.pop_front() {
            self.dispatch(id);
        }
        if let Some(journal) = &self.journal
            && !self.changes.is_empty()
        {
            // The persistence task only stops with the runtime.
            let changes = std::mem::take(&mut self.changes);
            let _ = journal.send(Journal::Changes(changes, self.saving.take()));
        }
    }

    /// Takes up the records of call `root`, which are stored already.
    fn resume(&mut self, root: RecordId, records: Vec<ActivationRecord>) {
        self.journal(|| TreeChange::Resume { id: root });
        let mut executing = Vec::new();
        for mut record in records {
            record.seq = self.tree.next_seq();
            if record.state == RecordState::Running {
                executing.push(record.id);
            }
            self.tree.insert(record);
        }
        self.dirty = true;
        for id in executing {
            let action = self.tree.get(id).and_then(|record| {
                let Frame::Action { patch, node } = &record.frame else {
                    return None;
                };
                match &patch.node(node)?.kind {
                    NodeKind::Intrinsic { action, .. } => {
                        Some((action.clone(), record.input.clone()))
                    }
                    _ => None,
                }
            });
            match action {
                Some((action, input)) => self.spawn(id, action, input, true),
                None => self.queue.push_back(id),
            }
        }
    }

    /// Forgets call `root` without storing that it's gone.
    fn suspend(&mut self, root: RecordId) {
        for record in self.tree.remove_subtree(root) {
            if let Some(task) = self.tasks.remove(&record.id) {
                task.abort();
            }
            self.dirty = true;
        }
        self.callers.remove(&root);
    }

    // MARK: Records

    fn insert(
        &mut self,
        id: RecordId,
        frame: Frame,
        input: Value,
        parent: Option<RecordId>,
        causes: Vec<RecordId>,
        via: Option<Edge>,
    ) {
        let record = ActivationRecord {
            id,
            seq: self.tree.next_seq(),
            frame,
            input,
            parent,
            causes,
            via,
            state: RecordState::Running,
        };
        self.journal(|| TreeChange::Insert(StoredRecord::from(&record)));
        self.tree.insert(record);
        self.dirty = true;
    }

    /// Creates a record for an activation of `node` and queues its dispatch.
    fn create(
        &mut self,
        patch: &Arc<Patch>,
        node: &NodeId,
        input: Value,
        parent: RecordId,
        causes: Vec<RecordId>,
        via: Option<Edge>,
    ) -> RecordId {
        let id = RecordId::generate();
        let frame = Frame::Action {
            patch: patch.clone(),
            node: node.clone(),
        };
        self.insert(id, frame, input, Some(parent), causes, via);
        self.queue.push_back(id);
        id
    }

    fn set_state(&mut self, id: RecordId, state: RecordState) {
        if let Some(record) = self.tree.get_mut(id) {
            record.state = state;
            self.journal(|| TreeChange::State { id, state });
            self.dirty = true;
        }
    }

    /// Removes `id` and its descendants, aborting any of their tasks.
    fn remove(&mut self, id: RecordId, reason: Removal) {
        self.remove_with(id, reason, None, None);
    }

    /// Removes `id` like [`Self::remove`], journaling `error`, and the
    /// `outcome` of the call if it's a Root Frame, with the removal of `id`
    /// itself.
    fn remove_with(
        &mut self,
        id: RecordId,
        reason: Removal,
        error: Option<&str>,
        mut outcome: Option<&CallOutcome>,
    ) {
        for record in self.tree.remove_subtree(id) {
            if let Some(task) = self.tasks.remove(&record.id) {
                task.abort();
            }
            let (reason, error, outcome) = if record.id == id {
                (reason, error.map(str::to_owned), outcome.take().cloned())
            } else {
                (Removal::Cancelled, None, None)
            };
            self.journal(|| TreeChange::Remove {
                id: record.id,
                reason,
                error,
                outcome,
            });
            self.dirty = true;
        }
    }

    fn journal(&mut self, change: impl FnOnce() -> TreeChange) {
        if self.journal.is_some() {
            self.changes.push(change());
        }
    }

    // MARK: Dispatch

    fn dispatch(&mut self, id: RecordId) {
        // Records cancelled between creation and dispatch are skipped.
        let Some(record) = self.tree.get(id) else {
            return;
        };
        let Frame::Action { patch, node } = &record.frame else {
            return;
        };
        let patch = patch.clone();
        let node = patch
            .node(node)
            .expect("records reference nodes of their own patch")
            .clone();
        let parent = record.parent.expect("action records have parents");
        let input = record.input.clone();

        match &node.kind {
            NodeKind::Hook => self.emit(id, vec![Emission::new(OUT, input)]),
            NodeKind::Terminal => self.terminate(id, parent, (&node.id).into(), input),
            NodeKind::Select => {
                for sibling in self.tree.child_ids(parent) {
                    if sibling != id {
                        self.remove(sibling, Removal::Cancelled);
                    }
                }
                self.emit(id, vec![Emission::new(OUT, input)]);
            }
            NodeKind::Wait => {
                self.set_state(id, RecordState::Parked);
                self.join(parent);
            }
            NodeKind::Patch { patch: inner, hook } => {
                self.set_state(id, RecordState::Suspended);
                self.create(inner, hook, input, id, Vec::new(), None);
            }
            NodeKind::Intrinsic { action, .. } => self.spawn(id, action.clone(), input, false),
        }
    }

    /// Executes `action` as `id`'s task, or goes on with it if it's `resumed`.
    fn spawn(&mut self, id: RecordId, action: Arc<dyn Intrinsic>, input: Value, resumed: bool) {
        let Some(commands) = self.commands.upgrade() else {
            return;
        };
        let root = self.tree.root_of(id);
        let (session, authority) = match self.tree.get(root).map(|record| &record.frame) {
            Some(Frame::Root { options, .. }) => (options.session, options.authority.clone()),
            _ => (None, Authority::default()),
        };
        let ctx = ActionContext {
            record: id,
            root,
            session,
            authority,
            harness: HarnessHandle {
                commands: commands.clone(),
                tree: self.snapshot.subscribe(),
            },
        };
        let saved = self.journal.is_some().then(|| {
            let saving = self
                .saving
                .get_or_insert_with(|| watch::Sender::new(Saved::NotYet));
            saving.subscribe()
        });
        let task = tokio::spawn(async move {
            let running = async {
                if let Some(saved) = saved {
                    until_saved(saved).await?;
                }
                if resumed {
                    action.resume(ctx, input).await
                } else {
                    action.run(ctx, input).await
                }
            };
            let result = AssertUnwindSafe(running)
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| {
                    let message = panic
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_owned())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    Err(anyhow::anyhow!("action panicked: {message}"))
                });
            let _ = commands.send(Command::Completed { record: id, result });
        });
        self.tasks.insert(id, task.abort_handle());
    }

    // MARK: Transitions

    fn complete(&mut self, id: RecordId, result: anyhow::Result<Vec<Emission>>) {
        self.tasks.remove(&id);
        // A record cancelled while its task was in flight is already gone.
        let Some(record) = self.tree.get(id) else {
            return;
        };
        let result = result.and_then(|emissions| {
            let node = match &record.frame {
                Frame::Action { patch, node } => patch.node(node),
                Frame::Root { .. } => None,
            };
            let Some(node) = node else {
                return Ok(emissions);
            };
            if let Some(undeclared) = emissions
                .iter()
                .find(|emission| !node.outputs.contains_key(&emission.output))
            {
                anyhow::bail!("emitted on undeclared output `{}`", undeclared.output);
            }
            if let Some(violation) = node.behavior.violation(&emissions, node.outputs.len()) {
                anyhow::bail!(violation);
            }
            Ok(emissions)
        });
        match result {
            Ok(emissions) => self.emit(id, emissions),
            Err(error) => {
                let action = record.frame.label();
                let root = self.tree.root_of(id);
                let error = format!("{error:#}");
                tracing::warn!(%action, %error, "action failed");
                self.remove_with(id, Removal::Failed, Some(&error), None);
                self.finish(root, Removal::Failed, CallOutcome::Failed { action, error });
            }
        }
    }

    /// Sends each emission along every edge leaving its output. The first
    /// activation replaces the emitter; others start sibling threads.
    fn emit(&mut self, id: RecordId, emissions: Vec<Emission>) {
        let Some(record) = self.tree.get(id) else {
            return;
        };
        let Frame::Action { patch, node } = &record.frame else {
            return;
        };
        let (patch, node) = (patch.clone(), node.clone());
        let parent = record.parent.expect("action records have parents");

        let mut created = false;
        for emission in emissions {
            for edge in patch.edges_from(&node, &emission.output) {
                let via = Some(edge.clone());
                self.create(
                    &patch,
                    &edge.to,
                    emission.data.clone(),
                    parent,
                    vec![id],
                    via,
                );
                created = true;
            }
        }
        if created {
            self.remove(id, Removal::Replaced);
        } else {
            self.remove(id, Removal::Exhausted);
            self.vacate(parent);
        }
    }

    /// Handles the removal of one of `parent`'s threads without replacement.
    fn vacate(&mut self, parent: RecordId) {
        if self.tree.has_children(parent) {
            self.join(parent);
            return;
        }
        let Some(record) = self.tree.get(parent) else {
            return;
        };
        match (&record.frame, record.parent) {
            (Frame::Action { .. }, Some(grandparent)) => {
                // An interior action whose patch emptied completes without
                // emitting.
                self.remove(parent, Removal::Exhausted);
                self.vacate(grandparent);
            }
            _ => self.finish(parent, Removal::Exhausted, CallOutcome::Exhausted),
        }
    }

    /// Fires a Wait Action once every thread under `parent` is parked at it.
    fn join(&mut self, parent: RecordId) {
        let mut wait: Option<&NodeId> = None;
        let mut arrivals = Vec::new();
        for child in self.tree.children(parent) {
            let Frame::Action { node, .. } = &child.frame else {
                return;
            };
            if child.state != RecordState::Parked || wait.is_some_and(|wait| wait != node) {
                return;
            }
            wait = Some(node);
            arrivals.push(child);
        }
        let (Some(wait), Some(first)) = (wait.cloned(), arrivals.first()) else {
            return;
        };
        let patch = first.frame.patch().clone();
        arrivals.sort_by_key(|record| record.seq);
        let entries: Vec<Value> = arrivals
            .iter()
            .map(|record| {
                json!({
                    "edge": record.via.as_ref().map(Edge::source),
                    "data": record.input,
                })
            })
            .collect();
        let causes: Vec<RecordId> = arrivals.iter().map(|record| record.id).collect();

        for id in &causes {
            self.remove(*id, Removal::Replaced);
        }
        let id = RecordId::generate();
        let frame = Frame::Action { patch, node: wait };
        let data = json!({ "results": entries });
        self.insert(id, frame, data.clone(), Some(parent), causes, None);
        self.emit(id, vec![Emission::new(OUT, data)]);
    }

    /// Handles a thread reaching a Terminal Action: cancels every thread
    /// under `parent` and invokes its continuation.
    fn terminate(&mut self, id: RecordId, parent: RecordId, terminal: OutputName, data: Value) {
        for child in self.tree.child_ids(parent) {
            let reason = if child == id {
                Removal::Replaced
            } else {
                Removal::Cancelled
            };
            self.remove(child, reason);
        }
        let Some(record) = self.tree.get(parent) else {
            return;
        };
        match &record.frame {
            Frame::Root { .. } => self.finish(
                parent,
                Removal::Returned,
                CallOutcome::Returned {
                    terminal: terminal.as_str().into(),
                    data,
                },
            ),
            // The outer action emits along the output named after the
            // terminal: a tail call at the outer level.
            Frame::Action { .. } => self.emit(parent, vec![Emission::new(terminal, data)]),
        }
    }

    fn cancel(&mut self, id: RecordId) {
        let Some(record) = self.tree.get(id) else {
            return;
        };
        match record.parent {
            None => self.finish(id, Removal::Cancelled, CallOutcome::Cancelled),
            Some(parent) => {
                self.remove(id, Removal::Cancelled);
                self.vacate(parent);
            }
        }
    }

    /// Removes the Root Frame `root` and returns `outcome` to its caller.
    fn finish(&mut self, root: RecordId, reason: Removal, outcome: CallOutcome) {
        let error = match &outcome {
            CallOutcome::Failed { action, error } => Some(format!("`{action}`: {error}")),
            _ => None,
        };
        self.remove_with(root, reason, error.as_deref(), Some(&outcome));
        if let Some(caller) = self.callers.remove(&root) {
            // The caller may have stopped waiting; the call is complete
            // either way.
            let _ = caller.send(outcome);
        }
    }
}

/// Waits until an action's record is stored, failing if it can't be.
async fn until_saved(mut saved: watch::Receiver<Saved>) -> anyhow::Result<()> {
    let settled = saved.wait_for(|saved| *saved != Saved::NotYet).await;
    anyhow::ensure!(
        settled.is_ok_and(|saved| *saved == Saved::Yes),
        "it wasn't run, since its state couldn't be stored first"
    );
    Ok(())
}
