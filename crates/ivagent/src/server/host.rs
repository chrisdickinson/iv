//! The harness's end: holds the export instances clients make, and answers
//! their requests.
//!
//! A connection's [`Identity`] is the server's word for who the client is.
//! A client can use the instances and sessions its owner has, and is told
//! that any other doesn't exist.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivcore::{
    Authority, CallOptions, CallOutcome, HARNESS, HarnessHandle, InstanceId, Principal, RecordId,
    SessionId, StoredRecord,
};
use ivllm::{ConversationId, Delta};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;

use crate::address::Side;
use crate::export::{ExportCall, ExportInstance, ExportWorld};
use crate::image::{Capability, Runtime};
use crate::inbox::Inbox;
use crate::mcp::RpcError;
use crate::mint::Keeper;
use crate::store::{AgentEvent, ConversationStore};
use crate::trigger::Trigger;

use super::Link;
use super::protocol::{
    AttachInstance, Attached, CallInfo, CancelCall, CloseInstance, Closed, CreateInstance,
    CreateSession, Hello, InstanceInfo, InstanceRef, Lifetime, ListInstances, ListSessions, Method,
    Notice, Profile, ReadConversation, ReadSession, ResumeInstance, SayToCall, StartCall, VERSION,
    Welcome,
};
use super::work::{KeptInstance, Left, WorkStore};

/// How many calls that ended an instance remembers, for clients that attach
/// later.
const ENDED: usize = 32;

/// Who a connection acts for, and who is connected.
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
    /// Where detached instances are kept for the harness after this one. With
    /// none, they close with it.
    pub work: Option<Arc<dyn WorkStore>>,
    /// How long an instance that lasts as long as a connection is kept after
    /// the connection drops, for its client to come back to.
    pub grace: Duration,
}

/// Tells a host's connections apart.
type ConnectionId = u64;

/// A harness, served to clients.
pub struct Host {
    options: Options,
    instances: Mutex<IndexMap<InstanceId, Arc<Hosted>>>,
    /// The next connection's id.
    next: AtomicU64,
}

/// An export instance a client made.
struct Hosted {
    export: Arc<ExportInstance>,
    /// What clients call it: its id, in the harness that made it.
    name: InstanceRef,
    /// Where it's kept, if it outlasts the harness.
    work: Option<Arc<dyn WorkStore>>,
    /// Whether the harness is stopping and leaves it to the next one. What
    /// happens to it from then on isn't kept.
    suspended: AtomicBool,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    /// Why it closed, once it has.
    closed: watch::Sender<Option<Closed>>,
    /// How many calls are running.
    running: watch::Sender<usize>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The connection it lasts as long as, unless it's detached. It changes
    /// only while the host's instances are locked.
    holder: Option<ConnectionId>,
    /// The calls clients made, oldest first.
    calls: IndexMap<RecordId, CallInfo>,
    /// Told how each call ends.
    attached: Vec<mpsc::UnboundedSender<(RecordId, CallOutcome)>>,
    /// The first conversation of each running Root Frame, which is its
    /// agent's own, hears what the user says.
    inboxes: HashMap<RecordId, Weak<Inbox>>,
    /// Every conversation that ran in the instance.
    conversations: HashSet<ConversationId>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A request's params aren't what its method takes, or name something the
/// client has no such thing as.
fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: -32602,
        message: message.into(),
    }
}

fn failed(error: impl Into<anyhow::Error>) -> RpcError {
    RpcError {
        code: -32603,
        message: format!("{:#}", error.into()),
    }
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

    fn info(&self) -> InstanceInfo {
        InstanceInfo {
            instance: self.name.clone(),
            created_at: self.created_at,
            expires_at: self.expires_at,
            running: *self.running.borrow(),
        }
    }

    /// Records what clients may later ask about in `event`, one of the
    /// instance's own.
    fn note(&self, event: &AgentEvent) {
        let mut state = lock(&self.state);
        match event {
            AgentEvent::Inbox {
                conversation,
                root,
                inbox,
                ..
            } => {
                state.conversations.insert(*conversation);
                state.inboxes.retain(|_, inbox| inbox.strong_count() > 0);
                let inbox = Arc::downgrade(inbox);
                state.inboxes.entry(*root).or_insert(inbox);
            }
            AgentEvent::Message { conversation, .. }
            | AgentEvent::Delta { conversation, .. }
            | AgentEvent::Status { conversation, .. } => {
                state.conversations.insert(*conversation);
            }
        }
    }

    /// Returns where it's kept, unless it's been left to the next harness.
    fn work(&self) -> Option<&Arc<dyn WorkStore>> {
        self.work
            .as_ref()
            .filter(|_| !self.suspended.load(Ordering::SeqCst))
    }

    /// Adds `call`, which is running, and what waits for its end.
    fn follow(self: &Arc<Self>, info: CallInfo, call: ExportCall) {
        let root = info.root;
        lock(&self.state).calls.insert(root, info);
        // The instance's, not the connection's, which it may outlive.
        let hosted = self.clone();
        tokio::spawn(async move { hosted.end(root, call.outcome().await).await });
    }

    /// Records how call `root` ended, and tells every client attached.
    async fn end(&self, root: RecordId, outcome: CallOutcome) {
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
        if let Some(work) = &self.work
            && let Err(error) = work.end_call(root, &outcome).await
        {
            tracing::warn!(%root, "couldn't keep how a call ended: {error:#}");
        }
        self.tell(root, outcome);
        self.running.send_modify(|running| *running -= 1);
    }

    fn tell(&self, root: RecordId, outcome: CallOutcome) {
        let mut state = lock(&self.state);
        if let Some(call) = state.calls.get_mut(&root) {
            call.outcome = Some(outcome.clone());
        }
        let ended = state.calls.values().filter(|c| c.outcome.is_some()).count();
        let mut excess = ended.saturating_sub(ENDED);
        state.calls.retain(|_, call| {
            let forget = excess > 0 && call.outcome.is_some();
            excess -= usize::from(forget);
            !forget
        });
        state
            .attached
            .retain(|client| client.send((root, outcome.clone())).is_ok());
    }

    /// Closes the instance, once everything made in it is disposed and clients
    /// have been told how each call ended.
    async fn close(&self, reason: Closed) {
        if !self.suspended.load(Ordering::SeqCst) {
            tracing::info!(instance = %self.name, %reason, "closing an instance");
        }
        self.export.close().await;
        // One that starts from here on is refused.
        let _ = self.running.subscribe().wait_for(|n| *n == 0).await;
        if !self.suspended.load(Ordering::SeqCst) {
            self.closed.send_replace(Some(reason));
        }
    }
}

fn profiles(world: &ExportWorld) -> IndexMap<String, Profile> {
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

impl Host {
    /// Starts serving a harness to whoever is connected to it.
    pub fn new(options: Options) -> Arc<Self> {
        let mut events = options.events.subscribe();
        let host = Arc::new(Self {
            options,
            instances: Mutex::default(),
            next: AtomicU64::default(),
        });
        if host.options.work.is_some() {
            let keeper = MadeFor(Arc::downgrade(&host));
            host.options.runtime.kept_by(Arc::new(keeper));
        }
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
                            .and_then(|id| lock(&host.instances).get(&id).cloned());
                        if let Some(hosted) = hosted {
                            hosted.note(&event);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "missed agent events");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        host
    }

    /// Answers a client's requests until it hangs up, then closes the
    /// instances that last as long as it. If the connection drops instead,
    /// they're kept for [`Options::grace`], in case the client comes back.
    pub async fn serve(self: Arc<Self>, identity: Identity, link: Link) {
        let Link {
            sender,
            mut receiver,
            dropped,
        } = link;
        let holder = self.next.fetch_add(1, Ordering::Relaxed);
        let mut connection = Connection {
            id: holder,
            host: self.clone(),
            identity,
            sender,
            greeted: false,
            holds: Vec::new(),
            tasks: JoinSet::new(),
        };
        while let Some(message) = receiver.recv().await {
            while connection.tasks.try_join_next().is_some() {}
            connection.receive(message).await;
        }
        let holds = std::mem::take(&mut connection.holds);
        // Ends its notices, and whatever was answering it.
        drop(connection);
        if holds.is_empty() {
            return;
        }
        if dropped.load(Ordering::Acquire) {
            tracing::info!(grace = ?self.options.grace, "a client's connection dropped");
            tokio::time::sleep(self.options.grace).await;
        }
        for id in holds {
            let hosted = {
                let mut instances = lock(&self.instances);
                // Unless the client took it back on another connection.
                let held = instances
                    .get(&id)
                    .is_some_and(|hosted| lock(&hosted.state).holder == Some(holder));
                held.then(|| instances.shift_remove(&id)).flatten()
            };
            if let Some(hosted) = hosted {
                hosted.close(Closed::Disconnected).await;
            }
        }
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

    /// Returns the session `signed` names, for `owner` to continue with another
    /// call to `profile`, or why it can't.
    pub(super) async fn continued(
        &self,
        signed: &str,
        owner: &Principal,
        profile: &str,
    ) -> anyhow::Result<SessionId> {
        let store = &self.options.store;
        let session = match store.session_key().await?.verify(signed, owner) {
            Some(id) => store.session(id).await?,
            None => None,
        };
        let session = session
            .filter(|session| session.owner == *owner && session.agent == profile)
            .with_context(|| format!("`{profile}` has no session `{signed}`"))?;
        // Its conversation is taken, so another call would start a new one.
        let running = lock(&self.instances).values().any(|hosted| {
            let state = lock(&hosted.state);
            let mut calls = state.calls.values();
            calls.any(|call| call.session == Some(session.id) && call.outcome.is_none())
        });
        anyhow::ensure!(!running, "session `{signed}` is still answering a call");
        Ok(session.id)
    }

    /// Closes instance `id`, unless something else is already.
    async fn close(&self, id: InstanceId, reason: Closed) {
        let hosted = lock(&self.instances).shift_remove(&id);
        if let Some(hosted) = hosted {
            // First, so the next harness doesn't go on with what's ending.
            if let Some(work) = hosted.work()
                && let Err(error) = work.forget_instance(&hosted.name).await
            {
                tracing::warn!(instance = %hosted.name, "couldn't forget an instance: {error:#}");
            }
            hosted.close(reason).await;
        }
    }

    /// Goes on with what the last harness left in the store: each detached
    /// instance until its time limit, and the calls running in it. Clients use
    /// the same names for them. A call that can't go on ends, saying why.
    ///
    /// Call it before serving clients.
    pub async fn resume(self: &Arc<Self>) -> anyhow::Result<Resumed> {
        let mut resumed = Resumed::default();
        let Some(work) = &self.options.work else {
            return Ok(resumed);
        };
        for left in work.left().await? {
            let expired = left.instance.expires_at <= Utc::now();
            if expired {
                self.drop_left(&**work, left).await?;
                continue;
            }
            let Left {
                instance,
                calls,
                made,
            } = left;
            let hosted = self.host(
                Some(&instance),
                instance.owner.clone(),
                Some(instance.expires_at),
            )?;
            resumed.instances += 1;
            for (mut info, records) in calls {
                if info.outcome.is_some() {
                    lock(&hosted.state).calls.insert(info.root, info);
                    continue;
                }
                match Self::go_on(&hosted, &info, records, &made) {
                    Ok(call) => {
                        tracing::info!(root = %info.root, profile = info.profile, "resumed a call");
                        resumed.calls += 1;
                        hosted.running.send_modify(|running| *running += 1);
                        hosted.follow(info, call);
                    }
                    Err(error) => {
                        tracing::warn!(root = %info.root, "couldn't resume a call: {error:#}");
                        resumed.failed += 1;
                        let outcome = CallOutcome::Failed {
                            action: "restart".to_owned(),
                            error: format!(
                                "the harness restarted, and the call can't go on: {error:#}"
                            ),
                        };
                        work.abandon_call(info.root, &outcome).await?;
                        info.outcome = Some(outcome);
                        lock(&hosted.state).calls.insert(info.root, info);
                    }
                }
            }
            // Only now, so stopping before this fails those calls again.
            work.forget_all_made(&instance.instance).await?;
        }
        Ok(resumed)
    }

    fn go_on(
        hosted: &Hosted,
        info: &CallInfo,
        records: Vec<StoredRecord>,
        made: &[String],
    ) -> anyhow::Result<ExportCall> {
        // It would find an empty one in its place.
        anyhow::ensure!(
            made.is_empty(),
            "it may have been using {}, which ended with the last one",
            made.iter()
                .map(|name| format!("instance `{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let callee = hosted
            .callee(info.side)
            .ok_or_else(|| anyhow::anyhow!("the runner no longer declares patches"))?;
        let actor = records.iter().find_map(|record| record.actor.clone());
        Ok(callee.resume(&info.profile, records, actor.unwrap_or_default())?)
    }

    /// Closes what the last harness left in the store, rather than going on
    /// with it, returning how many instances there were.
    pub async fn discard(&self) -> anyhow::Result<usize> {
        let Some(work) = &self.options.work else {
            return Ok(0);
        };
        let left = work.left().await?;
        let count = left.len();
        for left in left {
            self.drop_left(&**work, left).await?;
        }
        Ok(count)
    }

    async fn drop_left(&self, work: &dyn WorkStore, left: Left) -> anyhow::Result<()> {
        for (call, _) in &left.calls {
            if call.outcome.is_none() {
                work.abandon_call(call.root, &CallOutcome::Cancelled)
                    .await?;
            }
        }
        work.forget_instance(&left.instance.instance).await
    }

    /// Stops what runs in the detached instances that are kept, leaving it as
    /// it is for the next harness.
    fn suspend(&self) {
        for hosted in lock(&self.instances).values() {
            if hosted.work.is_none() || hosted.suspended.swap(true, Ordering::SeqCst) {
                continue;
            }
            tracing::info!(instance = %hosted.name, "leaving an instance to the next harness");
            for call in lock(&hosted.state).calls.values() {
                if call.outcome.is_none() {
                    self.options.harness.suspend(call.root);
                }
            }
        }
    }

    /// Closes every instance but the detached ones that are kept, which the next
    /// harness goes on with, waits until everything made in them all is
    /// disposed, and saves what's left to save. Cleaning up may call patches
    /// (a lifecycle's `dispose`), so it waits no longer than `patience`,
    /// returning whether that was enough.
    pub async fn shutdown(&self, patience: Duration) -> bool {
        self.suspend();
        let closing = async {
            let ids: Vec<InstanceId> = lock(&self.instances).keys().copied().collect();
            let closing = ids.into_iter().map(|id| self.close(id, Closed::Shutdown));
            futures::future::join_all(closing).await;
            // Including those already closing.
            self.options.runtime.close().await;
        };
        let clean = tokio::time::timeout(patience, closing).await.is_ok();
        self.options.harness.flush().await;
        clean
    }

    async fn create(
        self: &Arc<Self>,
        owner: Principal,
        lifetime: Lifetime,
    ) -> anyhow::Result<Arc<Hosted>> {
        let limit = &self.options.limit;
        let limit = match lifetime {
            Lifetime::Connection => None,
            Lifetime::Detached { seconds } => {
                Some(seconds.map_or(*limit, |asked| Duration::from_secs(asked).min(*limit)))
            }
        };
        let expires_at = limit
            .map(|limit| anyhow::Ok(Utc::now() + chrono::TimeDelta::from_std(limit)?))
            .transpose()?;
        let hosted = self.host(None, owner, expires_at)?;
        if let (Some(work), Some(expires_at)) = (hosted.work(), expires_at) {
            let kept = KeptInstance {
                instance: hosted.name.clone(),
                owner: hosted.export.owner().clone(),
                created_at: hosted.created_at,
                expires_at,
            };
            if let Err(error) = work.keep_instance(&kept).await {
                self.close(hosted.id(), Closed::Asked).await;
                return Err(error.context("keeping the instance"));
            }
        }
        tracing::info!(instance = %hosted.name, owner = %hosted.export.owner(), ?lifetime, "made an instance");
        Ok(hosted)
    }

    /// Holds a new instance until `expires_at`, if it's detached: in place of
    /// `kept`, if the last harness left that.
    fn host(
        self: &Arc<Self>,
        kept: Option<&KeptInstance>,
        owner: Principal,
        expires_at: Option<DateTime<Utc>>,
    ) -> anyhow::Result<Arc<Hosted>> {
        let Options {
            runtime,
            harness,
            work,
            ..
        } = &self.options;
        let export = runtime.instantiate_minting(harness, owner)?;
        let hosted = Arc::new(Hosted {
            name: kept.map_or_else(|| export.id().into(), |kept| kept.instance.clone()),
            work: work.clone().filter(|_| expires_at.is_some()),
            suspended: AtomicBool::new(false),
            export,
            created_at: kept.map_or_else(Utc::now, |kept| kept.created_at),
            expires_at,
            closed: watch::Sender::new(None),
            running: watch::Sender::new(0),
            state: Mutex::default(),
        });
        let id = hosted.id();
        if let Some(expires_at) = expires_at {
            let limit = (expires_at - Utc::now()).to_std().unwrap_or_default();
            let mut closed = hosted.closed.subscribe();
            let host = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::select! {
                    () = tokio::time::sleep(limit) => {
                        if let Some(host) = host.upgrade() {
                            host.close(id, Closed::Expired).await;
                        }
                    }
                    // Closed first.
                    _ = closed.changed() => {}
                }
            });
        }
        lock(&self.instances).insert(id, hosted.clone());
        Ok(hosted)
    }
}

/// What a harness went on with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resumed {
    pub instances: usize,
    pub calls: usize,
    /// Calls that couldn't go on.
    pub failed: usize,
}

/// Keeps which instances were made for the ones a host keeps.
struct MadeFor(Weak<Host>);

impl MadeFor {
    /// Returns the instance `within`, and where it's kept, if it is.
    fn kept(&self, within: InstanceId) -> Option<(Arc<Hosted>, Arc<dyn WorkStore>)> {
        let hosted = lock(&self.0.upgrade()?.instances).get(&within).cloned()?;
        let work = hosted.work()?.clone();
        Some((hosted, work))
    }
}

#[async_trait]
impl Keeper for MadeFor {
    async fn made(&self, within: InstanceId, id: InstanceId, name: &str) -> anyhow::Result<()> {
        match self.kept(within) {
            Some((hosted, work)) => work.keep_made(&hosted.name, id, name).await,
            None => Ok(()),
        }
    }

    async fn disposed(&self, within: InstanceId, id: InstanceId) {
        if let Some((_, work)) = self.kept(within)
            && let Err(error) = work.forget_made(id).await
        {
            tracing::warn!(%id, "couldn't forget a disposed instance: {error:#}");
        }
    }
}

/// A client's connection.
struct Connection {
    id: ConnectionId,
    host: Arc<Host>,
    identity: Identity,
    sender: mpsc::Sender<Value>,
    greeted: bool,
    /// The instances that close when it does, unless another connection has
    /// taken them since.
    holds: Vec<InstanceId>,
    /// Sends notices, and answers what takes a while. Dropping it ends them.
    tasks: JoinSet<()>,
}

impl Connection {
    /// Handles a message. Requests are answered in order, except to close an
    /// instance, which can take a while. Whether the client is there to hear
    /// the answer is for the link to say.
    async fn receive(&mut self, mut message: Value) {
        let id = message.get_mut("id").map(Value::take);
        let method = message.get("method").and_then(Value::as_str);
        let (Some(id), Some(method)) = (id, method.map(str::to_owned)) else {
            tracing::debug!("ignoring a message that isn't a request");
            return;
        };
        let params = message
            .get_mut("params")
            .map(Value::take)
            .unwrap_or_else(|| json!({}));
        if method == CloseInstance::NAME && self.greeted {
            let closing = read::<CloseInstance>(params)
                .and_then(|params| self.hosted(&params.instance))
                .map(|hosted| hosted.id());
            match closing {
                Ok(instance) => {
                    let (host, sender) = (self.host.clone(), self.sender.clone());
                    // Not one of the connection's: closing goes on without it.
                    tokio::spawn(async move {
                        host.close(instance, Closed::Asked).await;
                        let _ = sender.send(response(id, Ok(Value::Null))).await;
                    });
                }
                Err(error) => {
                    let _ = self.sender.send(response(id, Err(error))).await;
                }
            }
            return;
        }
        // What an answer attaches the client to starts telling it of things
        // once it has the answer.
        let mut notices = None;
        let result = self.answer(&method, params, &mut notices).await;
        let _ = self.sender.send(response(id, result)).await;
        if let Some(notices) = notices {
            self.tasks.spawn(notices.run(self.sender.clone()));
        }
    }

    async fn answer(
        &mut self,
        method: &str,
        params: Value,
        notices: &mut Option<Notices>,
    ) -> Result<Value, RpcError> {
        if method == Hello::NAME {
            return reply::<Hello>(self.hello(read(params)?)?);
        }
        if !self.greeted {
            return Err(RpcError {
                code: -32600,
                message: format!("the first request must be `{}`", Hello::NAME),
            });
        }
        let host = self.host.clone();
        let store = &host.options.store;
        let owner = self.identity.owner.clone();
        match method {
            CreateInstance::NAME => {
                let CreateInstance { lifetime } = read(params)?;
                let hosted = host.create(owner, lifetime).await.map_err(failed)?;
                if lifetime == Lifetime::Connection {
                    lock(&hosted.state).holder = Some(self.id);
                    self.holds.push(hosted.id());
                }
                reply::<CreateInstance>(self.attach(hosted, notices))
            }
            AttachInstance::NAME => {
                let AttachInstance { instance } = read(params)?;
                let hosted = self.hosted(&instance)?;
                reply::<AttachInstance>(self.attach(hosted, notices))
            }
            ResumeInstance::NAME => {
                let ResumeInstance { instance } = read(params)?;
                let hosted = self.take(&instance)?;
                reply::<ResumeInstance>(self.attach(hosted, notices))
            }
            ListInstances::NAME => {
                let instances = lock(&host.instances);
                let own = instances.values().filter(|h| *h.export.owner() == owner);
                reply::<ListInstances>(own.map(|hosted| hosted.info()).collect())
            }
            StartCall::NAME => {
                let params: StartCall = read(params)?;
                let hosted = self.hosted(&params.instance)?;
                if let Some(session) = params.session {
                    self.check(session).await?;
                }
                reply::<StartCall>(self.call(&hosted, params).await?)
            }
            CancelCall::NAME => {
                let CancelCall { instance, root } = read(params)?;
                let hosted = self.hosted(&instance)?;
                if !lock(&hosted.state).calls.contains_key(&root) {
                    return Err(invalid(format!("no call `{root}`")));
                }
                host.options.harness.cancel(root);
                reply::<CancelCall>(())
            }
            SayToCall::NAME => {
                let SayToCall {
                    instance,
                    root,
                    text,
                } = read(params)?;
                let hosted = self.hosted(&instance)?;
                let inbox = lock(&hosted.state).inboxes.get(&root).cloned();
                let inbox = inbox.and_then(|inbox| inbox.upgrade());
                if let Some(inbox) = &inbox {
                    inbox.say(text);
                }
                reply::<SayToCall>(inbox.is_some())
            }
            CreateSession::NAME => {
                let CreateSession { profile, title } = read(params)?;
                let session = store.create_session(&owner, &profile, &title).await;
                reply::<CreateSession>(session.map_err(failed)?)
            }
            ListSessions::NAME => {
                reply::<ListSessions>(store.sessions(&owner).await.map_err(failed)?)
            }
            ReadSession::NAME => {
                let ReadSession { session } = read(params)?;
                self.check(session).await?;
                reply::<ReadSession>(store.transcript(session).await.map_err(failed)?)
            }
            ReadConversation::NAME => {
                let ReadConversation {
                    instance,
                    conversation,
                } = read(params)?;
                let hosted = self.hosted(&instance)?;
                if !lock(&hosted.state).conversations.contains(&conversation) {
                    return Err(invalid(format!("no conversation `{conversation}`")));
                }
                reply::<ReadConversation>(store.messages(conversation).await.map_err(failed)?)
            }
            _ => Err(RpcError {
                code: -32601,
                message: format!("`{method}` isn't supported"),
            }),
        }
    }

    fn hello(&mut self, hello: Hello) -> Result<Welcome, RpcError> {
        if hello.version != VERSION {
            return Err(invalid(format!(
                "the harness speaks version {VERSION} of its protocol, and the client {}",
                hello.version
            )));
        }
        self.greeted = true;
        let Identity { owner, actor } = &self.identity;
        tracing::debug!(client = hello.client, %owner, %actor, "a client connected");
        let Options {
            runtime, triggers, ..
        } = &self.host.options;
        let runner = runtime.world(Side::Runner);
        Ok(Welcome {
            version: VERSION,
            owner: owner.clone(),
            actor: actor.clone(),
            image: runtime.image,
            image_profiles: profiles(&runtime.exports),
            runner_profiles: runner.map(|runner| profiles(runner)).unwrap_or_default(),
            triggers: triggers.clone(),
        })
    }

    /// Returns the owner's instance `instance`.
    fn hosted(&self, instance: &InstanceRef) -> Result<Arc<Hosted>, RpcError> {
        self.find(&lock(&self.host.instances), instance)
    }

    /// Returns the owner's instance `instance`, which lasts as long as this
    /// connection from now on if it lasted as long as another.
    fn take(&mut self, instance: &InstanceRef) -> Result<Arc<Hosted>, RpcError> {
        // Locked throughout, so it isn't closed for want of the other.
        let instances = lock(&self.host.instances);
        let hosted = self.find(&instances, instance)?;
        if let Some(holder) = &mut lock(&hosted.state).holder {
            *holder = self.id;
            self.holds.push(hosted.id());
        }
        Ok(hosted)
    }

    fn find(
        &self,
        instances: &IndexMap<InstanceId, Arc<Hosted>>,
        instance: &InstanceRef,
    ) -> Result<Arc<Hosted>, RpcError> {
        instances
            .values()
            .find(|hosted| hosted.name == *instance)
            .cloned()
            .filter(|hosted| *hosted.export.owner() == self.identity.owner)
            .ok_or_else(|| invalid(format!("no instance `{instance}`")))
    }

    /// Fails unless `session` is the owner's.
    async fn check(&self, session: SessionId) -> Result<(), RpcError> {
        let found = self.host.options.store.session(session).await;
        match found.map_err(failed)? {
            Some(found) if found.owner == self.identity.owner => Ok(()),
            _ => Err(invalid(format!("no session `{session}`"))),
        }
    }

    /// Attaches the client to `hosted`, setting `notices` to what sends it
    /// everything that happens from now on.
    fn attach(&self, hosted: Arc<Hosted>, notices: &mut Option<Notices>) -> Attached {
        // Subscribed first, so nothing falls between them and the answer.
        let events = self.host.options.events.subscribe();
        let (sender, ended) = mpsc::unbounded_channel();
        let calls = {
            let mut state = lock(&hosted.state);
            state.attached.push(sender);
            state.calls.values().cloned().collect()
        };
        let info = hosted.info();
        *notices = Some(Notices {
            closed: hosted.closed.subscribe(),
            tree: self.host.options.harness.tree(),
            hosted,
            events,
            ended,
        });
        Attached { info, calls }
    }

    async fn call(&self, hosted: &Arc<Hosted>, params: StartCall) -> Result<RecordId, RpcError> {
        let StartCall {
            side,
            profile,
            hook,
            input,
            session,
            caller,
            ..
        } = params;
        if hosted.suspended.load(Ordering::SeqCst) {
            return Err(invalid("the harness is shutting down"));
        }
        let callee = hosted.callee(side);
        let callee = callee.ok_or_else(|| invalid("the runner declares no patches"))?;
        let options = CallOptions {
            session,
            caller,
            authority: Authority {
                owner: self.identity.owner.clone(),
                actor: self.identity.actor.clone(),
                instance: Some(hosted.id()),
            },
        };
        // Counted first, so closing the instance waits for it if it starts.
        hosted.running.send_modify(|running| *running += 1);
        let call = callee
            .call(&profile, hook, input, options)
            .map_err(|error| {
                hosted.running.send_modify(|running| *running -= 1);
                invalid(error.to_string())
            })?;
        let root = call.root();
        let info = CallInfo {
            root,
            side,
            profile,
            session,
            outcome: None,
        };
        // Before it's followed, so its end comes after it's kept. The call is
        // running, so it goes on even if it can't be.
        if let Some(work) = hosted.work()
            && let Err(error) = work.keep_call(&hosted.name, &info).await
        {
            tracing::warn!(%root, "a call wouldn't outlast the harness: {error:#}");
        }
        hosted.follow(info, call);
        Ok(root)
    }
}

/// Reads a request's params.
fn read<M: Method>(params: Value) -> Result<M, RpcError> {
    serde_json::from_value(params).map_err(|error| invalid(format!("`{}`: {error}", M::NAME)))
}

/// Writes a request's reply.
fn reply<M: Method>(reply: M::Reply) -> Result<Value, RpcError> {
    serde_json::to_value(reply).map_err(failed)
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(RpcError { code, message }) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    }
}

// MARK: Notices

/// Tells one client what happens in one instance.
struct Notices {
    hosted: Arc<Hosted>,
    events: broadcast::Receiver<AgentEvent>,
    ended: mpsc::UnboundedReceiver<(RecordId, CallOutcome)>,
    tree: watch::Receiver<ivcore::TreeSnapshot>,
    closed: watch::Receiver<Option<Closed>>,
}

impl Notices {
    /// Sends notices until the instance closes or the client hangs up. A slow
    /// client holds up only itself: it misses messages, and trees in between.
    async fn run(self, sender: mpsc::Sender<Value>) {
        let Self {
            hosted,
            mut events,
            mut ended,
            mut tree,
            mut closed,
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
                event = events.recv() => match event {
                    Ok(event) if event.authority().instance == Some(id) => {
                        // It may ask about the event before the host's own
                        // task has noted it.
                        hosted.note(&event);
                        message(&instance, event)
                    }
                    Ok(_) => None,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        Some(Notice::Missed { instance: instance.clone() })
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                Some((root, outcome)) = ended.recv() => Some(Notice::Ended {
                    instance: instance.clone(),
                    root,
                    outcome,
                }),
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

/// Waits until an instance closes, and returns why.
async fn closing(closed: &mut watch::Receiver<Option<Closed>>) -> Option<Closed> {
    *closed.wait_for(Option::is_some).await.ok()?
}

fn notification(notice: &impl Serialize) -> Value {
    let mut message = serde_json::to_value(notice).expect("notices are JSON");
    message["jsonrpc"] = json!("2.0");
    message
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
