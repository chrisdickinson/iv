//! Tools whose implementation calls a patch. When the patch contains an
//! agent, that agent is a subagent of the caller.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{
    ActionContext, CallOptions, CallOutcome, HarnessHandle, NodeId, Patch, RecordId, Schema,
};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::agent::START;
use crate::interface::{Factory, Provided, Request};
use crate::link::LinkedWorld;
use crate::middleware::Pending;
use crate::world::{Tool, ToolImpl, ToolProfile};

/// How deep agents may call agents, counting the outermost call as 1.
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

/// Implements the interface for calling agent `agent` of `agents` (see
/// [`crate::agent::interface`]): its one tool calls the agent's `start`
/// hook. The agent is looked up when the tool is called, so agents can call
/// each other in any order, themselves included.
pub struct AgentFactory {
    pub agents: Arc<Agents>,
    pub agent: String,
}

impl Factory for AgentFactory {
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
        let parameters = self
            .agents
            .hooks
            .get(&self.agent)
            .ok_or_else(|| anyhow::anyhow!("unknown agent `{}`", self.agent))?;
        Ok(request
            .tools
            .iter()
            .filter(|tool| **tool == self.agent)
            .map(|tool| Provided {
                name: (*tool).to_owned(),
                parameters: parameters.clone(),
                returns: crate::agent::returns(),
                implementation: Arc::new(PatchTool {
                    target: Target::Agent {
                        agents: self.agents.clone(),
                        agent: self.agent.clone(),
                    },
                    hook: START.into(),
                }),
            })
            .collect())
    }
}

/// Returns a tool that calls agent `agent` of `agents` with its arguments,
/// returning `{terminal, output}`.
pub fn agent_tool(agents: Arc<Agents>, agent: &str) -> Arc<dyn ToolImpl> {
    Arc::new(PatchTool {
        target: Target::Agent {
            agents,
            agent: agent.to_owned(),
        },
        hook: START.into(),
    })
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

/// A runtime's agents and patches, for the tools and intercepts that call
/// them. Agents' entry hooks are known before linking; the patches are
/// filled once everything links.
///
/// Agents that call each other hold this table and it holds them, so a
/// runtime's patches live as long as the process: runtimes are linked once.
pub struct Agents {
    hooks: IndexMap<String, Schema>,
    patches: OnceLock<IndexMap<String, Arc<Patch>>>,
    /// The image's named patches, which intercepts call.
    named: OnceLock<IndexMap<String, Arc<Patch>>>,
    /// The linked world instances, for tools that run code against one.
    instances: OnceLock<IndexMap<String, LinkedWorld>>,
    /// What each running root frame inherited from the call that started
    /// it, by its root frame.
    frames: Mutex<HashMap<RecordId, Frame>>,
}

/// What a root frame inherits from the tool call that started it.
#[derive(Clone)]
pub(crate) struct Frame {
    /// How many agents deep it runs, counting the outermost call as 1.
    pub(crate) depth: usize,
    /// The intercepted calls it's inside, innermost last.
    pub(crate) intercepts: Vec<Arc<Pending>>,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            depth: 1,
            intercepts: Vec::new(),
        }
    }
}

impl Agents {
    /// Returns a table of agents with the given entry hook schemas.
    pub fn new(hooks: IndexMap<String, Schema>) -> Self {
        Self {
            hooks,
            patches: OnceLock::new(),
            named: OnceLock::new(),
            instances: OnceLock::new(),
            frames: Mutex::default(),
        }
    }

    /// Fills the table of agents. Later calls are ignored.
    pub fn fill(&self, patches: IndexMap<String, Arc<Patch>>) {
        let _ = self.patches.set(patches);
    }

    /// Fills the table of named patches. Later calls are ignored.
    pub fn fill_patches(&self, patches: IndexMap<String, Arc<Patch>>) {
        let _ = self.named.set(patches);
    }

    /// Fills the table of linked instances. Later calls are ignored.
    pub fn fill_instances(&self, instances: IndexMap<String, LinkedWorld>) {
        let _ = self.instances.set(instances);
    }

    /// Returns the linked instance `name`, once instances are linked.
    pub fn instance(&self, name: &str) -> anyhow::Result<&LinkedWorld> {
        self.instances
            .get()
            .and_then(|instances| instances.get(name))
            .ok_or_else(|| anyhow::anyhow!("instance `{name}` isn't linked"))
    }

    fn patch(&self, agent: &str) -> anyhow::Result<&Arc<Patch>> {
        self.patches
            .get()
            .and_then(|patches| patches.get(agent))
            .ok_or_else(|| anyhow::anyhow!("agent `{agent}` isn't linked"))
    }

    pub(crate) fn named_patch(&self, name: &str) -> anyhow::Result<Arc<Patch>> {
        self.named
            .get()
            .and_then(|patches| patches.get(name))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("patch `{name}` isn't linked"))
    }

    fn frames(&self) -> std::sync::MutexGuard<'_, HashMap<RecordId, Frame>> {
        self.frames
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns what the root frame `root` inherited.
    pub(crate) fn frame(&self, root: RecordId) -> Frame {
        self.frames().get(&root).cloned().unwrap_or_default()
    }

    /// Records what `root` inherits until the guard drops.
    pub(crate) fn enter(&self, root: RecordId, frame: Frame) -> FrameGuard<'_> {
        self.frames().insert(root, frame);
        FrameGuard { agents: self, root }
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
        self.frames().insert(root, frame);
        HeldFrame {
            agents: self.clone(),
            root,
        }
    }
}

impl Drop for HeldFrame {
    fn drop(&mut self) {
        self.agents.frames().remove(&self.root);
    }
}

/// Forgets what a root frame inherited when its call ends.
pub(crate) struct FrameGuard<'a> {
    agents: &'a Agents,
    root: RecordId,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        self.agents.frames().remove(&self.root);
    }
}

enum Target {
    Patch(Arc<Patch>),
    Agent { agents: Arc<Agents>, agent: String },
}

struct PatchTool {
    target: Target,
    hook: NodeId,
}

#[async_trait]
impl ToolImpl for PatchTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let (patch, frame) = match &self.target {
            Target::Patch(patch) => (patch, None),
            Target::Agent { agents, agent } => {
                let mut frame = agents.frame(ctx.root);
                frame.depth += 1;
                anyhow::ensure!(
                    frame.depth <= MAX_DEPTH,
                    "`{agent}` would run {} agents deep; the limit is {MAX_DEPTH}",
                    frame.depth
                );
                (agents.patch(agent)?, Some((agents, frame)))
            }
        };
        let options = CallOptions {
            session: None,
            caller: Some(format!("tool:{}", ctx.record)),
        };
        let call = ctx
            .harness
            .call(patch, self.hook.clone(), arguments, options)?;
        let _frame = frame.map(|(agents, frame)| agents.enter(call.root, frame));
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
