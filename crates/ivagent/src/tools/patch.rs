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

/// A runtime's agents, for the tools that call them. Their entry hooks are
/// known before linking; their patches are filled once every agent links.
///
/// Agents that call each other hold this table and it holds them, so a
/// runtime's patches live as long as the process: runtimes are linked once.
pub struct Agents {
    hooks: IndexMap<String, Schema>,
    patches: OnceLock<IndexMap<String, Arc<Patch>>>,
    /// The depth of each running agent call, by its root frame.
    depths: Mutex<HashMap<RecordId, usize>>,
}

impl Agents {
    /// Returns a table of agents with the given entry hook schemas.
    pub fn new(hooks: IndexMap<String, Schema>) -> Self {
        Self {
            hooks,
            patches: OnceLock::new(),
            depths: Mutex::default(),
        }
    }

    /// Fills the table. Later calls are ignored.
    pub fn fill(&self, patches: IndexMap<String, Arc<Patch>>) {
        let _ = self.patches.set(patches);
    }

    fn patch(&self, agent: &str) -> anyhow::Result<&Arc<Patch>> {
        self.patches
            .get()
            .and_then(|patches| patches.get(agent))
            .ok_or_else(|| anyhow::anyhow!("agent `{agent}` isn't linked"))
    }

    fn depths(&self) -> std::sync::MutexGuard<'_, HashMap<RecordId, usize>> {
        self.depths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
        let (patch, depth) = match &self.target {
            Target::Patch(patch) => (patch, None),
            Target::Agent { agents, agent } => {
                let depth = agents.depths().get(&ctx.root).copied().unwrap_or(1) + 1;
                anyhow::ensure!(
                    depth <= MAX_DEPTH,
                    "`{agent}` would run {depth} agents deep; the limit is {MAX_DEPTH}"
                );
                (agents.patch(agent)?, Some((agents, depth)))
            }
        };
        let options = CallOptions {
            session: None,
            caller: Some(format!("tool:{}", ctx.record)),
        };
        let call = ctx
            .harness
            .call(patch, self.hook.clone(), arguments, options)?;
        let _depth = depth.map(|(agents, depth)| {
            agents.depths().insert(call.root, depth);
            Depth {
                agents,
                root: call.root,
            }
        });
        // Root frames are independent of their callers. Propagate
        // cancellation ourselves, so an abandoned tool call does not leave
        // its patch running.
        let guard = CancelOnDrop {
            harness: &ctx.harness,
            root: Some(call.root),
        };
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

/// Forgets a call's depth when it ends.
struct Depth<'a> {
    agents: &'a Agents,
    root: RecordId,
}

impl Drop for Depth<'_> {
    fn drop(&mut self) {
        self.agents.depths().remove(&self.root);
    }
}

struct CancelOnDrop<'a> {
    harness: &'a HarnessHandle,
    root: Option<RecordId>,
}

impl CancelOnDrop<'_> {
    fn disarm(mut self) {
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
