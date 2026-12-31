//! [`CALL`]: an intrinsic that invokes one tool of a world's profile with its
//! input, deterministically, without a model.
//!
//! It routes on the outcome: the tool's result leaves on [`SUCCESS`], typed
//! by what the interface declares the tool returns, and a failed invocation
//! leaves on [`ERROR`] as `{error}`, so a patch can handle it. A result that
//! doesn't match the declaration is untrusted data gone wrong, as from a
//! remote, so it's an error too. As with a Facilitator, a remote profile that fails to attach fails
//! the call instead.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{ActionContext, Behavior, Emission, INTERRUPTED, Intrinsic, Schema, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::address::Address;
use crate::attach::{Attachment, Scope};
use crate::link::LinkContext;
use crate::mint::Slots;
use crate::tools::patch::Agents;
use crate::world::ToolImpl;

/// The intrinsic that calls a tool of a world's profile.
pub const CALL: &str = "iv:call";
/// The output a successful call emits the tool's result on.
pub const SUCCESS: &str = "success";
/// The output a failed call emits `{error}` on.
pub const ERROR: &str = "error";

/// The arguments of [`CALL`]: the tool's address, which names it as its
/// interface does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallArgs {
    pub tool: Address,
    /// The instances passed to the tool's patch, by slot, for those the
    /// profile leaves open: each one the calling patch was passed or
    /// declares, or one the image does.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub passing: IndexMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("`{0}` isn't a tool's address, `<instance>/<profile>/<tool>`")]
    NotATool(Address),
    #[error("unknown instance `{0}`")]
    UnknownInstance(String),
    #[error("instance `{instance}` has no profile `{profile}`")]
    UnknownProfile { instance: String, profile: String },
    #[error("profile `{profile}` has no tool `{tool}`; it has {tools}")]
    UnknownTool {
        profile: String,
        tool: String,
        tools: String,
    },
}

/// Calls a tool. Its input is the tool's parameters.
struct Call {
    tool: String,
    parameters: Schema,
    returns: Schema,
    implementation: Arc<dyn ToolImpl>,
    attachment: Option<Arc<Attachment>>,
    passing: IndexMap<String, String>,
    agents: Arc<Agents>,
}

impl Call {
    /// The schema of what [`ERROR`] carries.
    fn error_schema() -> Schema {
        Schema::object([("error", Schema::string())])
    }
}

#[async_trait]
impl Intrinsic for Call {
    fn signature(&self) -> Signature {
        Signature {
            input: self.parameters.clone(),
            outputs: IndexMap::from([
                (SUCCESS.into(), self.returns.clone()),
                (ERROR.into(), Self::error_schema()),
            ]),
            behavior: Behavior::Router,
        }
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        if let Some(attachment) = &self.attachment {
            attachment.attach(&Scope::of(&ctx)).await?;
        }
        self.implementation.attach(&ctx).await?;
        let passing: Slots = self
            .passing
            .iter()
            .map(|(slot, name)| Ok((slot.clone(), self.agents.named(ctx.root, name)?)))
            .collect::<anyhow::Result<_>>()?;
        let _passing = (!passing.is_empty()).then(|| self.agents.pass(ctx.record, passing));
        let emission = match self.implementation.invoke(&ctx, input).await {
            Ok(result) => match self.returns.validate(&result) {
                Ok(()) => Emission::new(SUCCESS, result),
                Err(error) => Emission::new(
                    ERROR,
                    json!({"error": format!(
                        "`{}` returned a result its interface doesn't declare ({error})",
                        self.tool
                    )}),
                ),
            },
            Err(error) => {
                tracing::debug!(tool = %self.tool, "call failed: {error:#}");
                Emission::new(ERROR, json!({"error": format!("{error:#}")}))
            }
        };
        Ok(vec![emission])
    }

    /// Fails the call: calling the tool again could do twice what it did.
    async fn resume(&self, _ctx: ActionContext, _input: Value) -> anyhow::Result<Vec<Emission>> {
        Ok(vec![Emission::new(ERROR, json!({"error": INTERRUPTED}))])
    }
}

/// Constructs [`CALL`] from the linked instance's profile.
pub(crate) fn call(args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let CallArgs {
        tool: address,
        passing,
    } = serde_json::from_value(args.clone())?;
    let (profile, tool) = address
        .profile_tool()
        .ok_or_else(|| CallError::NotATool(address.clone()))?;
    let world = ctx
        .instances
        .get(&address.instance)
        .ok_or_else(|| CallError::UnknownInstance(address.instance.clone()))?;
    let linked = world
        .profiles
        .get(profile)
        .ok_or_else(|| CallError::UnknownProfile {
            instance: address.instance.clone(),
            profile: profile.to_owned(),
        })?;
    let (spec, implementation) = linked.tool(tool).ok_or_else(|| {
        let tools = linked
            .tool_names()
            .map(|tool| format!("`{tool}`"))
            .collect::<Vec<_>>();
        CallError::UnknownTool {
            profile: profile.to_owned(),
            tool: tool.to_owned(),
            tools: if tools.is_empty() {
                "none".to_owned()
            } else {
                tools.join(", ")
            },
        }
    })?;
    Ok(Arc::new(Call {
        tool: address.to_string(),
        parameters: spec.parameters.schema.clone(),
        returns: spec.returns.clone(),
        implementation: implementation.clone(),
        attachment: linked.attachment().cloned(),
        passing,
        agents: ctx.agents.clone(),
    }))
}
