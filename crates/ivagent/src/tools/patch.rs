//! Tools whose implementation calls a patch. When the patch contains an
//! agent, that agent is a subagent of the caller.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{
    ActionContext, CallOptions, CallOutcome, HarnessHandle, NodeId, Patch, RecordId, Schema,
};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::address::Side;
use crate::export::ExportInstance;
use crate::image::PatchBinding;
use crate::interface::{Factory, Provided, Request};
use crate::link::LinkedWorld;
use crate::middleware::Pending;
use crate::mint::{Live, Minting, Mints, Slots};
use crate::world::{Tool, ToolImpl, ToolProfile};

/// How deep patches may call patches through their tools, counting the
/// outermost call as 1.
pub const MAX_DEPTH: usize = 8;

/// Returns a profile with one tool, `name`, that calls `hook` of `patch` with
/// the tool's arguments. The tool's parameters are the hook's schema. Returns
/// `None` if `patch` has no such hook.
pub fn profile(
    name: &str,
    description: String,
    patch: Arc<Patch>,
    hook: NodeId,
) -> Option<ToolProfile> {
    let parameters = patch.hook(&hook)?.clone();
    Some(single(
        name,
        description,
        parameters,
        Arc::new(PatchTool {
            target: Target::Patch(patch),
            hook,
        }),
    ))
}

/// Implements the interface for calling patch `patch` of `agents` (see
/// [`crate::agent::interface`]): each tool calls the hook it's named after.
/// The patch is looked up when the tool is called, so patches can call each
/// other in any order, themselves included.
pub struct PatchFactory {
    pub agents: Arc<Agents>,
    pub patch: String,
}

impl Factory for PatchFactory {
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
        let hooks = self
            .agents
            .hooks
            .get(&self.patch)
            .ok_or_else(|| anyhow::anyhow!("unknown patch `{}`", self.patch))?;
        Ok(request
            .tools
            .iter()
            .filter_map(|tool| {
                let parameters = hooks.get(*tool)?;
                Some(Provided {
                    name: (*tool).to_owned(),
                    parameters: parameters.clone(),
                    returns: crate::agent::returns(),
                    implementation: Arc::new(PatchTool {
                        target: Target::Named {
                            agents: self.agents.clone(),
                            patch: self.patch.clone(),
                        },
                        hook: NodeId::from(*tool),
                    }),
                })
            })
            .collect())
    }
}

fn single(
    name: &str,
    description: String,
    parameters: Schema,
    implementation: Arc<dyn ToolImpl>,
) -> ToolProfile {
    ToolProfile {
        name: name.to_owned(),
        instructions: None,
        tools: vec![Tool {
            definition: ToolDefinition {
                name: name.to_owned(),
                description,
                parameters,
            },
            implementation,
        }],
        attachment: None,
    }
}

/// A runtime's patches, for the tools and intercepts that call them, and
/// what each call's root frame inherits. The schemas of patches' hooks are
/// known before linking; the patches are filled once everything links.
///
/// Patches that call each other hold this table and it holds them, so a
/// runtime's patches live as long as the process: runtimes are linked once.
pub struct Agents {
    /// The schema of each patch's hooks, by patch and hook.
    hooks: IndexMap<String, IndexMap<String, Schema>>,
    /// The image's exported world: each profile's patch, and the instances
    /// it's passed, by profile.
    exports: IndexMap<String, PatchBinding>,
    patches: OnceLock<IndexMap<String, Arc<Patch>>>,
    /// The linked world instances, for tools that run code against one.
    instances: OnceLock<IndexMap<String, LinkedWorld>>,
    /// What instances are minted from, once linked.
    minting: OnceLock<Arc<Minting>>,
    /// The instances calls outside an export instance use, minted once.
    detached: OnceLock<Arc<Mints>>,
    /// What the runtime shares with the modules it imports.
    shared: Arc<Shared>,
    /// The runner's own patches, which its middleware calls.
    runner: Option<Arc<Agents>>,
    /// For the runner's own: its factories, by name, which they may choose.
    factories: Option<Vec<String>>,
}

/// What a runtime shares with the modules it imports, whose patches call
/// each other's instances.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) calls: Arc<Calls>,
    /// How many instances have something to dispose.
    pub(crate) live: Live,
}

/// What running calls inherited and pass, which an image shares with the
/// runner's own patches: an intercept's runs inside the image's call.
#[derive(Default)]
pub(crate) struct Calls {
    /// What each running root frame inherited from the call that started
    /// it, by its root frame.
    frames: Mutex<HashMap<RecordId, Frame>>,
    /// The instances each running `call` passes, by its record.
    passed: Mutex<HashMap<RecordId, Slots>>,
    /// The agents of the image the runner links, which hold its own.
    image: OnceLock<Weak<Agents>>,
}

impl Calls {
    /// Returns the agents of `side`.
    pub(crate) fn agents(&self, side: Side) -> anyhow::Result<Arc<Agents>> {
        let image = self
            .image
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow::anyhow!("the runtime is gone"))?;
        match side {
            Side::Image => Ok(image),
            Side::Runner => image
                .runner
                .clone()
                .ok_or_else(|| anyhow::anyhow!("the runner declares no patches")),
        }
    }

    /// Names the agents of the image the runner links. Later calls are
    /// ignored.
    pub(crate) fn fill(&self, image: &Arc<Agents>) {
        let _ = self.image.set(Arc::downgrade(image));
    }
}

/// Stops passing instances when dropped.
pub(crate) struct Passing<'a> {
    shared: &'a Shared,
    record: RecordId,
}

impl Drop for Passing<'_> {
    fn drop(&mut self) {
        lock(&self.shared.calls.passed).remove(&self.record);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl std::fmt::Debug for Agents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agents").finish_non_exhaustive()
    }
}

/// What a root frame inherits from the tool call that started it.
#[derive(Clone)]
pub(crate) struct Frame {
    /// How many patch calls deep it runs, counting the outermost call as 1.
    pub(crate) depth: usize,
    /// The intercepted calls it's inside, innermost last.
    pub(crate) intercepts: Vec<Arc<Pending>>,
    /// The instance of the exported world its calls into `./` reach: the
    /// one a consumer called into, inherited below.
    pub(crate) export: Option<Arc<ExportInstance>>,
    /// The instances its patch entry owns, minted on first use; everything
    /// it runs, and its jobs, share them. A patch it calls gets its own.
    pub(crate) locals: Option<Arc<Mints>>,
    /// The instances its patch was passed, by slot.
    pub(crate) slots: Slots,
    /// Whether it runs a lifecycle's `dispose`, which outlives whatever
    /// owned the instance.
    pub(crate) teardown: bool,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            depth: 1,
            intercepts: Vec::new(),
            export: None,
            locals: None,
            slots: Slots::new(),
            teardown: false,
        }
    }
}

impl Frame {
    /// Returns the frame of a patch entry made from this one, in `home`,
    /// passed `slots`: it keeps the depth and the intercepts, and has its
    /// own instances.
    pub(crate) fn entering(
        self,
        agents: &Agents,
        home: Option<Arc<ExportInstance>>,
        slots: Slots,
    ) -> Self {
        Self {
            locals: agents.locals(home.as_ref(), slots.clone()),
            export: home,
            slots,
            ..self
        }
    }

    /// Returns the frame one patch call deeper.
    pub(crate) fn deeper(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }

    /// The export instance of `agents`' own image it runs in: its own, the
    /// one that imported it, or that of a call it's intercepting.
    pub(crate) fn home(&self, agents: &Agents) -> Option<Arc<ExportInstance>> {
        let mut export = self.export.clone();
        while let Some(instance) = export {
            if instance.world().is_of(agents) {
                return Some(instance);
            }
            export = instance.importer();
        }
        self.intercepts
            .iter()
            .rev()
            .find_map(|pending| agents.frame(pending.root()).home(agents))
    }
}

impl Agents {
    /// Returns a table of patches whose hooks take the given schemas.
    pub fn new(hooks: IndexMap<String, IndexMap<String, Schema>>) -> Self {
        Self {
            hooks,
            exports: IndexMap::new(),
            patches: OnceLock::new(),
            instances: OnceLock::new(),
            minting: OnceLock::new(),
            detached: OnceLock::new(),
            shared: Arc::default(),
            runner: None,
            factories: None,
        }
    }

    /// Names the image's exported world: each profile's patch, and the
    /// instances it's passed, by profile.
    pub fn exporting(mut self, exports: IndexMap<String, PatchBinding>) -> Self {
        self.exports = exports;
        self
    }

    /// Shares the frames of the runtime importing this one.
    pub(crate) fn sharing(mut self, shared: Arc<Shared>) -> Self {
        self.shared = shared;
        self
    }

    /// Names the factories its patches may choose, which are the runner's
    /// own.
    pub(crate) fn choosing(mut self, factories: Option<Vec<String>>) -> Self {
        self.factories = factories;
        self
    }

    /// The runner's factories, by name, if these are its own patches: the
    /// exports of a script's `iv:factories`.
    pub fn factories(&self) -> Option<&[String]> {
        self.factories.as_deref()
    }

    /// Names the runner's own patches.
    pub(crate) fn run_by(mut self, runner: Option<Arc<Agents>>) -> Self {
        self.runner = runner;
        self
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// The exported world's profiles, each with its patch's hooks: the
    /// tools of `iv:./<profile>`.
    pub fn exports(&self) -> impl Iterator<Item = (&str, &IndexMap<String, Schema>)> {
        self.exports.iter().filter_map(|(profile, export)| {
            Some((profile.as_str(), self.hooks.get(&export.patch)?))
        })
    }

    /// Returns the patch of exported profile `profile`.
    pub(crate) fn exported(&self, profile: &str) -> anyhow::Result<Arc<Patch>> {
        self.patch(&self.export(profile)?.patch)
    }

    /// Returns exported profile `profile`'s patch's name, and what it's
    /// passed.
    pub(crate) fn export(&self, profile: &str) -> anyhow::Result<&PatchBinding> {
        self.exports
            .get(profile)
            .ok_or_else(|| anyhow::anyhow!("the image exports no profile `{profile}`"))
    }

    /// Returns the instances exported profile `profile` passes its patch, as
    /// `home` holds them, or the runtime's own.
    pub(crate) fn slots(
        &self,
        home: Option<&Arc<ExportInstance>>,
        profile: &str,
    ) -> anyhow::Result<Slots> {
        let inputs = &self.export(profile)?.inputs;
        inputs
            .iter()
            .map(|(slot, name)| Ok((slot.clone(), self.instance_of(home, name)?)))
            .collect()
    }

    /// Fills the table of patches. Later calls are ignored.
    pub fn fill(&self, patches: IndexMap<String, Arc<Patch>>) {
        let _ = self.patches.set(patches);
    }

    /// Fills the table of linked instances. Later calls are ignored.
    pub fn fill_instances(&self, instances: IndexMap<String, LinkedWorld>) {
        let _ = self.instances.set(instances);
    }

    /// Fills what instances are minted from. Later calls are ignored.
    pub(crate) fn fill_minting(&self, minting: Arc<Minting>) {
        let _ = self.detached.set(Mints::new(
            minting.clone(),
            None,
            Slots::new(),
            Live::default(),
        ));
        let _ = self.minting.set(minting);
    }

    pub(crate) fn minting(&self) -> anyhow::Result<&Arc<Minting>> {
        self.minting
            .get()
            .ok_or_else(|| anyhow::anyhow!("instances aren't linked"))
    }

    /// The instances calls outside an export instance use.
    pub(crate) fn detached(&self) -> anyhow::Result<&Arc<Mints>> {
        self.detached
            .get()
            .ok_or_else(|| anyhow::anyhow!("instances aren't linked"))
    }

    /// Returns a new set of instances for an entry into a patch in `home`,
    /// passed `slots`, once instances are linked.
    pub(crate) fn locals(
        &self,
        home: Option<&Arc<ExportInstance>>,
        slots: Slots,
    ) -> Option<Arc<Mints>> {
        let minting = self.minting.get()?.clone();
        let live = home.map(|home| home.live().clone()).unwrap_or_default();
        Some(Mints::new(minting, home.map(Arc::downgrade), slots, live))
    }

    /// Lets go of the instances calls outside an export instance use, and
    /// waits until every instance let go of is disposed.
    pub(crate) async fn close(&self) {
        if let Some(detached) = self.detached.get() {
            detached.clear();
        }
        self.shared.live.ended().await;
    }

    /// Passes `slots` to the patch the action `record` calls, until the
    /// returned value drops.
    pub(crate) fn pass(&self, record: RecordId, slots: Slots) -> Passing<'_> {
        lock(&self.shared.calls.passed).insert(record, slots);
        Passing {
            shared: &self.shared,
            record,
        }
    }

    /// Returns the instances the action `record` passes.
    pub(crate) fn passed(&self, record: RecordId) -> Slots {
        lock(&self.shared.calls.passed)
            .get(&record)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns the linked instance `name`, once instances are linked.
    pub fn instance(&self, name: &str) -> anyhow::Result<&LinkedWorld> {
        self.instances
            .get()
            .and_then(|instances| instances.get(name))
            .ok_or_else(|| anyhow::anyhow!("instance `{name}` isn't linked"))
    }

    pub(crate) fn patch(&self, name: &str) -> anyhow::Result<Arc<Patch>> {
        self.patches
            .get()
            .and_then(|patches| patches.get(name))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("patch `{name}` isn't linked"))
    }

    fn frames(&self) -> std::sync::MutexGuard<'_, HashMap<RecordId, Frame>> {
        lock(&self.shared.calls.frames)
    }

    /// Returns what the root frame `root` inherited.
    pub(crate) fn frame(&self, root: RecordId) -> Frame {
        self.frames().get(&root).cloned().unwrap_or_default()
    }

    /// Records what `root` inherits until the guard drops.
    pub(crate) fn enter(&self, root: RecordId, frame: Frame) -> FrameGuard<'_> {
        self.record(root, frame);
        FrameGuard { agents: self, root }
    }

    /// Records what `root` inherits; an export instance it's bound to runs
    /// it until it's forgotten.
    fn record(&self, root: RecordId, frame: Frame) {
        // Disposing the export instance cancels what runs in it, but not
        // the disposals that follow.
        if let Some(export) = &frame.export
            && !frame.teardown
        {
            export.track(root);
        }
        self.frames().insert(root, frame);
    }

    fn forget(&self, root: RecordId) {
        let frame = self.frames().remove(&root);
        if let Some(export) = frame.and_then(|frame| frame.export) {
            export.untrack(root);
        }
    }
}

/// Forgets what a root frame inherited when dropped; an owned
/// [`FrameGuard`], for a job's frame.
pub(crate) struct HeldFrame {
    agents: Arc<Agents>,
    root: RecordId,
}

impl Agents {
    /// Records what `root` inherits until the returned value drops.
    pub(crate) fn hold(self: &Arc<Self>, root: RecordId, frame: Frame) -> HeldFrame {
        self.record(root, frame);
        HeldFrame {
            agents: self.clone(),
            root,
        }
    }
}

impl Drop for HeldFrame {
    fn drop(&mut self) {
        self.agents.forget(self.root);
    }
}

/// Forgets what a root frame inherited when its call ends.
pub(crate) struct FrameGuard<'a> {
    agents: &'a Agents,
    root: RecordId,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        self.agents.forget(self.root);
    }
}

enum Target {
    Patch(Arc<Patch>),
    /// A patch of the table, by name: a call to it is a frame deeper.
    Named {
        agents: Arc<Agents>,
        patch: String,
    },
}

struct PatchTool {
    target: Target,
    hook: NodeId,
}

#[async_trait]
impl ToolImpl for PatchTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let hook = self.hook.clone();
        match &self.target {
            Target::Patch(patch) => call(ctx, patch, hook, arguments, None).await,
            Target::Named { agents, patch } => {
                let patch = agents.patch(patch)?;
                call(ctx, &patch, hook, arguments, Some(agents)).await
            }
        }
    }
}

/// Calls `hook` of `patch` from the tool call `ctx`, returning `{terminal,
/// output}`. With `agents`, the call is a frame deeper than its caller's and
/// inherits the rest of it but its instances.
pub(crate) async fn call(
    ctx: &ActionContext,
    patch: &Arc<Patch>,
    hook: NodeId,
    arguments: Value,
    agents: Option<&Arc<Agents>>,
) -> anyhow::Result<Value> {
    let frame = agents.map(|agents| {
        let frame = agents.frame(ctx.root).deeper();
        let home = frame.home(agents);
        (agents, frame.entering(agents, home, Slots::new()))
    });
    call_framed(ctx, patch, hook, arguments, frame).await
}

/// Calls `hook` of `patch` from the tool call `ctx`, as [`call`] does,
/// under `frame` of its agents.
pub(crate) async fn call_framed(
    ctx: &ActionContext,
    patch: &Arc<Patch>,
    hook: NodeId,
    arguments: Value,
    frame: Option<(&Arc<Agents>, Frame)>,
) -> anyhow::Result<Value> {
    if let Some((_, frame)) = &frame {
        anyhow::ensure!(
            frame.depth <= MAX_DEPTH,
            "`{}` would run {} patches deep; the limit is {MAX_DEPTH}",
            patch.name(),
            frame.depth
        );
    }
    let options = CallOptions {
        session: None,
        caller: Some(format!("tool:{}", ctx.record)),
    };
    let enter = |root| frame.map(|(agents, frame)| agents.enter(root, frame));
    let (call, _frame) = ctx
        .harness
        .call_with(patch, hook, arguments, options, enter)?;
    // Root frames are independent of their callers. Propagate
    // cancellation ourselves, so an abandoned tool call does not leave
    // its patch running.
    let guard = CancelOnDrop::new(&ctx.harness, call.root);
    let outcome = call.outcome().await;
    guard.disarm();
    match outcome {
        CallOutcome::Returned { terminal, data } => {
            Ok(json!({"terminal": terminal, "output": data}))
        }
        CallOutcome::Exhausted => anyhow::bail!(
            "`{}` ended without reaching a terminal action",
            patch.name()
        ),
        CallOutcome::Cancelled => anyhow::bail!("`{}` was cancelled", patch.name()),
        CallOutcome::Failed { action, error } => anyhow::bail!("`{action}` failed: {error}"),
    }
}

pub(crate) struct CancelOnDrop<'a> {
    harness: &'a HarnessHandle,
    root: Option<RecordId>,
}

impl<'a> CancelOnDrop<'a> {
    pub(crate) fn new(harness: &'a HarnessHandle, root: RecordId) -> Self {
        Self {
            harness,
            root: Some(root),
        }
    }

    pub(crate) fn disarm(mut self) {
        self.root = None;
    }
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(root) = self.root {
            self.harness.cancel(root);
        }
    }
}
