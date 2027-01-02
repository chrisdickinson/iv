//! The image's exported world, which its consumers instantiate: the TUI,
//! `ivcli call`, and whatever else calls into the image from outside.
//!
//! A consumer instantiates the world without naming it; calls into an
//! [`ExportInstance`] run under a frame bound to it, which everything below
//! them inherits (patch tools, jobs, intercepts), so a script reaches the
//! instance it runs under as `iv:./<profile>`. Disposing the instance
//! cancels everything still running under it and refuses new calls.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use ivcore::{
    ActionContext, Authority, Call, CallOptions, CallOutcome, HarnessHandle, InstanceId, NodeId,
    Patch, Principal, RecordId, StoredRecord,
};
use serde_json::Value;

use crate::image::{Capability, InstanceOwner};
use crate::interface::ProfileSpec;
use crate::lend::{LendError, Lender, Lent};
use crate::mint::{Handle, Live, Mint, MintSpec, Mints, Slots};
use crate::tools::patch::{self, Agents, Frame, HeldFrame};

/// The image's exported world, linked: each profile's patch.
#[derive(Debug)]
pub struct ExportWorld {
    profiles: IndexMap<String, Arc<Patch>>,
    capabilities: IndexMap<String, IndexSet<Capability>>,
    descriptions: IndexMap<String, IndexMap<NodeId, String>>,
    continuing: IndexSet<String>,
    agents: Arc<Agents>,
    /// The runner's own patches, for the image the runner links. Each
    /// instance of this world gets an instance of them beside it.
    runner: Option<Arc<ExportWorld>>,
}

impl ExportWorld {
    pub(crate) fn new(
        profiles: IndexMap<String, Arc<Patch>>,
        capabilities: IndexMap<String, IndexSet<Capability>>,
        agents: Arc<Agents>,
        runner: Option<Arc<ExportWorld>>,
    ) -> Self {
        Self {
            profiles,
            capabilities,
            descriptions: IndexMap::new(),
            continuing: IndexSet::new(),
            agents,
            runner,
        }
    }

    /// Says what calling each hook of each profile does, for those that have
    /// something to say.
    pub(crate) fn describing(
        mut self,
        descriptions: IndexMap<String, IndexMap<NodeId, String>>,
    ) -> Self {
        self.descriptions = descriptions;
        self
    }

    /// Names the profiles whose conversations a session can continue.
    pub(crate) fn continuing(mut self, profiles: IndexSet<String>) -> Self {
        self.continuing = profiles;
        self
    }

    /// The runner's own patches, each a profile by its name, if it declares
    /// any.
    pub fn runner(&self) -> Option<&Arc<ExportWorld>> {
        self.runner.as_ref()
    }

    /// Each profile's patch, by profile name, in export order.
    pub fn profiles(&self) -> &IndexMap<String, Arc<Patch>> {
        &self.profiles
    }

    /// What every provider a profile's agents run on declares, by profile;
    /// empty for a patch without agents.
    pub fn capabilities(&self) -> &IndexMap<String, IndexSet<Capability>> {
        &self.capabilities
    }

    /// What calling each of `profile`'s hooks does, where the image says.
    pub fn descriptions(&self, profile: &str) -> IndexMap<NodeId, String> {
        self.descriptions.get(profile).cloned().unwrap_or_default()
    }

    /// Whether a session can continue `profile`'s conversations.
    pub fn continues(&self, profile: &str) -> bool {
        self.continuing.contains(profile)
    }

    /// Checks that `hook` of profile `profile`'s patch can be called with
    /// `input`.
    pub(crate) fn check(
        &self,
        profile: &str,
        hook: &NodeId,
        input: &Value,
    ) -> Result<(), ExportError> {
        let patch = self
            .profiles
            .get(profile)
            .ok_or_else(|| ExportError::UnknownProfile(profile.to_owned()))?;
        Ok(patch.check(hook, input)?)
    }

    pub(crate) fn agents(&self) -> &Arc<Agents> {
        &self.agents
    }

    /// The names of the instances whoever instantiates the world passes in,
    /// with each one's world.
    pub fn inputs(&self) -> Vec<(&str, &str)> {
        let Ok(minting) = self.agents.minting() else {
            return Vec::new();
        };
        minting
            .instances
            .iter()
            .filter(|(_, spec)| spec.owner == InstanceOwner::Input)
            .map(|(name, spec)| (name.as_str(), spec.world.as_str()))
            .collect()
    }

    /// Whether whoever instantiates the world may leave input `name` out.
    pub fn is_optional(&self, name: &str) -> bool {
        let minting = self.agents.minting();
        minting.is_ok_and(|m| m.instances.get(name).is_some_and(|spec| spec.optional))
    }

    /// Returns a new instance for input `name`, minted when first used, to
    /// pass to [`ExportWorld::instantiate`]; whoever holds it owns it.
    pub fn mint(&self, name: &str) -> anyhow::Result<Arc<Mint>> {
        Mint::unowned(self.agents.minting()?, name)
    }

    /// How long a call to input `name` waits for whoever lent it, if the image
    /// says.
    pub(crate) fn wait(&self, name: &str) -> Option<Duration> {
        self.agents.minting().ok()?.instances.get(name)?.wait
    }

    /// Returns what can be lent of each input, by profile, with whether the
    /// input can go without that. A module's can't be lent.
    pub(crate) fn lendable(&self) -> IndexMap<String, IndexMap<String, &ProfileSpec>> {
        let Ok(minting) = self.agents.minting() else {
            return IndexMap::new();
        };
        let inputs = minting.instances.iter();
        inputs
            .filter(|(_, spec)| spec.owner == InstanceOwner::Input && spec.module.is_none())
            .map(|(name, spec)| {
                let profiles = spec.lendable();
                let profiles = profiles.map(|(name, linked)| (name.clone(), linked.spec()));
                (name.clone(), profiles.collect())
            })
            .collect()
    }

    /// Returns what there is to lend of instance `name`, one of its own.
    pub(crate) fn offer(&self, name: &str) -> Option<Lent> {
        let spec = self.agents.minting().ok()?.instances.get(name)?;
        let own = spec.owner == InstanceOwner::Export && spec.module.is_none();
        own.then(|| Lent::of(spec.profiles.iter().map(|(name, p)| (name, &p.linked))))
    }

    /// Checks that `lent` has what input `name` needs.
    pub(crate) fn check_lent(&self, name: &str, lent: &Lent) -> Result<(), LendError> {
        let input = || name.to_owned();
        for (profile, linked) in self.borrowable(name)?.lendable() {
            if !lent.profiles.contains_key(profile) && !linked.spec().optional {
                return Err(LendError::MissingProfile {
                    input: input(),
                    profile: profile.clone(),
                });
            }
            lent.fits(profile, linked)
                .map_err(|mismatches| LendError::Unfit {
                    input: input(),
                    profile: profile.clone(),
                    mismatches,
                })?;
        }
        Ok(())
    }

    /// Returns input `name`, if it can be lent.
    fn borrowable(&self, name: &str) -> Result<&MintSpec, LendError> {
        let minting = self.agents.minting().ok();
        let spec = minting
            .and_then(|minting| minting.instances.get(name))
            .filter(|spec| spec.owner == InstanceOwner::Input)
            .ok_or_else(|| LendError::UnknownInput(name.to_owned()))?;
        match spec.module {
            Some(_) => Err(LendError::Module(name.to_owned())),
            None => Ok(spec),
        }
    }

    /// Returns a new instance for input `name`, whose tools `lender` runs: those
    /// that are `lent`. [`ExportWorld::check_lent`] says if that's all it needs.
    pub(crate) fn lend(
        &self,
        name: &str,
        lent: &Lent,
        lender: &Arc<dyn Lender>,
    ) -> Result<Arc<Mint>, LendError> {
        let spec = self.borrowable(name)?.lent(lent, lender);
        let unknown = |_| LendError::UnknownInput(name.to_owned());
        Ok(Mint::of(self.agents.minting().map_err(unknown)?, spec))
    }

    /// Whether it's the exported world of the image `agents` belong to.
    pub(crate) fn is_of(&self, agents: &Agents) -> bool {
        std::ptr::eq(&*self.agents, agents)
    }

    /// Waits until every instance is disposed, once its owner let go of it.
    pub(crate) async fn close(&self) {
        self.agents.close().await;
    }

    /// Mints an instance of the world, as an importer's instance of it,
    /// passing it `inputs`, which the image's build checked. `importer` is
    /// the export instance it's made in. The runner's own patches get an
    /// instance made in this one.
    pub(crate) fn instantiate_passing(
        self: &Arc<Self>,
        id: InstanceId,
        harness: &HarnessHandle,
        inputs: Slots,
        importer: Option<Weak<ExportInstance>>,
        within: Within,
    ) -> Arc<ExportInstance> {
        Arc::new_cyclic(|this| {
            let live = Live::default();
            let mints = self.agents.minting().ok().map(|minting| {
                let home = Some(this.clone());
                Mints::new(minting.clone(), home, Slots::new(), live.clone())
            });
            let runner = self.runner.as_ref().map(|runner| {
                let importer = Some(this.clone());
                let id = InstanceId::generate();
                runner.instantiate_passing(id, harness, Slots::new(), importer, within.clone())
            });
            ExportInstance {
                id,
                world: self.clone(),
                harness: harness.clone(),
                mints: Mutex::new(mints),
                live,
                inputs: Mutex::new(inputs),
                importer,
                within,
                runner: Mutex::new(runner),
                state: Mutex::default(),
            }
        })
    }

    /// Mints an instance of the world for `owner`, whose calls `harness` runs,
    /// passing it `inputs`: an instance for each of its inputs, by name, but
    /// for optional ones it's to go without.
    /// Instances of the world share only what's passed to both.
    pub fn instantiate(
        self: &Arc<Self>,
        harness: &HarnessHandle,
        owner: Principal,
        inputs: IndexMap<String, Arc<Mint>>,
    ) -> Result<Arc<ExportInstance>, ExportError> {
        let expected = self.inputs();
        for (name, world) in &expected {
            match inputs.get(*name) {
                None if self.is_optional(name) => {}
                None => return Err(ExportError::MissingInput((*name).to_owned())),
                Some(mint) if mint.world() != *world => {
                    return Err(ExportError::InputWorld {
                        input: (*name).to_owned(),
                        world: (*world).to_owned(),
                        passed: mint.world().to_owned(),
                    });
                }
                Some(_) => {}
            }
        }
        if let Some(name) = inputs
            .keys()
            .find(|name| !expected.iter().any(|(n, _)| n == name))
        {
            return Err(ExportError::UnknownInput(name.clone()));
        }
        let inputs = inputs
            .into_iter()
            .map(|(name, mint)| (name, mint.into()))
            .collect();
        let id = InstanceId::generate();
        let within = Within {
            owner,
            instance: Some(id),
        };
        let instance = self.instantiate_passing(id, harness, inputs, None, within);
        tracing::debug!(instance = %instance.id, "instantiated the exported world");
        Ok(instance)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("the image exports no profile `{0}`")]
    UnknownProfile(String),
    #[error("export instance {0} is disposed")]
    Disposed(InstanceId),
    #[error(transparent)]
    Call(#[from] ivcore::CallError),
    #[error(transparent)]
    Resume(#[from] ivcore::ResumeError),
    #[error("binding the profile's instances: {0:#}")]
    Slots(anyhow::Error),
    #[error("the image takes input `{0}`, but it wasn't passed")]
    MissingInput(String),
    #[error("the image takes no input `{0}`")]
    UnknownInput(String),
    #[error("input `{input}` is an instance of `{world}`, not of `{passed}`")]
    InputWorld {
        input: String,
        world: String,
        passed: String,
    },
}

/// The export instance a consumer made that another is part of, itself
/// included, and who it's for.
#[derive(Clone, Debug)]
pub(crate) struct Within {
    pub(crate) owner: Principal,
    pub(crate) instance: Option<InstanceId>,
}

impl From<&Authority> for Within {
    fn from(authority: &Authority) -> Self {
        Self {
            owner: authority.owner.clone(),
            instance: authority.instance,
        }
    }
}

/// An instance of the exported world.
pub struct ExportInstance {
    id: InstanceId,
    world: Arc<ExportWorld>,
    harness: HarnessHandle,
    /// The image's own instances, minted on first use; gone once disposed.
    mints: Mutex<Option<Arc<Mints>>>,
    /// Counts the instances minted in it until they're disposed.
    live: Live,
    /// The instances passed in; what it's attached to among them, if anything.
    inputs: Mutex<Slots>,
    /// The export instance it was made in, if it's one of a module or of the
    /// runner's own patches.
    importer: Option<Weak<ExportInstance>>,
    within: Within,
    /// The instance of the runner's own patches beside it, which triggers
    /// call, and the middleware around its calls. Gone once it's closed.
    runner: Mutex<Option<Arc<ExportInstance>>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    disposed: bool,
    /// The Root Frames running under the instance.
    running: HashSet<RecordId>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl std::fmt::Debug for ExportInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportInstance")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl ExportInstance {
    pub fn id(&self) -> InstanceId {
        self.id
    }

    /// Whose authority its calls carry.
    pub fn owner(&self) -> &Principal {
        &self.within.owner
    }

    /// The world it instantiates.
    pub fn world(&self) -> &Arc<ExportWorld> {
        &self.world
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Calls `hook` of profile `profile`'s patch, under a frame bound to
    /// the instance. The call is for the instance's owner, whoever `options`
    /// says it's for.
    pub fn call(
        self: &Arc<Self>,
        profile: &str,
        hook: impl Into<NodeId>,
        input: Value,
        options: CallOptions,
    ) -> Result<ExportCall, ExportError> {
        self.call_as(RecordId::generate(), profile, hook, input, options)
    }

    /// Calls as [`ExportInstance::call`] does, making `root` the Root Frame's
    /// id, which has to be new.
    pub(crate) fn call_as(
        self: &Arc<Self>,
        root: RecordId,
        profile: &str,
        hook: impl Into<NodeId>,
        input: Value,
        mut options: CallOptions,
    ) -> Result<ExportCall, ExportError> {
        options.authority.owner = self.within.owner.clone();
        options.authority.instance = self.within.instance;
        let (patch, frame) = self.enter(profile)?;
        let hold = |root| self.world.agents.hold(root, frame);
        let calling = self
            .harness
            .call_as(root, patch, hook, input, options, hold);
        let (call, frame) = calling?;
        Ok(self.started(call, frame))
    }

    /// Goes on with a call to profile `profile`'s patch that an instance of the
    /// world was running when its harness stopped, from `stored`: its Root
    /// Frame and everything under that. `actor` made the call.
    pub(crate) fn resume(
        self: &Arc<Self>,
        profile: &str,
        stored: Vec<StoredRecord>,
        actor: Principal,
    ) -> Result<ExportCall, ExportError> {
        let (patch, frame) = self.enter(profile)?;
        let authority = Authority {
            owner: self.within.owner.clone(),
            actor,
            instance: self.within.instance,
        };
        let hold = |root| self.world.agents.hold(root, frame);
        let (call, frame) = self.harness.resume_with(patch, stored, authority, hold)?;
        Ok(self.started(call, frame))
    }

    /// Returns profile `profile`'s patch and the frame a call to it runs under,
    /// unless the instance is disposed.
    fn enter(self: &Arc<Self>, profile: &str) -> Result<(&Arc<Patch>, Frame), ExportError> {
        let patch = self
            .world
            .profiles
            .get(profile)
            .ok_or_else(|| ExportError::UnknownProfile(profile.to_owned()))?;
        // The runner's patches take no calls once what they're beside is
        // disposed, though the middleware around its disposals still runs.
        let orphaned = |importer: &Weak<ExportInstance>| {
            importer
                .upgrade()
                .is_none_or(|importer| importer.disposed())
        };
        if self.disposed() || self.importer.as_ref().is_some_and(orphaned) {
            return Err(ExportError::Disposed(self.id));
        }
        let agents = &self.world.agents;
        let slots = agents
            .slots(Some(self), profile)
            .map_err(ExportError::Slots)?;
        let frame = Frame::default().entering(agents, Some(self.clone()), slots);
        Ok((patch, frame))
    }

    fn started(&self, call: Call, frame: HeldFrame) -> ExportCall {
        // Disposed since it was checked, it may have cancelled the call
        // before there was one.
        if self.disposed() {
            self.harness.cancel(call.root);
        }
        ExportCall {
            root: call.root,
            call,
            _frame: frame,
        }
    }

    /// Calls `hook` of profile `profile`'s patch from the tool call `ctx`, a
    /// frame deeper: an importer's call into its instance of the module.
    pub(crate) async fn call_nested(
        self: &Arc<Self>,
        ctx: &ActionContext,
        profile: &str,
        hook: NodeId,
        input: Value,
    ) -> anyhow::Result<Value> {
        let patch = self
            .world
            .profiles
            .get(profile)
            .ok_or_else(|| ExportError::UnknownProfile(profile.to_owned()))?;
        if self.disposed() {
            anyhow::bail!(ExportError::Disposed(self.id));
        }
        let agents = &self.world.agents;
        let frame = agents.frame(ctx.root).deeper();
        let slots = agents.slots(Some(self), profile)?;
        let frame = frame.entering(agents, Some(self.clone()), slots);
        patch::call_framed(ctx, patch, hook, input, Some((agents, frame))).await
    }

    /// Returns the instance the image calls `name`: one passed in, or its
    /// own.
    pub(crate) fn instance(&self, name: &str) -> anyhow::Result<Handle> {
        if let Some(passed) = lock(&self.inputs).get(name) {
            return Ok(passed.clone());
        }
        let spec = self.world.agents.minting()?.instances.get(name);
        if let Some(spec) = spec.filter(|spec| spec.owner == InstanceOwner::Input) {
            anyhow::ensure!(spec.optional, ExportError::MissingInput(name.to_owned()));
            return Ok(Handle::Absent(name.into()));
        }
        Ok(self.mints()?.get(name)?.into())
    }

    /// The instance of the runner's own patches beside it, or beside the one
    /// that imported it, until that's closed.
    pub fn runner(&self) -> Option<Arc<ExportInstance>> {
        let own = lock(&self.runner).clone();
        // The runner's patches' own importer has it beside it.
        let importers = || {
            self.importer()?
                .runner()
                .filter(|runner| runner.id != self.id)
        };
        own.or_else(importers)
    }

    /// The export instance it was made in, if it's one of a module or of the
    /// runner's own patches, while that lasts.
    pub(crate) fn importer(&self) -> Option<Arc<ExportInstance>> {
        self.importer.as_ref()?.upgrade()
    }

    pub(crate) fn live(&self) -> &Live {
        &self.live
    }

    /// Disposes the instance, waits until every instance minted in it is
    /// disposed too, then lets go of those it was passed, and of the runner's
    /// patches' instance: the middleware around those disposals used it.
    pub async fn close(&self) {
        self.dispose();
        self.live.ended().await;
        // Dropped outside the locks.
        let inputs = std::mem::take(&mut *lock(&self.inputs));
        drop(inputs);
        let runner = lock(&self.runner).take();
        drop(runner);
    }

    /// Cancels everything running under the instance, and what triggers
    /// started beside it, and refuses new calls. Disposing twice does nothing
    /// more.
    pub fn dispose(&self) {
        {
            let mut state = self.state();
            if state.disposed {
                return;
            }
            state.disposed = true;
        }
        // Its instances are disposed once nothing running holds them.
        drop(lock(&self.mints).take());
        self.cancel_running();
        // Not disposed: middleware around the disposals runs in it.
        let runner = lock(&self.runner).clone();
        if let Some(runner) = runner {
            runner.cancel_running();
        }
        tracing::debug!(instance = %self.id, "disposed the exported world");
    }

    fn cancel_running(&self) {
        let running: Vec<RecordId> = self.state().running.iter().copied().collect();
        for root in running {
            self.harness.cancel(root);
        }
    }

    /// Whether the instance is disposed.
    pub fn disposed(&self) -> bool {
        self.state().disposed
    }

    /// How many Root Frames run under the instance.
    pub fn running(&self) -> usize {
        self.state().running.len()
    }

    pub(crate) fn track(&self, root: RecordId) {
        let disposed = {
            let mut state = self.state();
            state.running.insert(root);
            state.disposed
        };
        // A frame that starts under a disposed instance, e.g. a patch tool
        // whose caller hasn't been cancelled yet, doesn't outlive it.
        if disposed {
            self.harness.cancel(root);
        }
    }

    /// The image's own instances, until it's disposed.
    fn mints(&self) -> anyhow::Result<Arc<Mints>> {
        lock(&self.mints)
            .clone()
            .ok_or_else(|| anyhow::anyhow!(ExportError::Disposed(self.id)))
    }

    pub(crate) fn untrack(&self, root: RecordId) {
        self.state().running.remove(&root);
    }
}

/// A call into an [`ExportInstance`]. Its frame stays bound to the instance
/// until it's dropped.
pub struct ExportCall {
    root: RecordId,
    call: Call,
    _frame: HeldFrame,
}

impl ExportCall {
    /// The call's Root Frame.
    pub fn root(&self) -> RecordId {
        self.root
    }

    pub async fn outcome(self) -> CallOutcome {
        self.call.outcome().await
    }
}

/// Calls `hook` of exported profile `profile` from the tool call `ctx`,
/// in the export instance `ctx` runs under: a script's call into
/// `iv:./<profile>`.
pub async fn call_incoming(
    agents: &Arc<Agents>,
    ctx: &ActionContext,
    profile: &str,
    hook: &str,
    arguments: Value,
) -> anyhow::Result<Value> {
    let export = agents.frame(ctx.root).export.ok_or_else(|| {
        anyhow::anyhow!(
            "`./{profile}` names the incoming world, but this call isn't running in an \
             instance of it"
        )
    })?;
    if export.disposed() {
        anyhow::bail!(ExportError::Disposed(export.id));
    }
    let patch = agents.exported(profile)?;
    let slots = agents.slots(Some(&export), profile)?;
    let frame = agents.frame(ctx.root).deeper();
    let frame = frame.entering(agents, Some(export), slots);
    patch::call_framed(ctx, &patch, hook.into(), arguments, Some((agents, frame))).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ivcore::{Emission, OUT, Schema, Signature, intrinsic};
    use serde_json::json;

    use super::*;
    use crate::image::PatchBinding;

    /// A patch `start → run → done` running `run`.
    fn patch(name: &str, run: Arc<dyn ivcore::Intrinsic>) -> Arc<Patch> {
        Patch::builder(name)
            .hook("start", Schema::any())
            .intrinsic("run", run)
            .terminal("done", Schema::any())
            .edge("start", OUT, "run")
            .edge("run", OUT, "done")
            .build()
            .unwrap()
    }

    /// An exported world: `who` returns the export instance its frame is
    /// bound to; `wait` never returns; `outer` calls `who` or `wait`, as its
    /// input names, a frame deeper.
    fn world() -> Arc<ExportWorld> {
        let names = ["who", "wait", "outer"];
        let hooks = names
            .iter()
            .map(|name| {
                let hooks = IndexMap::from([("start".to_owned(), Schema::any())]);
                (name.to_string(), hooks)
            })
            .collect();
        let exports = names
            .iter()
            .map(|name| (name.to_string(), PatchBinding::from(*name)))
            .collect();
        let agents = Arc::new(Agents::new(hooks).exporting(exports));
        let any = || Signature::direct(Schema::any(), Schema::any());
        let who = {
            let agents = agents.clone();
            intrinsic(any(), move |ctx, _| {
                let id = agents.frame(ctx.root).export.map(|e| e.id().to_string());
                async move { Ok(vec![Emission::new(OUT, json!(id))]) }
            })
        };
        let wait = intrinsic(any(), |_, _| async {
            std::future::pending::<()>().await;
            unreachable!()
        });
        let outer = {
            let agents = agents.clone();
            intrinsic(any(), move |ctx, input| {
                let agents = agents.clone();
                async move {
                    let inner = input.as_str().unwrap_or_default().to_owned();
                    let result = call_incoming(&agents, &ctx, &inner, "start", json!(null)).await?;
                    Ok(vec![Emission::new(OUT, result["output"].clone())])
                }
            })
        };
        let profiles: IndexMap<String, Arc<Patch>> =
            [("who", who), ("wait", wait), ("outer", outer)]
                .into_iter()
                .map(|(name, run)| (name.to_owned(), patch(name, run)))
                .collect();
        agents.fill(profiles.clone());
        Arc::new(ExportWorld::new(profiles, IndexMap::new(), agents, None))
    }

    async fn returned(call: ExportCall) -> Value {
        match call.outcome().await {
            CallOutcome::Returned { data, .. } => data,
            other => panic!("the call didn't return: {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_calls_run_under_a_frame_bound_to_the_instance() {
        let harness = ivcore::spawn(None);
        let world = world();
        let (a, b) = (
            world
                .instantiate(&harness, Principal::local(), IndexMap::new())
                .unwrap(),
            world
                .instantiate(&harness, Principal::local(), IndexMap::new())
                .unwrap(),
        );
        assert_ne!(a.id(), b.id());
        let options = CallOptions::default;
        let direct = a.call("who", "start", json!(null), options()).unwrap();
        assert_eq!(returned(direct).await, json!(a.id().to_string()));
        // Below a call, `./` reaches the instance it runs under.
        let nested = b.call("outer", "start", json!("who"), options()).unwrap();
        assert_eq!(returned(nested).await, json!(b.id().to_string()));
        assert_eq!((a.running(), b.running()), (0, 0));
        // Outside any instance, there's no incoming world to reach.
        let outer = &world.profiles()["outer"];
        let outcome = harness
            .call(outer, "start", json!("who"), options())
            .unwrap()
            .outcome()
            .await;
        assert!(
            matches!(&outcome, CallOutcome::Failed { error, .. } if error.contains("isn't running in an instance")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn test_disposing_cancels_what_runs_under_the_instance() {
        let harness = ivcore::spawn(None);
        let export = world()
            .instantiate(&harness, Principal::local(), IndexMap::new())
            .unwrap();
        let call = export
            .call("outer", "start", json!("wait"), CallOptions::default())
            .unwrap();
        // The call's frame, and the one it started a frame deeper.
        tokio::time::timeout(Duration::from_secs(5), async {
            while export.running() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("both frames start");
        export.dispose();
        assert_eq!(call.outcome().await, CallOutcome::Cancelled);
        tokio::time::timeout(Duration::from_secs(5), async {
            while export.running() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every frame ends");
        let refused = export.call("who", "start", json!(null), CallOptions::default());
        assert!(matches!(refused, Err(ExportError::Disposed(id)) if id == export.id()));
    }
}
