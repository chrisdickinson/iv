//! Tools, tool profiles, and the worlds agents hold.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::ActionContext;
use ivllm::ToolDefinition;
use serde_json::Value;

use crate::attach::{AttachProblem, Attachment, Scope};
use crate::middleware::Site;

/// The code that fulfills a tool invocation.
#[async_trait]
pub trait ToolImpl: Send + Sync {
    /// Invokes the tool with `arguments`, which have already been validated
    /// against the tool's parameter schema. Errors are reported to the model.
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value>;

    /// Shapes a successful result's text before the model sees it; see
    /// [`crate::Middleware::present`].
    fn present(&self, content: String) -> String {
        content
    }
}

#[derive(Clone)]
pub struct Tool {
    pub definition: ToolDefinition,
    pub implementation: Arc<dyn ToolImpl>,
}

impl fmt::Debug for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.definition.name)
            .finish_non_exhaustive()
    }
}

/// A bundle of tools, usually sharing a substrate, with instructions for
/// their use.
#[derive(Clone, Debug, Default)]
pub struct ToolProfile {
    pub name: String,
    pub instructions: Option<String>,
    pub tools: Vec<Tool>,
    /// Attaches the tools in a scope before the agent runs, for a remote
    /// profile.
    pub attachment: Option<Arc<Attachment>>,
}

/// A union of tool profiles.
#[derive(Clone, Debug, Default)]
pub struct World {
    pub profiles: Vec<ToolProfile>,
}

/// The definitions a world presents to the provider, and the instructions
/// its profiles contribute to the context.
#[derive(Clone, Debug, Default)]
pub struct WorldSpec {
    pub tools: Vec<ToolDefinition>,
    pub instructions: Vec<String>,
}

/// Maps each tool definition in a world to its implementation, and holds
/// the attachments its remote profiles need.
#[derive(Clone, Default)]
pub struct WorldBinding {
    implementations: IndexMap<String, Arc<dyn ToolImpl>>,
    attachments: Vec<Arc<Attachment>>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("tool `{tool}` is defined by both `{first}` and `{second}`")]
pub struct DuplicateTool {
    pub tool: String,
    pub first: String,
    pub second: String,
}

impl World {
    /// Splits the world into its spec and binding, rejecting tool names
    /// defined by more than one profile.
    pub fn bind(&self) -> Result<(WorldSpec, WorldBinding), DuplicateTool> {
        let mut spec = WorldSpec::default();
        let mut binding = WorldBinding::default();
        let mut owners: IndexMap<&str, &str> = IndexMap::new();
        for profile in &self.profiles {
            if let Some(instructions) = &profile.instructions {
                spec.instructions.push(instructions.clone());
            }
            // A profile used twice, under two renames, attaches once.
            if let Some(attachment) = &profile.attachment
                && !binding
                    .attachments
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, attachment))
            {
                binding.attachments.push(attachment.clone());
            }
            for tool in &profile.tools {
                let name = tool.definition.name.as_str();
                if let Some(first) = owners.insert(name, &profile.name) {
                    return Err(DuplicateTool {
                        tool: name.to_owned(),
                        first: first.to_owned(),
                        second: profile.name.clone(),
                    });
                }
                spec.tools.push(tool.definition.clone());
                binding
                    .implementations
                    .insert(name.to_owned(), tool.implementation.clone());
            }
        }
        Ok((spec, binding))
    }
}

impl WorldSpec {
    pub fn find(&self, name: &str) -> Option<&ToolDefinition> {
        self.tools.iter().find(|tool| tool.name == name)
    }
}

impl WorldBinding {
    pub fn get(&self, name: &str) -> Option<&Arc<dyn ToolImpl>> {
        self.implementations.get(name)
    }

    /// Attaches every remote profile in `scope`, returning every problem.
    pub async fn attach(&self, scope: &Scope) -> Result<(), Vec<AttachProblem>> {
        let mut problems = Vec::new();
        for attachment in &self.attachments {
            if let Err(problem) = attachment.attach(scope).await {
                problems.push(problem);
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems)
        }
    }
}

// MARK: Proxy

/// A proxy's decision about a tool call.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Allow,
    /// Refuses the call; the reason is reported to the model.
    Deny(String),
    /// Answers the call with the given result instead of invoking the tool.
    Respond(Value),
}

/// Evaluates a tool invocation before it happens: a review-phase
/// [`crate::Middleware`], installed as [`crate::LayerKind::Proxy`].
#[async_trait]
pub trait Proxy: Send + Sync {
    async fn review(&self, ctx: &ActionContext, site: &Site, arguments: &Value) -> Verdict;
}

/// A proxy that allows every call.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllowAll;

#[async_trait]
impl Proxy for AllowAll {
    async fn review(&self, _ctx: &ActionContext, _site: &Site, _arguments: &Value) -> Verdict {
        Verdict::Allow
    }
}
