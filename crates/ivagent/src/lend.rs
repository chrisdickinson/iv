//! Lending: an instance whose tools run wherever whoever lent it is.
//!
//! Whoever instantiates an image may lend it an instance for one of its inputs,
//! rather than have the runner mint one. What the runner would implement of
//! the instance then goes to its [`Lender`]; what the image implements (a patch,
//! or a world attached to it) still runs beside the image, calling the lender's
//! tools in turn.
//!
//! At the lender's end it's one of the runner's own instances, whose tools are
//! called with [`LEND`], inside the middleware that selects `caller="loan"`.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::schema::{Kind, Object};
use ivcore::{ActionContext, Behavior, Emission, Intrinsic, Schema, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::call::{ERROR, SUCCESS};
use crate::interface::{Implemented, Linked, Mismatch, satisfies};
use crate::link::LinkContext;
use crate::tools::patch::Agents;
use crate::world::ToolImpl;

/// The intrinsic that calls a tool of an instance that's lent.
pub const LEND: &str = "iv:lend";

/// What the name of the patch that calls instance `<name>` for whoever it's lent
/// to begins with.
pub const LEND_PATCH: &str = "lend:";

/// What's lent of an instance: the tools of each of its profiles.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Lent {
    pub profiles: IndexMap<String, Vec<LentTool>>,
}

/// A tool that's lent, as MCP's `tools/list` has one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LentTool {
    pub name: String,
    pub input_schema: Schema,
    #[serde(default = "Schema::any")]
    pub output_schema: Schema,
}

/// Why an instance can't be lent for an input.
#[derive(Debug, thiserror::Error)]
pub enum LendError {
    #[error("the image takes no input `{0}`")]
    UnknownInput(String),
    #[error("input `{0}` is an instance of a module, which can't be lent")]
    Module(String),
    #[error("input `{input}` needs profile `{profile}`, which isn't lent")]
    MissingProfile { input: String, profile: String },
    #[error(
        "profile `{profile}`, as it's lent, doesn't fit input `{input}`: {}",
        mismatches.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")
    )]
    Unfit {
        input: String,
        profile: String,
        mismatches: Vec<Mismatch>,
    },
}

impl Lent {
    /// Returns what there is to lend of `profiles`.
    pub(crate) fn of<'a>(profiles: impl IntoIterator<Item = (&'a String, &'a Linked)>) -> Self {
        let lent = |linked: &Linked| {
            let tools = linked.spec().tools().iter();
            tools
                .map(|tool| LentTool {
                    name: tool.name.clone(),
                    input_schema: tool.parameters.schema.clone(),
                    output_schema: tool.returns.clone(),
                })
                .collect()
        };
        Self {
            profiles: profiles
                .into_iter()
                .map(|(name, linked)| (name.clone(), lent(linked)))
                .collect(),
        }
    }

    /// Checks that `profile`, if it's lent, has what `linked` needs of it.
    pub(crate) fn fits(&self, profile: &str, linked: &Linked) -> Result<(), Vec<Mismatch>> {
        let Some(tools) = self.profiles.get(profile) else {
            return Ok(());
        };
        let tools: Vec<_> = tools
            .iter()
            .map(|tool| Implemented {
                name: &tool.name,
                parameters: &tool.input_schema,
                returns: &tool.output_schema,
            })
            .collect();
        satisfies(linked.spec().tools(), &tools)
    }
}

/// Makes calls where an instance was lent from.
#[async_trait]
pub(crate) trait Lender: Send + Sync {
    async fn call(
        &self,
        ctx: &ActionContext,
        profile: &str,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<Value>;
}

/// Returns `linked` with each of its tools run by `lender`.
pub(crate) fn lent_by(lender: &Arc<dyn Lender>, linked: &Linked) -> Linked {
    let spec = linked.spec();
    Linked::dispatch(spec, |tool, _| {
        let returns = spec.interface.tool(tool).map(|tool| tool.returns.clone());
        Arc::new(Borrowed {
            lender: lender.clone(),
            profile: spec.name.clone(),
            tool: tool.to_owned(),
            returns: returns.unwrap_or_else(Schema::any),
        })
    })
}

/// A tool of a lent instance, where it's used.
struct Borrowed {
    lender: Arc<dyn Lender>,
    profile: String,
    tool: String,
    returns: Schema,
}

#[async_trait]
impl ToolImpl for Borrowed {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let Self {
            lender,
            profile,
            tool,
            returns,
        } = self;
        let result = lender.call(ctx, profile, tool, arguments).await?;
        returns.validate(&result).map_err(|error| {
            anyhow::anyhow!("`{tool}` returned a result its interface doesn't declare ({error})")
        })?;
        Ok(result)
    }
}

// MARK: The lender's end

/// [`LEND`]'s arguments.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LendArgs {
    /// The instance that's lent.
    pub instance: String,
}

/// A call to a tool of a lent instance: [`LEND`]'s input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LentCall {
    pub profile: String,
    pub tool: String,
    pub arguments: Value,
    /// What makes it, as its harness names that: e.g. `chat/agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

impl LentCall {
    pub fn schema() -> Schema {
        let properties = [
            ("profile", Schema::string()),
            ("tool", Schema::string()),
            ("arguments", Schema::any()),
            ("by", Schema::string()),
        ];
        let required = ["profile", "tool", "arguments"];
        Kind::Object(Object {
            properties: properties
                .map(|(name, schema)| (name.to_owned(), schema))
                .into(),
            required: required.map(str::to_owned).into_iter().collect(),
            closed: true,
        })
        .into()
    }
}

/// [`LEND`]: calls the tool its input names. Its result leaves on `success`; a
/// failure leaves on `error` as `{error}`.
struct Lend {
    instance: String,
    agents: Arc<Agents>,
}

impl Lend {
    async fn call(&self, ctx: &ActionContext, input: Value) -> anyhow::Result<Value> {
        let LentCall {
            profile,
            tool,
            arguments,
            ..
        } = serde_json::from_value(input)?;
        let handle = self.agents.mint(ctx.root, &self.instance)?;
        handle.lend(ctx, &profile, &tool, arguments).await
    }
}

#[async_trait]
impl Intrinsic for Lend {
    fn signature(&self) -> Signature {
        Signature {
            input: LentCall::schema(),
            outputs: IndexMap::from([
                (SUCCESS.into(), Schema::any()),
                (ERROR.into(), Schema::object([("error", Schema::string())])),
            ]),
            behavior: Behavior::Router,
        }
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let emission = match self.call(&ctx, input).await {
            Ok(result) => Emission::new(SUCCESS, result),
            Err(error) => Emission::new(ERROR, json!({"error": format!("{error:#}")})),
        };
        Ok(vec![emission])
    }
}

/// Constructs [`LEND`].
pub(crate) fn lend(args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let LendArgs { instance } = serde_json::from_value(args.clone())?;
    Ok(Arc::new(Lend {
        instance,
        agents: ctx.agents.clone(),
    }))
}
