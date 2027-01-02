//! The harness's end: runs the export instances that clients make, and tells
//! them what happens there.
//!
//! What a client asks for goes to the [`WorkStore`], and a [`Host`] does what's
//! there for the instances it claims. So a client needn't be connected to the
//! server that runs its instance, and doesn't notice when another takes over.
//!
//! What a client may ask of it is up to its [`Access`](super::access::Access).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, SubsecRound, Utc};
use indexmap::IndexMap;
use ivcore::{
    Authority, CallOptions, CallOutcome, HARNESS, HarnessHandle, InstanceId, Principal, RecordId,
    SessionId, StoredRecord,
};
use ivllm::{ConversationId, Delta};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

use crate::address::Side;
use crate::export::{ExportCall, ExportInstance, ExportWorld};
use crate::image::{Capability, Runtime};
use crate::inbox::{Inbox, SaidId};
use crate::interface::ProfileSpec;
use crate::lend::Lent;
use crate::mcp::RpcError;
use crate::mint::{Keeper, Mint};
use crate::store::{AgentEvent, ConversationStore, Session};
use crate::trigger::Trigger;

use super::protocol::{
    CallInfo, Closed, Input, InputProfile, InstanceRef, Lifetime, Notice, Profile,
};
use super::work::{
    AskedCall, Due, FOLLOWING, KeptInstance, KeptLoan, LeftCall, Lost, WorkStore, notification,
};

/// Who a request acts for, and who makes it. It's the server's word for who the
/// client is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub owner: Principal,
    pub actor: Principal,
}

impl Identity {
    /// Returns the identity of whoever runs the harness, acting for
    /// themselves.
    pub fn local() -> Self {
        Self {
            owner: Principal::local(),
            actor: Principal::local(),
        }
    }
}

/// What a [`Host`] serves.
pub struct Options {
    pub harness: HarnessHandle,
    pub runtime: Runtime,
    pub store: Arc<dyn ConversationStore>,
    /// The channel the runtime's agents publish on.
    pub events: broadcast::Sender<AgentEvent>,
    pub triggers: Vec<Trigger>,
    /// The most time a detached instance gets.
    pub limit: Duration,
    /// Where instances are kept, which it may share with other servers.
    pub work: Arc<dyn WorkStore>,
}

/// How often a host looks for what there is to do. What its own clients ask for
/// it does at once.
const TICK: Duration = Duration::from_millis(250);

/// How often it says it's running, and claims instances that no server runs.
pub const BEAT: Duration = Duration::from_secs(2);

/// How often what another server publishes is read, and how much of it goes
/// together.
pub(super) const FOLLOW: Duration = Duration::from_millis(100);

/// How long to wait for the last of what another server published of an
/// instance that's closed.
const LAST: Duration = Duration::from_secs(2);

/// How many notices wait for a client to take them before whoever sends the next
/// waits too.
const QUEUE: usize = 256;

/// A harness, served to clients.
pub struct Host {
    pub(super) options: Options,
    held: Mutex<Held>,
    /// Told that there's something to do.
    pub(super) poke: Arc<Notify>,
    /// Told of changes to the calls to what clients lend.
    pub(super) loans: Arc<Notify>,
    /// Held while doing it.
    pass: tokio::sync::Mutex<()>,
    /// Whether it's stopping, and starts nothing more.
    pub(super) stopping: AtomicBool,
    /// Whether other servers have taken its place.
    lost: watch::Sender<bool>,
}

/// The instances a host runs.
#[derive(Default)]
struct Held {
    instances: IndexMap<InstanceId, Arc<Hosted>>,
    /// Those that are closing, which the store still has.
    closing: HashSet<InstanceRef>,
}

impl Held {
    fn named(&self, name: &InstanceRef) -> Option<&Arc<Hosted>> {
        self.instances.values().find(|hosted| hosted.name == *name)
    }
}

/// An export instance a client made, which this harness runs.
pub(super) struct Hosted {
    export: Arc<ExportInstance>,
    /// What clients call it, whichever harness runs it.
    name: InstanceRef,
    /// Whether the harness is stopping and leaves it to the next one. What
    /// happens to it from then on isn't kept.
    suspended: AtomicBool,
    /// Why it closed, once it has.
    closed: watch::Sender<Option<Closed>>,
    /// How many calls are running.
    running: watch::Sender<usize>,
    /// The names of what calls made in it that ended with another harness. A
    /// call that harness left may have been using them.
    gone: Vec<String>,
    pub(super) state: Mutex<State>,
}

#[derive(Default)]
pub(super) struct State {
    /// Every call it was asked for that this harness has seen to.
    seen: HashSet<RecordId>,
    /// Told how each call ends.
    attached: Vec<mpsc::UnboundedSender<(RecordId, CallOutcome)>>,
    /// The first conversation of each running Root Frame, which is its
    /// agent's own, hears what the user says.
    inboxes: HashMap<RecordId, Weak<Inbox>>,
    /// What's gone to those.
    said: HashSet<SaidId>,
    /// Every conversation that ran in the instance here.
    pub(super) conversations: HashSet<ConversationId>,
    /// Publishes it for other servers' clients, since when one last started to
    /// follow it.
    publishing: Option<(DateTime<Utc>, AbortHandle)>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A request's params aren't what its method takes, or name something the
/// client has no such thing as.
pub(super) fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(-32602, message)
}

pub(super) fn failed(error: impl Into<anyhow::Error>) -> RpcError {
    RpcError::new(-32603, format!("{:#}", error.into()))
}

impl Hosted {
    fn id(&self) -> InstanceId {
        self.export.id()
    }

    /// The instance of `side`'s patches, if it has any.
    fn callee(&self, side: Side) -> Option<Arc<ExportInstance>> {
        match side {
            Side::Image => Some(self.export.clone()),
            Side::Runner => self.export.runner(),
        }
    }

    /// Records what clients may later ask about in `event`, one of the
    /// instance's own. Returns its conversation if that's new.
    fn note(&self, event: &AgentEvent) -> Option<ConversationId> {
        let mut state = lock(&self.state);
        let conversation = match event {
            AgentEvent::Inbox {
                conversation,
                root,
                inbox,
                ..
            } => {
                state.inboxes.retain(|_, inbox| inbox.strong_count() > 0);
                let inbox = Arc::downgrade(inbox);
                state.inboxes.entry(*root).or_insert(inbox);
                conversation
            }
            AgentEvent::Message { conversation, .. }
            | AgentEvent::Delta { conversation, .. }
            | AgentEvent::Status { conversation, .. } => conversation,
        };
        state
            .conversations
            .insert(*conversation)
            .then_some(*conversation)
    }

    pub(super) fn inbox(&self, root: RecordId) -> Option<Arc<Inbox>> {
        lock(&self.state).inboxes.get(&root)?.upgrade()
    }

    /// Records how call `root` ended, and tells every client attached.
    async fn end(&self, work: &dyn WorkStore, root: RecordId, outcome: CallOutcome) {
        // It may still have ended by itself just before.
        let stopped = match &outcome {
            CallOutcome::Cancelled => true,
            CallOutcome::Failed { action, .. } => action == HARNESS,
            _ => false,
        };
        if self.suspended.load(Ordering::SeqCst) && stopped {
            // The next harness goes on with it.
            self.running.send_modify(|running| *running -= 1);
            return;
        }
        // Before clients hear of it, so they aren't told of another end by the
        // next harness.
        let kept = work.end_call(root, &outcome).await;
        match kept {
            Err(error) if error.is::<Lost>() => {}
            kept => {
                if let Err(error) = kept {
                    tracing::warn!(%root, "couldn't keep how a call ended: {error:#}");
                }
                self.tell(root, &outcome);
            }
        }
        self.running.send_modify(|running| *running -= 1);
    }

    fn tell(&self, root: RecordId, outcome: &CallOutcome) {
        lock(&self.state)
            .attached
            .retain(|client| client.send((root, outcome.clone())).is_ok());
    }

    /// Ends everything in the instance, once everything made in it is disposed
    /// and clients have been told how each call ended.
    async fn close(&self, reason: Closed) {
        if !self.suspended.load(Ordering::SeqCst) {
            tracing::info!(instance = %self.name, %reason, "closing an instance");
        }
        self.export.close().await;
        // One that starts from here on is refused.
        let _ = self.running.subscribe().wait_for(|n| *n == 0).await;
    }
}

pub(super) fn profiles(world: &ExportWorld) -> IndexMap<String, Profile> {
    let images = |name: &str| {
        let declared = world.capabilities().get(name);
        declared.is_some_and(|declared| declared.contains(&Capability::Image))
    };
    let own = |(id, schema): (&ivcore::NodeId, &ivcore::Schema)| (id.clone(), schema.clone());
    let patches = world.profiles().iter();
    patches
        .map(|(name, patch)| {
            let profile = Profile {
                hooks: patch.hooks().map(own).collect(),
                descriptions: world.descriptions(name),
                terminals: patch.terminals().map(own).collect(),
                images: images(name),
                continues: world.continues(name),
            };
            (name.clone(), profile)
        })
        .collect()
}

/// What a client may lend for each of the world's inputs.
pub(super) fn inputs(world: &ExportWorld) -> IndexMap<String, Input> {
    let profile = |spec: &ProfileSpec| InputProfile {
        interface: spec.interface.name.clone(),
        optional: spec.optional,
    };
    let inputs = world.lendable().into_iter();
    inputs
        .map(|(name, profiles)| {
            let input = Input {
                optional: world.is_optional(&name),
                profiles: profiles
                    .into_iter()
                    .map(|(name, spec)| (name, profile(spec)))
                    .collect(),
            };
            (name, input)
        })
        .collect()
}

impl Host {
    /// Starts serving a harness to whoever is connected to it.
    pub fn new(options: Options) -> Arc<Self> {
        let mut events = options.events.subscribe();
        let host = Arc::new(Self {
            options,
            held: Mutex::default(),
            poke: Arc::default(),
            loans: Arc::default(),
            pass: tokio::sync::Mutex::default(),
            stopping: AtomicBool::new(false),
            lost: watch::Sender::new(false),
        });
        let keeper = MadeFor(Arc::downgrade(&host));
        host.options.runtime.kept_by(Arc::new(keeper));
        // Notes conversations whether or not a client is attached.
        let noting = Arc::downgrade(&host);
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let Some(host) = noting.upgrade() else { break };
                        let hosted = event
                            .authority()
                            .instance
                            .and_then(|id| lock(&host.held).instances.get(&id).cloned());
                        if let Some(hosted) = hosted {
                            host.note(&hosted, &event).await;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "missed agent events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        tokio::spawn(Self::run(Arc::downgrade(&host), host.poke.clone()));
        tokio::spawn(Self::beat(Arc::downgrade(&host)));
        host
    }

    /// Does what there is to do, for as long as there's a host.
    async fn run(host: Weak<Self>, poke: Arc<Notify>) {
        let start = tokio::time::Instant::now();
        let mut claims = tokio::time::interval_at(start + BEAT, BEAT);
        claims.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut failing = false;
        loop {
            let claim = tokio::select! {
                _ = claims.tick() => true,
                _ = ticks.tick() => false,
                () = poke.notified() => false,
            };
            let Some(host) = host.upgrade() else { return };
            let done = if claim {
                host.resume().await.map(drop)
            } else {
                host.work().await
            };
            match done {
                Ok(()) => failing = false,
                Err(error) if error.is::<Lost>() => {
                    host.lose();
                    return;
                }
                // Said once, however long it goes on.
                Err(error) if !failing => {
                    tracing::warn!("couldn't reach the instances' store: {error:#}");
                    failing = true;
                }
                Err(_) => {}
            }
        }
    }

    /// Returns what there is to lend of the runner's own instance `name`.
    pub fn offer(&self, name: &str) -> Option<Lent> {
        self.options.runtime.world(Side::Runner)?.offer(name)
    }

    /// Waits until other servers have taken this one's place, after which it's
    /// of no more use.
    pub async fn lost(&self) {
        // It's never dropped before the host is.
        let _ = self.lost.subscribe().wait_for(|lost| *lost).await;
    }

    /// Says it's running, for as long as there's a host. It does this apart
    /// from its work, which may take longer than the others would wait.
    async fn beat(host: Weak<Self>) {
        loop {
            tokio::time::sleep(BEAT).await;
            let Some(host) = host.upgrade() else { return };
            match host.options.work.beat().await {
                Err(error) if error.is::<Lost>() => return host.lose(),
                Err(error) => tracing::warn!("couldn't say it's running: {error:#}"),
                Ok(()) => {}
            }
        }
    }

    /// Stops what it runs, as others have taken its place.
    fn lose(&self) {
        if !self.stopping.swap(true, Ordering::SeqCst) {
            tracing::error!("{Lost}");
            self.suspend();
        }
        self.lost.send_replace(true);
    }

    /// Does what clients have asked of the instances this harness runs.
    async fn work(self: &Arc<Self>) -> anyhow::Result<()> {
        let _pass = self.pass.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Due {
            closing,
            calls,
            said,
            followed,
        } = self.options.work.due().await?;
        for (name, reason) in closing {
            if let Some(hosted) = self.named(&name) {
                let host = self.clone();
                tokio::spawn(async move { host.close(hosted.id(), reason).await });
            }
        }
        for (name, root, cancelled) in calls {
            let Some(hosted) = self.named(&name) else {
                continue;
            };
            if !lock(&hosted.state).seen.contains(&root) {
                self.take_up(&hosted, root).await?;
            } else if cancelled {
                self.options.harness.cancel(root);
            }
        }
        for said in said {
            let Some(hosted) = self.named(&said.instance) else {
                continue;
            };
            // Until its agent is listening, it waits in the store.
            if let Some(inbox) = hosted.inbox(said.root)
                && lock(&hosted.state).said.insert(said.id)
            {
                inbox.say(said.text, Some(said.id));
            }
        }
        self.publish(followed);
        Ok(())
    }

    /// Publishes the instances in `followed`, and no others.
    fn publish(self: &Arc<Self>, followed: Vec<(InstanceRef, DateTime<Utc>)>) {
        let followed: HashMap<_, _> = followed.into_iter().collect();
        let hosted: Vec<_> = lock(&self.held).instances.values().cloned().collect();
        for hosted in hosted {
            let since = followed.get(&hosted.name).copied();
            let mut state = lock(&hosted.state);
            if state.publishing.as_ref().map(|(since, _)| *since) == since {
                continue;
            }
            if let Some((_, publishing)) = state.publishing.take() {
                publishing.abort();
            }
            drop(state);
            let Some(since) = since else { continue };
            // As a client that starts again, so it's told what's running.
            let (sender, mut receiver) = mpsc::channel(QUEUE);
            let notices = Notices::of(self, hosted.clone());
            tokio::spawn(notices.run(self.clone(), sender));
            let (work, name) = (self.options.work.clone(), hosted.name.clone());
            let publishing = tokio::spawn(async move {
                // Whoever follows it may have missed something before this.
                let missed = Notice::Missed {
                    instance: name.clone(),
                };
                let mut batch = vec![notification(&missed)];
                loop {
                    if let Err(error) = work.publish(&name, batch).await {
                        tracing::warn!(instance = %name, "couldn't publish: {error:#}");
                    }
                    let Some(notice) = receiver.recv().await else {
                        break;
                    };
                    batch = vec![notice];
                    tokio::time::sleep(FOLLOW).await;
                    while let Ok(notice) = receiver.try_recv() {
                        batch.push(notice);
                    }
                }
            });
            lock(&hosted.state).publishing = Some((since, publishing.abort_handle()));
        }
    }

    /// Notes `event`, one of `hosted`'s own.
    async fn note(&self, hosted: &Hosted, event: &AgentEvent) {
        if let Some(conversation) = hosted.note(event) {
            let work = &self.options.work;
            if let Err(error) = work.keep_conversation(&hosted.name, conversation).await {
                tracing::warn!(%conversation, "couldn't keep whose a conversation is: {error:#}");
            }
        }
    }

    pub(super) fn named(&self, name: &InstanceRef) -> Option<Arc<Hosted>> {
        lock(&self.held).named(name).cloned()
    }

    /// Returns `session`'s id as an MCP client of `owner`'s is given it.
    pub(super) async fn sign(
        &self,
        session: SessionId,
        owner: &Principal,
    ) -> anyhow::Result<String> {
        let key = self.options.store.session_key().await?;
        Ok(key.sign(session, owner))
    }

    /// Returns `owner`'s session that `signed` names, if there is one.
    pub(super) async fn session(
        &self,
        signed: &str,
        owner: &Principal,
    ) -> anyhow::Result<Option<Session>> {
        let store = &self.options.store;
        let session = match store.session_key().await?.verify(signed, owner) {
            Some(id) => store.session(id).await?,
            None => None,
        };
        Ok(session.filter(|session| session.owner == *owner))
    }

    /// Returns the session `signed` names, for `owner` to continue with another
    /// call to `profile`, or why it can't.
    pub(super) async fn continued(
        &self,
        signed: &str,
        owner: &Principal,
        profile: &str,
    ) -> anyhow::Result<SessionId> {
        let session = self.session(signed, owner).await?;
        let session = session
            .filter(|session| session.agent == profile)
            .with_context(|| format!("`{profile}` has no session `{signed}`"))?;
        // Its conversation is taken, so another call would start a new one.
        let running = self.options.work.answering(session.id).await?;
        anyhow::ensure!(!running, "session `{signed}` is still answering a call");
        Ok(session.id)
    }

    /// Closes instance `id`, unless something else is already.
    async fn close(&self, id: InstanceId, reason: Closed) {
        let hosted = {
            let mut held = lock(&self.held);
            let hosted = held.instances.shift_remove(&id);
            if let Some(hosted) = &hosted {
                held.closing.insert(hosted.name.clone());
            }
            hosted
        };
        let Some(hosted) = hosted else { return };
        hosted.close(reason).await;
        if !hosted.suspended.load(Ordering::SeqCst) {
            // So nothing is stored of it once it's forgotten.
            self.options.harness.flush().await;
            if let Err(error) = self.options.work.forget(&hosted.name).await {
                tracing::warn!(instance = %hosted.name, "couldn't forget an instance: {error:#}");
            }
            hosted.closed.send_replace(Some(reason));
        }
        lock(&self.held).closing.remove(&hosted.name);
    }

    /// Claims the instances that no server runs and that fall to this one, and
    /// goes on with the calls that were running in them. Clients use the same
    /// names for them. A call that can't go on ends, saying why.
    ///
    /// It's done now and then anyway. Calling it first says what the last
    /// server left.
    pub async fn resume(self: &Arc<Self>) -> anyhow::Result<Resumed> {
        let _pass = self.pass.lock().await;
        let mut resumed = Resumed::default();
        if self.stopping.load(Ordering::SeqCst) {
            return Ok(resumed);
        }
        let work = &self.options.work;
        for kept in work.claim().await? {
            let name = &kept.instance;
            {
                let held = lock(&self.held);
                if held.closing.contains(name) || held.named(name).is_some() {
                    continue;
                }
            }
            if kept.closing.is_some() {
                // Another server was closing it.
                work.forget(name).await?;
                continue;
            }
            let gone = work.made(name).await?;
            let made = !gone.is_empty();
            // What was waiting for an answer is gone with its server.
            work.withdraw_all(name).await?;
            let borrowed = self.borrow(name, &work.loans(name).await?);
            let hosted = self.host(name.clone(), kept.owner.clone(), borrowed, gone)?;
            tracing::info!(instance = %name, "took over an instance");
            resumed.instances += 1;
            for call in work.calls(name).await? {
                if call.outcome.is_some() {
                    continue;
                }
                match self.take_up(&hosted, call.root).await? {
                    TakenUp::Resumed => resumed.calls += 1,
                    TakenUp::Failed => resumed.failed += 1,
                    TakenUp::Other => {}
                }
            }
            // Only now, so stopping before this fails those calls again.
            if made {
                work.forget_all_made(name).await?;
            }
        }
        Ok(resumed)
    }

    /// Starts call `root` in `hosted`, or goes on with it if another harness
    /// did.
    async fn take_up(&self, hosted: &Arc<Hosted>, root: RecordId) -> anyhow::Result<TakenUp> {
        let work = &self.options.work;
        let Some(left) = work.call(root).await? else {
            return Ok(TakenUp::Other);
        };
        lock(&hosted.state).seen.insert(root);
        let LeftCall {
            asked,
            cancelled,
            records,
        } = left;
        if asked.info.outcome.is_some() {
            return Ok(TakenUp::Other);
        }
        let started = records.is_some();
        // Counted first, so closing the instance waits for it if it starts.
        hosted.running.send_modify(|running| *running += 1);
        let call = match records {
            _ if cancelled => None,
            Some(records) => Some(Self::go_on(hosted, &asked.info, records)),
            None => Some(Self::start(hosted, asked)),
        };
        let outcome = match call {
            Some(Ok(call)) => {
                // The instance's, not a connection's, which it may outlive.
                let (hosted, work) = (hosted.clone(), work.clone());
                tokio::spawn(async move {
                    let outcome = call.outcome().await;
                    hosted.end(&*work, root, outcome).await;
                });
                return Ok(match started {
                    true => TakenUp::Resumed,
                    false => TakenUp::Other,
                });
            }
            Some(Err(error)) => {
                tracing::warn!(%root, "couldn't take up a call: {error:#}");
                let (action, why) = match started {
                    true => (
                        "restart",
                        "its server is gone, and the call can't go on on another",
                    ),
                    false => ("start", "the call couldn't start"),
                };
                CallOutcome::Failed {
                    action: action.to_owned(),
                    error: format!("{why}: {error:#}"),
                }
            }
            None => CallOutcome::Cancelled,
        };
        let abandoned = work.abandon_call(root, &outcome).await;
        hosted.running.send_modify(|running| *running -= 1);
        abandoned?;
        hosted.tell(root, &outcome);
        Ok(match outcome {
            CallOutcome::Cancelled => TakenUp::Other,
            _ => TakenUp::Failed,
        })
    }

    fn start(hosted: &Hosted, asked: AskedCall) -> anyhow::Result<ExportCall> {
        let AskedCall {
            info,
            hook,
            input,
            caller,
            actor,
        } = asked;
        let callee = hosted.callee(info.side).context(NO_PATCHES)?;
        let options = CallOptions {
            session: info.session,
            caller,
            authority: Authority {
                owner: hosted.export.owner().clone(),
                actor,
                instance: Some(hosted.id()),
            },
        };
        Ok(callee.call_as(info.root, &info.profile, hook, input, options)?)
    }

    fn go_on(
        hosted: &Hosted,
        info: &CallInfo,
        records: Vec<StoredRecord>,
    ) -> anyhow::Result<ExportCall> {
        // It would find an empty one in its place.
        anyhow::ensure!(
            hosted.gone.is_empty(),
            "it may have been using {}, which ended with that server",
            hosted
                .gone
                .iter()
                .map(|name| format!("instance `{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let callee = hosted.callee(info.side).context(NO_PATCHES)?;
        let actor = records.iter().find_map(|record| record.actor.clone());
        Ok(callee.resume(&info.profile, records, actor.unwrap_or_default())?)
    }

    /// Closes what the last server here left, rather than going on with it,
    /// returning how many instances there were.
    pub async fn discard(&self) -> anyhow::Result<usize> {
        self.options.work.discard().await
    }

    /// Stops what runs in the instances, leaving it as it is for the next
    /// harness.
    fn suspend(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        for hosted in lock(&self.held).instances.values() {
            if hosted.suspended.swap(true, Ordering::SeqCst) {
                continue;
            }
            tracing::info!(instance = %hosted.name, "leaving an instance to another server");
            for root in &lock(&hosted.state).seen {
                self.options.harness.suspend(*root);
            }
        }
    }

    /// Stops running every instance, leaving them to the other servers, or to
    /// the next one. If the store doesn't outlast this one, it closes them.
    ///
    /// Waits until everything made in them is disposed, and saves what's left
    /// to save. Cleaning up may call patches (a lifecycle's `dispose`), so it
    /// waits no longer than `patience`, returning whether that was enough.
    pub async fn shutdown(&self, patience: Duration) -> bool {
        self.stopping.store(true, Ordering::SeqCst);
        // What it's doing now is the last.
        drop(self.pass.lock().await);
        let work = &self.options.work;
        if work.outlasts() {
            self.suspend();
        }
        let closing = async {
            let ids: Vec<InstanceId> = lock(&self.held).instances.keys().copied().collect();
            let closing = ids.into_iter().map(|id| self.close(id, Closed::Shutdown));
            futures::future::join_all(closing).await;
            // Including those already closing.
            self.options.runtime.close().await;
        };
        let clean = tokio::time::timeout(patience, closing).await.is_ok();
        self.options.harness.flush().await;
        // Last, as nothing can be stored after it.
        if let Err(error) = work.leave().await {
            tracing::warn!("couldn't leave instances to another server: {error:#}");
        }
        clean
    }

    /// Makes an instance for `owner`'s client, which is to last as long as
    /// `holder` if that's its `lifetime`. They lend it `loans`.
    pub(super) async fn create(
        &self,
        owner: Principal,
        lifetime: Lifetime,
        single: bool,
        holder: Uuid,
        loans: &[KeptLoan],
    ) -> Result<KeptInstance, RpcError> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err(invalid(STOPPING));
        }
        let limit = self.options.limit;
        let limit = match lifetime {
            Lifetime::Connection => None,
            Lifetime::Detached { seconds } => {
                Some(seconds.map_or(limit, |asked| Duration::from_secs(asked).min(limit)))
            }
        };
        let limit = limit.map(chrono::TimeDelta::from_std).transpose();
        // As exact as Postgres keeps it, so every server says the same.
        let created_at = Utc::now().trunc_subsecs(6);
        let expires_at = limit.map_err(failed)?.map(|limit| created_at + limit);
        let name = InstanceRef::from(InstanceId::generate());
        let borrowed = self.borrow(&name, loans);
        let hosted = self.host(name, owner, borrowed, Vec::new());
        let hosted = hosted.map_err(failed)?;
        let kept = KeptInstance {
            instance: hosted.name.clone(),
            owner: hosted.export.owner().clone(),
            created_at,
            expires_at,
            single,
            running: 0,
            closing: None,
        };
        if let Err(error) = self.options.work.keep(&kept, holder, loans).await {
            self.close(hosted.id(), Closed::Asked).await;
            return Err(failed(error.context("keeping the instance")));
        }
        tracing::info!(instance = %hosted.name, owner = %hosted.export.owner(), ?lifetime, "made an instance");
        Ok(kept)
    }

    /// Runs instance `name` for `owner`, who lends it what's `borrowed`: a new
    /// one, or one that another harness ran, whose calls had made what's `gone`.
    fn host(
        &self,
        name: InstanceRef,
        owner: Principal,
        borrowed: IndexMap<String, Arc<Mint>>,
        gone: Vec<String>,
    ) -> anyhow::Result<Arc<Hosted>> {
        let Options {
            runtime, harness, ..
        } = &self.options;
        let export = runtime.instantiate_lent(harness, owner, borrowed)?;
        let hosted = Arc::new(Hosted {
            name,
            suspended: AtomicBool::new(false),
            export,
            closed: watch::Sender::new(None),
            running: watch::Sender::new(0),
            gone,
            state: Mutex::default(),
        });
        let mut held = lock(&self.held);
        held.instances.insert(hosted.id(), hosted.clone());
        Ok(hosted)
    }
}

pub(super) const NO_PATCHES: &str = "the runner declares no patches";

pub(super) const STOPPING: &str = "the harness is shutting down";

/// What became of a call a host took up.
enum TakenUp {
    /// It goes on from where another harness left it.
    Resumed,
    /// It couldn't.
    Failed,
    /// It's new, or was over.
    Other,
}

/// What a harness went on with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resumed {
    pub instances: usize,
    pub calls: usize,
    /// Calls that couldn't go on.
    pub failed: usize,
}

/// Keeps which instances were made for the ones a host runs.
struct MadeFor(Weak<Host>);

impl MadeFor {
    /// Returns the instance `within`, unless it's been left to the next harness.
    fn kept(&self, within: InstanceId) -> Option<(Arc<Host>, Arc<Hosted>)> {
        let host = self.0.upgrade()?;
        let hosted = lock(&host.held).instances.get(&within).cloned()?;
        let suspended = hosted.suspended.load(Ordering::SeqCst);
        (!suspended).then_some((host, hosted))
    }
}

#[async_trait]
impl Keeper for MadeFor {
    async fn made(&self, within: InstanceId, id: InstanceId, name: &str) -> anyhow::Result<()> {
        match self.kept(within) {
            Some((host, hosted)) => host.options.work.keep_made(&hosted.name, id, name).await,
            None => Ok(()),
        }
    }

    async fn disposed(&self, within: InstanceId, id: InstanceId) {
        if let Some((host, _)) = self.kept(within)
            && let Err(error) = host.options.work.forget_made(id).await
        {
            tracing::warn!(%id, "couldn't forget a disposed instance: {error:#}");
        }
    }
}

// MARK: Notices

/// What a client hears of an instance it's attached to.
enum Attachment {
    Here(Notices),
    Elsewhere(Following),
}

impl Host {
    /// Starts listening to an instance, and returns what tells a client of
    /// everything that happens in it from now on, with its calls so far.
    pub(super) async fn listen(
        self: &Arc<Self>,
        instance: &InstanceRef,
    ) -> anyhow::Result<(
        impl Future<Output = ()> + Send + use<>,
        mpsc::Receiver<Value>,
        Vec<CallInfo>,
    )> {
        let work = &self.options.work;
        // Subscribed first, so nothing falls between them and the calls.
        let mut attachment = match self.named(instance) {
            Some(hosted) => Attachment::Here(Notices::of(self, hosted)),
            None => Attachment::Elsewhere(Following {
                after: work.follow(instance, true).await?,
                instance: instance.clone(),
                told: HashSet::new(),
            }),
        };
        let calls = work.calls(instance).await?;
        let ended = calls.iter().filter(|call| call.outcome.is_some());
        let told = match &mut attachment {
            Attachment::Here(notices) => &mut notices.told,
            Attachment::Elsewhere(following) => &mut following.told,
        };
        told.extend(ended.map(|call| call.root));
        let (sender, receiver) = mpsc::channel(QUEUE);
        let host = self.clone();
        let telling = async move {
            match attachment {
                Attachment::Here(notices) => notices.run(host, sender).await,
                Attachment::Elsewhere(following) => following.run(host, sender).await,
            }
        };
        Ok((telling, receiver, calls))
    }
}

/// Tells one client what happens in an instance this harness runs.
struct Notices {
    hosted: Arc<Hosted>,
    events: broadcast::Receiver<AgentEvent>,
    ended: mpsc::UnboundedReceiver<(RecordId, CallOutcome)>,
    tree: watch::Receiver<ivcore::TreeSnapshot>,
    closed: watch::Receiver<Option<Closed>>,
    /// The calls the client knows have ended.
    told: HashSet<RecordId>,
}

impl Notices {
    /// Starts listening to `hosted`.
    fn of(host: &Host, hosted: Arc<Hosted>) -> Self {
        let events = host.options.events.subscribe();
        let (sender, ended) = mpsc::unbounded_channel();
        lock(&hosted.state).attached.push(sender);
        Self {
            closed: hosted.closed.subscribe(),
            tree: host.options.harness.tree(),
            hosted,
            events,
            ended,
            told: HashSet::new(),
        }
    }

    /// Sends notices until the instance closes or the client hangs up. A slow
    /// client holds up only itself: it misses messages, and trees in between.
    async fn run(self, host: Arc<Host>, sender: mpsc::Sender<Value>) {
        let Self {
            hosted,
            mut events,
            mut ended,
            mut tree,
            mut closed,
            mut told,
        } = self;
        let id = hosted.id();
        let instance = hosted.name.clone();
        let mut last = None;
        tree.mark_changed();
        loop {
            // In this order, a call's messages come before its end, and
            // everything before the instance's.
            let notice = tokio::select! {
                biased;
                () = sender.closed() => break,
                event = events.recv() => match event {
                    Ok(event) if event.authority().instance == Some(id) => {
                        // It may ask about the event before the host's own
                        // task has noted it.
                        host.note(&hosted, &event).await;
                        message(&instance, event)
                    }
                    Ok(_) => None,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        Some(Notice::Missed { instance: instance.clone() })
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                Some((root, outcome)) = ended.recv() => {
                    told.insert(root).then(|| Notice::Ended {
                        instance: instance.clone(),
                        root,
                        outcome,
                    })
                }
                Ok(()) = tree.changed() => {
                    let now = tree.borrow_and_update().of(id);
                    // Something elsewhere changed.
                    if last.as_ref() == Some(&now) {
                        None
                    } else {
                        last = Some(now.clone());
                        Some(Notice::tree(instance.clone(), now))
                    }
                }
                Some(reason) = closing(&mut closed) => {
                    let notice = Notice::Closed { instance, reason };
                    let _ = sender.send(notification(&notice)).await;
                    break;
                }
            };
            if let Some(notice) = notice
                && sender.send(notification(&notice)).await.is_err()
            {
                break;
            }
        }
    }
}

/// Tells one client what happens in an instance another server runs, or none
/// does yet, from what that publishes.
struct Following {
    instance: InstanceRef,
    /// Where what's next starts.
    after: i64,
    /// The calls the client knows have ended.
    told: HashSet<RecordId>,
}

impl Following {
    /// Sends notices until the instance closes or the client hangs up. If it
    /// comes to be run here, they come straight from it.
    async fn run(mut self, host: Arc<Host>, sender: mpsc::Sender<Value>) {
        let work = &host.options.work;
        let mut asked = Instant::now();
        let mut gone: Option<Instant> = None;
        while !sender.is_closed() {
            if let Some(hosted) = host.named(&self.instance) {
                let mut notices = Notices::of(&host, hosted);
                if self.catch_up(&**work, &sender).await.is_err() {
                    // It's tried again.
                    tokio::time::sleep(FOLLOW).await;
                    continue;
                }
                notices.told = self.told;
                return notices.run(host.clone(), sender).await;
            }
            if asked.elapsed() > FOLLOWING / 3 {
                asked = Instant::now();
                if let Err(error) = work.follow(&self.instance, false).await {
                    tracing::debug!("couldn't follow an instance: {error:#}");
                }
            }
            // One that can't be read is there the next time.
            let published = work.published(&self.instance, self.after).await;
            let published = published.unwrap_or_default();
            for (at, notice) in published.notices {
                let of = notice["params"]["root"].as_str();
                let root = of.and_then(|root| root.parse::<RecordId>().ok());
                let method = notice["method"].as_str().unwrap_or_default().to_owned();
                match method.as_str() {
                    "iv/missed" if self.catch_up(&**work, &sender).await.is_err() => break,
                    // Which that has said.
                    "iv/missed" => {}
                    "iv/ended" if root.is_some_and(|root| !self.told.insert(root)) => {}
                    _ => {
                        if sender.send(notice).await.is_err() {
                            return;
                        }
                    }
                }
                self.after = at;
                if method == "iv/closed" {
                    return;
                }
            }
            if published.gone && gone.get_or_insert_with(Instant::now).elapsed() > LAST {
                // Nobody was left to say why.
                let notice = Notice::Closed {
                    instance: self.instance,
                    reason: Closed::Asked,
                };
                let _ = sender.send(notification(&notice)).await;
                return;
            }
            tokio::time::sleep(FOLLOW).await;
        }
    }

    /// Tells the client that it may have missed messages, and of the calls that
    /// ended meanwhile.
    async fn catch_up(
        &mut self,
        work: &dyn WorkStore,
        sender: &mpsc::Sender<Value>,
    ) -> anyhow::Result<()> {
        let calls = work.calls(&self.instance).await?;
        let instance = || self.instance.clone();
        let missed = Notice::Missed {
            instance: instance(),
        };
        sender.send(notification(&missed)).await?;
        for CallInfo { root, outcome, .. } in calls {
            if let Some(outcome) = outcome
                && self.told.insert(root)
            {
                let notice = Notice::Ended {
                    instance: self.instance.clone(),
                    root,
                    outcome,
                };
                sender.send(notification(&notice)).await?;
            }
        }
        Ok(())
    }
}

/// Waits until an instance closes, and returns why.
async fn closing(closed: &mut watch::Receiver<Option<Closed>>) -> Option<Closed> {
    *closed.wait_for(Option::is_some).await.ok()?
}

/// What a client is told of `event`. An inbox is only the harness's.
fn message(instance: &InstanceRef, event: AgentEvent) -> Option<Notice> {
    let instance = instance.clone();
    match event {
        AgentEvent::Message {
            conversation,
            session,
            root,
            agent,
            message,
            ..
        } => Some(Notice::Message {
            instance,
            conversation,
            session,
            root,
            agent: agent.to_string(),
            message,
        }),
        AgentEvent::Delta {
            conversation,
            session,
            root,
            agent,
            at,
            delta: Delta { part, text },
            ..
        } => Some(Notice::Delta {
            instance,
            conversation,
            session,
            root,
            agent: agent.to_string(),
            part,
            at,
            text,
        }),
        AgentEvent::Status {
            conversation,
            root,
            status,
            ..
        } => Some(Notice::Status {
            instance,
            conversation,
            root,
            status,
        }),
        AgentEvent::Inbox { .. } => None,
    }
}
