//! Agents: actions defined by the internal patch
//! `start → render → facilitator → Terminal Actions`.
//!
//! An [`AgentSpec`] is an agent as data. Its patch names its intrinsics,
//! [`RENDER`] and [`FACILITATOR`], with their arguments; linking constructs
//! them against a provider and a linked world. An [`Agent`]
//! is built directly from live parts instead, e.g. in tests, and its patch
//! isn't data.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{
    ActionContext, BuildError, Emission, Intrinsic, IntrinsicRef, NodeSpec, OUT, Patch, PatchSpec,
    Schema, Signature,
};
use ivllm::{Provider, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Services;
use crate::facilitator::{Facilitator, FacilitatorParts, IMAGES, REPLY};
use crate::image::{Capability, Reason, Requirement};
use crate::interface::{Interface, Linked, ProfileError, ProfileSpec, ToolSpec};
use crate::link::{LinkContext, LinkedWorld};
use crate::mint::Handle;
use crate::template::Template;
use crate::text::{Parameters, ProviderPath, Text};
use crate::tools::patch::Agents;
use crate::world::{DuplicateTool, World};

/// The hook every agent is entered through.
pub const START: &str = "start";
/// The intrinsic that renders an agent's prompt.
pub const RENDER: &str = "iv:render";
/// The intrinsic that drives an agent's conversation.
pub const FACILITATOR: &str = "iv:facilitator";
/// The prefix of the interface generated for calling each patch:
/// `patch:<name>`.
pub const PATCH_INTERFACE: &str = "patch:";

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    DuplicateTool(#[from] DuplicateTool),
    #[error("exit tool `{0}` shadows a tool in the agent's world")]
    ShadowedExit(String),
    #[error("tool `{0}` in the agent's world shadows a job tool, which its background tools need")]
    ShadowedJobTool(String),
    #[error("unknown provider `{0}`")]
    UnknownProvider(String),
    #[error("unknown instance `{0}`")]
    UnknownInstance(String),
    #[error("{what} has no variant for provider path `{path}` and no fallback")]
    NoVariant { what: String, path: ProviderPath },
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error(transparent)]
    Build(#[from] BuildError),
}

// MARK: Live agents

/// An agent built from live parts.
#[derive(Clone)]
pub struct Agent {
    pub name: String,
    pub provider: Arc<dyn Provider>,
    pub system: String,
    /// Rendered with the hook's input; the hook's schema is inferred from it.
    pub prompt: Template,
    pub world: World,
    /// The exit requirement. Each tool becomes a Terminal Action; with none,
    /// the agent has a single `reply` terminal.
    pub exits: Vec<ToolDefinition>,
    /// How many turns the agent may take; unlimited when `None`.
    pub max_turns: Option<usize>,
}

impl Agent {
    /// Builds the agent's internal patch.
    pub fn build(self, services: Services) -> Result<Arc<Patch>, AgentError> {
        let facilitator = Facilitator::new(
            FacilitatorParts {
                agent: &self.name,
                provider: self.provider,
                system: &self.system,
                world: &self.world,
                exits: self.exits,
                max_turns: self.max_turns,
                images: true,
            },
            services,
        )?;
        let outputs = facilitator.signature().outputs;

        let mut builder = Patch::builder(self.name);
        builder
            .hook(START, self.prompt.schema())
            .intrinsic("render", Arc::new(Render(self.prompt)))
            .intrinsic("facilitator", Arc::new(facilitator))
            .edge(START, OUT, "render")
            .edge("render", OUT, "facilitator");
        for (output, schema) in outputs {
            builder.terminal(output.as_str(), schema).edge(
                "facilitator",
                output.clone(),
                output.as_str(),
            );
        }
        Ok(builder.build()?)
    }
}

/// Renders a prompt template into a facilitator's input.
struct Render(Template);

#[async_trait]
impl Intrinsic for Render {
    fn signature(&self) -> Signature {
        Signature::direct(self.0.schema(), Facilitator::input_schema())
    }

    async fn run(&self, _ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let prompt = self.0.render(&input)?;
        let mut output = json!({"prompt": prompt});
        if let Some(images) = input.get(IMAGES) {
            output[IMAGES] = images.clone();
        }
        Ok(vec![Emission::new(OUT, output)])
    }

    /// Rendering changes nothing, so it's done again.
    async fn resume(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        self.run(ctx, input).await
    }
}

// MARK: Agents as data

/// An agent as data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub name: String,
    /// The provider the agent runs on, by name.
    pub provider: String,
    pub system: Text,
    /// Every variant infers the same input schema, the agent's hook schema.
    pub prompt: Text<Template>,
    /// The world instance the agent uses, by name; with none, it has no
    /// tools but its exits.
    pub instance: Option<String>,
    /// The exit requirement: the agent concludes with one of these, named
    /// with its arguments.
    pub exits: Vec<ExitSpec>,
    /// How many turns the agent may take; unlimited when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
}

/// A tool an agent concludes by calling.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExitSpec {
    pub name: String,
    pub description: Text,
    pub parameters: Parameters,
}

/// The arguments of [`RENDER`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RenderArgs {
    provider: String,
    prompt: Text<Template>,
}

/// The arguments of [`FACILITATOR`]: an agent but its prompt.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct FacilitatorArgs {
    agent: String,
    provider: String,
    system: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instance: Option<String>,
    exits: Vec<ExitSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_turns: Option<usize>,
}

impl AgentSpec {
    /// Returns the schema of the agent's input, which its prompt infers.
    pub fn hook(&self) -> Schema {
        self.prompt
            .values()
            .next()
            .map(Template::schema)
            .unwrap_or_default()
    }

    /// Returns the agent's outputs and what each carries: an output per
    /// exit, or `reply` without exits.
    pub fn outputs(&self) -> Vec<(String, Schema)> {
        if self.exits.is_empty() {
            vec![(REPLY.to_owned(), Facilitator::reply_schema())]
        } else {
            self.exits
                .iter()
                .map(|exit| (exit.name.clone(), exit.parameters.schema.clone()))
                .collect()
        }
    }

    /// Returns what the agent requires of its provider: tools when its
    /// world has any (`tools`) or it has exits, and structured output when
    /// it has exits.
    pub fn requirements(&self, tools: bool) -> Vec<Requirement> {
        let mut requirements = Vec::new();
        if tools || !self.exits.is_empty() {
            requirements.push(Requirement {
                capability: Capability::Tools,
                reason: Reason::Tools {
                    agent: self.name.clone(),
                },
            });
        }
        if !self.exits.is_empty() {
            requirements.push(Requirement {
                capability: Capability::StructuredOutput,
                reason: Reason::Exits {
                    agent: self.name.clone(),
                },
            });
        }
        requirements
    }

    /// Returns the agent's internal patch as data. Its terminals carry the
    /// exits' fallback descriptions; the facilitator's outputs carry those
    /// resolved for its provider.
    pub fn patch(&self) -> PatchSpec {
        let hook = self.hook();
        let render = RenderArgs {
            provider: self.provider.clone(),
            prompt: self.prompt.clone(),
        };
        let facilitator = FacilitatorArgs {
            agent: self.name.clone(),
            provider: self.provider.clone(),
            system: self.system.clone(),
            instance: self.instance.clone(),
            exits: self.exits.clone(),
            max_turns: self.max_turns,
        };
        let intrinsic = |name: &str, args: Value| {
            NodeSpec::Intrinsic(IntrinsicRef {
                name: name.to_owned(),
                args,
            })
        };
        let mut nodes = IndexMap::new();
        nodes.insert(START.into(), NodeSpec::Hook { schema: hook });
        nodes.insert("render".into(), intrinsic(RENDER, to_value(&render)));
        nodes.insert(
            "facilitator".into(),
            intrinsic(FACILITATOR, to_value(&facilitator)),
        );
        let mut edges = vec![
            edge(START, OUT, "render"),
            edge("render", OUT, "facilitator"),
        ];
        for (terminal, schema) in self.outputs() {
            edges.push(edge("facilitator", &terminal, &terminal));
            nodes.insert(terminal.into(), NodeSpec::Terminal { schema });
        }
        PatchSpec {
            name: self.name.as_str().into(),
            nodes,
            edges,
        }
    }
}

/// Returns the interface for calling patch `name`: a tool per hook, named
/// after it and taking its schema. Each tool's description is the patch's
/// `description`, or else says which hook of the patch it calls.
pub fn interface<'a>(
    name: &str,
    hooks: impl IntoIterator<Item = (&'a str, Schema)>,
    description: Option<&Text>,
) -> Interface {
    let description = |hook: &str| match description {
        Some(text) => text
            .clone()
            .try_map(|text| Ok::<_, std::convert::Infallible>(Template::literal(text)))
            .unwrap_or_else(|never| match never {}),
        None => Text::plain(Template::literal(format!(
            "Calls the `{name}` patch through its `{hook}` hook."
        ))),
    };
    Interface {
        name: format!("{PATCH_INTERFACE}{name}"),
        binding: None,
        config: None,
        instructions: None,
        tools: hooks
            .into_iter()
            .map(|(hook, schema)| ToolSpec {
                name: hook.to_owned(),
                description: description(hook),
                instructions: None,
                parameters: schema.into(),
                returns: returns(),
            })
            .collect(),
    }
}

/// An agent a patch runs: its name (`<patch>/<node>`), provider slot and
/// instance.
#[derive(Clone, Debug, PartialEq)]
pub struct Embedded {
    pub agent: String,
    pub slot: String,
    pub instance: Option<String>,
    /// Whether it can be continued: one that concludes with an exit can't.
    pub continues: bool,
}

/// Returns the agents `spec` runs, at any depth, in node order.
pub fn embedded(spec: &PatchSpec) -> Vec<Embedded> {
    let mut found = Vec::new();
    for node in spec.nodes.values() {
        match node {
            NodeSpec::Patch { patch, .. } => found.extend(embedded(patch)),
            NodeSpec::Intrinsic(source) if source.name == FACILITATOR => {
                if let Ok(args) = serde_json::from_value::<FacilitatorArgs>(source.args.clone()) {
                    found.push(Embedded {
                        agent: args.agent,
                        slot: args.provider,
                        instance: args.instance,
                        continues: args.exits.is_empty(),
                    });
                }
            }
            _ => {}
        }
    }
    found
}

/// What calling a patch returns: the terminal it reached, as `terminal`,
/// and its data, as `output`.
pub fn returns() -> Schema {
    Schema::object([("terminal", Schema::string()), ("output", Schema::any())])
}

fn edge(from: &str, output: &str, to: &str) -> ivcore::Edge {
    ivcore::Edge {
        from: from.into(),
        output: output.into(),
        to: to.into(),
    }
}

fn to_value(args: &impl Serialize) -> Value {
    serde_json::to_value(args).expect("intrinsic arguments serialize to JSON")
}

// MARK: Intrinsic factories

/// Constructs [`RENDER`]: the prompt variant for the agent's provider.
pub(crate) fn render(args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let args: RenderArgs = serde_json::from_value(args.clone())?;
    let path = &ctx.provider(&args.provider)?.path;
    let prompt = args
        .prompt
        .resolve(path)
        .ok_or_else(|| AgentError::NoVariant {
            what: "`prompt`".to_owned(),
            path: path.clone(),
        })?;
    Ok(Arc::new(Render(prompt.clone())))
}

/// Constructs [`FACILITATOR`]: resolves the agent's text for its provider
/// and instantiates its linked world for that provider.
pub(crate) fn facilitator(
    args: &Value,
    ctx: &LinkContext<'_>,
) -> anyhow::Result<Arc<dyn Intrinsic>> {
    let args: FacilitatorArgs = serde_json::from_value(args.clone())?;
    let binding = ctx.provider(&args.provider)?;
    let path = &binding.path;
    let no_variant = |what: String| AgentError::NoVariant {
        what,
        path: path.clone(),
    };
    let system = args
        .system
        .resolve(path)
        .ok_or_else(|| no_variant("`system`".to_owned()))?;
    let mut exits = Vec::with_capacity(args.exits.len());
    for exit in &args.exits {
        exits.push(ToolDefinition {
            name: exit.name.clone(),
            description: exit
                .description
                .resolve(path)
                .ok_or_else(|| no_variant(format!("exit `{}` description", exit.name)))?
                .clone(),
            parameters: exit.parameters.resolve(path).map_err(|parameter| {
                no_variant(format!("exit `{}` parameter `{parameter}`", exit.name))
            })?,
        });
    }
    let linked = match &args.instance {
        Some(name) => ctx
            .instances
            .get(name)
            .cloned()
            .ok_or_else(|| AgentError::UnknownInstance(name.clone()))?,
        None => LinkedWorld::default(),
    };
    let unbound = Unbound {
        agent: args.agent,
        provider: binding.provider.clone(),
        path: path.clone(),
        system: system.clone(),
        exits,
        max_turns: args.max_turns,
        images: binding.capabilities.contains(&Capability::Image),
        services: ctx.services.clone(),
    };
    if !linked.slot {
        return Ok(Arc::new(unbound.bind(linked.profiles.values())?));
    }
    // Whatever it's passed fits the slot's type, so binding the type finds
    // what's wrong now, but for a profile it leaves without a binding.
    let complete = |linked: &&Linked| linked.spec().check().is_ok();
    let declared = unbound.bind(linked.profiles.values().filter(complete))?;
    Ok(Arc::new(SlotFacilitator {
        signature: declared.signature(),
        unbound,
        slot: args.instance.expect("only a named instance is a slot"),
        profiles: linked
            .profiles
            .values()
            .map(|linked| linked.spec().clone())
            .collect(),
        agents: ctx.agents.clone(),
    }))
}

/// A facilitator but its world, its text resolved for its provider.
struct Unbound {
    agent: String,
    provider: Arc<dyn Provider>,
    path: ProviderPath,
    system: String,
    exits: Vec<ToolDefinition>,
    max_turns: Option<usize>,
    images: bool,
    services: Services,
}

impl Unbound {
    fn bind<'l>(
        &self,
        profiles: impl Iterator<Item = &'l Linked>,
    ) -> Result<Facilitator, AgentError> {
        let world = World {
            profiles: profiles
                .map(|linked| linked.instantiate(&self.path))
                .collect::<Result<_, _>>()?,
        };
        Facilitator::new(
            FacilitatorParts {
                agent: &self.agent,
                provider: self.provider.clone(),
                system: &self.system,
                world: &world,
                exits: self.exits.clone(),
                max_turns: self.max_turns,
                images: self.images,
            },
            self.services.clone(),
        )
    }
}

/// A facilitator whose world is whatever instance its patch is passed as
/// `slot`, seen as the slot's type declares it.
struct SlotFacilitator {
    signature: Signature,
    unbound: Unbound,
    slot: String,
    /// The type's profiles.
    profiles: Vec<ProfileSpec>,
    agents: Arc<Agents>,
}

#[async_trait]
impl Intrinsic for SlotFacilitator {
    fn signature(&self) -> Signature {
        self.signature.clone()
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let (_held, facilitator) = self.bind(&ctx)?;
        facilitator.run(ctx, input).await
    }

    async fn resume(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let (_held, facilitator) = self.bind(&ctx)?;
        facilitator.resume(ctx, input).await
    }
}

impl SlotFacilitator {
    /// Returns a facilitator using the instance passed to `ctx`'s call, to
    /// hold while the agent runs.
    fn bind(&self, ctx: &ActionContext) -> anyhow::Result<(Handle, Facilitator)> {
        let passed = self.agents.slot(ctx.root, &self.slot)?;
        if matches!(passed, Handle::Absent(_)) {
            return Ok((passed, self.unbound.bind(std::iter::empty())?));
        }
        let pinned = passed.pinned()?;
        let mut profiles = Vec::with_capacity(self.profiles.len());
        for declared in &self.profiles {
            if declared.optional && passed.lacks(&declared.name)? {
                continue;
            }
            let linked = pinned.profiles.get(&declared.name).ok_or_else(|| {
                anyhow::anyhow!(
                    "the instance passed as `{}` has no profile `{}`",
                    self.slot,
                    declared.name
                )
            })?;
            profiles.push(linked.declared_as(declared));
        }
        Ok((passed, self.unbound.bind(profiles.iter())?))
    }
}
