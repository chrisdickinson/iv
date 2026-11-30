//! Tools whose implementation calls a patch. When the patch contains an
//! agent, that agent is a subagent of the caller.

use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, CallOptions, CallOutcome, HarnessHandle, NodeId, Patch, RecordId};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::world::{Tool, ToolImpl, ToolProfile};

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
    Some(ToolProfile {
        name: name.to_owned(),
        instructions: None,
        tools: vec![Tool {
            definition: ToolDefinition {
                name: name.to_owned(),
                description,
                parameters,
            },
            implementation: Arc::new(PatchTool { patch, hook }),
        }],
        attachment: None,
    })
}

struct PatchTool {
    patch: Arc<Patch>,
    hook: NodeId,
}

#[async_trait]
impl ToolImpl for PatchTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let options = CallOptions {
            session: None,
            caller: Some(format!("tool:{}", ctx.record)),
        };
        let call = ctx
            .harness
            .call(&self.patch, self.hook.clone(), arguments, options)?;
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
                self.patch.name()
            ),
            CallOutcome::Cancelled => anyhow::bail!("`{}` was cancelled", self.patch.name()),
            CallOutcome::Failed { action, error } => anyhow::bail!("`{action}` failed: {error}"),
        }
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
