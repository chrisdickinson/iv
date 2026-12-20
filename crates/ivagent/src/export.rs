//! The image's exported world, which its consumers instantiate: the TUI,
//! `ivcli call`, and whatever else calls into the image from outside.
//!
//! A consumer instantiates the world without naming it; calls into an
//! [`ExportInstance`] run under a frame bound to it, which everything below
//! them inherits (patch tools, jobs, intercepts), so a script reaches the
//! instance it runs under as `iv:./<profile>`. Disposing the instance
//! cancels everything still running under it and refuses new calls.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

use indexmap::{IndexMap, IndexSet};
use ivcore::{
    ActionContext, Call, CallOptions, CallOutcome, HarnessHandle, InstanceId, NodeId, Patch,
    RecordId,
};
use serde_json::Value;

use crate::image::Capability;
use crate::tools::patch::{self, Agents, Frame, HeldFrame};

/// The image's exported world, linked: each profile's patch.
#[derive(Debug)]
pub struct ExportWorld {
    profiles: IndexMap<String, Arc<Patch>>,
    capabilities: IndexMap<String, IndexSet<Capability>>,
    agents: Arc<Agents>,
}

impl ExportWorld {
    pub(crate) fn new(
        profiles: IndexMap<String, Arc<Patch>>,
        capabilities: IndexMap<String, IndexSet<Capability>>,
        agents: Arc<Agents>,
    ) -> Self {
        Self {
            profiles,
            capabilities,
            agents,
        }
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

    /// Mints an instance of the world, whose calls `harness` runs.
    pub fn instantiate(self: &Arc<Self>, harness: &HarnessHandle) -> Arc<ExportInstance> {
        let instance = Arc::new(ExportInstance {
            id: InstanceId::generate(),
            world: self.clone(),
            harness: harness.clone(),
            state: Mutex::default(),
        });
        tracing::debug!(instance = %instance.id, "instantiated the exported world");
        instance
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
}

/// An instance of the exported world.
pub struct ExportInstance {
    id: InstanceId,
    world: Arc<ExportWorld>,
    harness: HarnessHandle,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    disposed: bool,
    /// The Root Frames running under the instance.
    running: HashSet<RecordId>,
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

    /// The world it instantiates.
    pub fn world(&self) -> &Arc<ExportWorld> {
        &self.world
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Calls `hook` of profile `profile`'s patch, under a frame bound to
    /// the instance.
    pub fn call(
        self: &Arc<Self>,
        profile: &str,
        hook: impl Into<NodeId>,
        input: Value,
        options: CallOptions,
    ) -> Result<ExportCall, ExportError> {
        let patch = self
            .world
            .profiles
            .get(profile)
            .ok_or_else(|| ExportError::UnknownProfile(profile.to_owned()))?;
        let call = {
            let mut state = self.state();
            if state.disposed {
                return Err(ExportError::Disposed(self.id));
            }
            let call = self.harness.call(patch, hook, input, options)?;
            // Tracked before the lock is released, so a dispose racing the
            // call cancels it.
            state.running.insert(call.root);
            call
        };
        let frame = Frame {
            export: Some(self.clone()),
            ..Frame::default()
        };
        let frame = self.world.agents.hold(call.root, frame);
        Ok(ExportCall {
            root: call.root,
            call,
            _frame: frame,
        })
    }

    /// Cancels everything running under the instance and refuses new
    /// calls. Disposing twice does nothing more.
    pub fn dispose(&self) {
        let running: Vec<RecordId> = {
            let mut state = self.state();
            if state.disposed {
                return;
            }
            state.disposed = true;
            state.running.iter().copied().collect()
        };
        for root in running {
            self.harness.cancel(root);
        }
        tracing::debug!(instance = %self.id, "disposed the exported world");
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
    patch::call(ctx, &patch, hook.into(), arguments, Some(agents)).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ivcore::{Emission, OUT, Schema, Signature, intrinsic};
    use serde_json::json;

    use super::*;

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
            .map(|name| (name.to_string(), name.to_string()))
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
        Arc::new(ExportWorld::new(profiles, IndexMap::new(), agents))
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
        let (a, b) = (world.instantiate(&harness), world.instantiate(&harness));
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
        let export = world().instantiate(&harness);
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
