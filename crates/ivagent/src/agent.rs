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
    Signature,
};
use ivllm::{Provider, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Services;
use crate::facilitator::{Facilitator, FacilitatorParts, REPLY};
use crate::image::{Capability, Reason, Requirement};
use crate::interface::{ProfileError, Rename};
use crate::link::LinkContext;
use crate::template::Template;
use crate::text::{Parameters, ProviderPath, Text};
use crate::tools;
use crate::world::{DuplicateTool, ToolProfile, World};

/// The hook every agent is entered through.
pub const START: &str = "start";
/// The intrinsic that renders an agent's prompt.
pub const RENDER: &str = "iv:render";
/// The intrinsic that drives an agent's conversation.
pub const FACILITATOR: &str = "iv:facilitator";

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    DuplicateTool(#[from] DuplicateTool),
    #[error("exit tool `{0}` shadows a tool in the agent's world")]
    ShadowedExit(String),
    #[error("unknown provider `{0}`")]
    UnknownProvider(String),
    #[error("unknown world `{0}`")]
    UnknownWorld(String),
    #[error("world `{world}` uses profile `{profile}`, which isn't linked")]
    UnknownProfile { world: String, profile: String },
    #[error("unknown agent `{0}`")]
    UnknownAgent(String),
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
    pub max_turns: usize,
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
        Ok(vec![Emission::new(OUT, json!({"prompt": prompt}))])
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
    /// The world the agent uses, by name; with none, it has no tools but its
    /// exits.
    pub world: Option<String>,
    /// The exit requirement: the agent concludes with one of these, named
    /// with its arguments.
    pub exits: Vec<ExitSpec>,
    pub max_turns: usize,
}

/// One item of a world.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorldEntry {
    /// A profile's tools, renamed by `rename` for this use.
    Profile {
        profile: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rename: Option<Rename>,
    },
    /// One tool that calls an agent, making it a subagent. The tool is named
    /// after the agent unless `name` is given.
    Agent {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<Text>,
    },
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
    world: Option<String>,
    exits: Vec<ExitSpec>,
    max_turns: usize,
}

impl AgentSpec {
    /// Returns what the agent requires of its provider: tools when it has
    /// any, and structured output when it has exits. `world` is the world
    /// it uses.
    pub fn requirements(&self, world: &[WorldEntry]) -> Vec<Requirement> {
        let mut requirements = Vec::new();
        if !world.is_empty() || !self.exits.is_empty() {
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
        let hook = self
            .prompt
            .values()
            .next()
            .map(Template::schema)
            .unwrap_or_default();
        let render = RenderArgs {
            provider: self.provider.clone(),
            prompt: self.prompt.clone(),
        };
        let facilitator = FacilitatorArgs {
            agent: self.name.clone(),
            provider: self.provider.clone(),
            system: self.system.clone(),
            world: self.world.clone(),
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
        let terminals = if self.exits.is_empty() {
            vec![(REPLY.to_owned(), Facilitator::reply_schema())]
        } else {
            self.exits
                .iter()
                .map(|exit| (exit.name.clone(), exit.parameters.schema.clone()))
                .collect()
        };
        for (terminal, schema) in terminals {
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
    let world = args
        .world
        .as_ref()
        .map(|name| {
            ctx.worlds
                .get(name)
                .map(|world| (name, world))
                .ok_or_else(|| AgentError::UnknownWorld(name.clone()))
        })
        .transpose()?;
    let entries = world.map_or(&[][..], |(_, world)| &world.entries[..]);
    let mut profiles: Vec<ToolProfile> = Vec::with_capacity(entries.len());
    for entry in entries {
        profiles.push(match entry {
            WorldEntry::Profile { profile, rename } => {
                let (name, world) = world.expect("only a world has entries");
                world
                    .profiles
                    .get(profile)
                    .ok_or_else(|| AgentError::UnknownProfile {
                        world: name.clone(),
                        profile: profile.clone(),
                    })?
                    .instantiate(rename.as_ref(), path)
                    .map_err(AgentError::from)?
            }
            WorldEntry::Agent {
                agent,
                name,
                description,
            } => {
                let description = match description {
                    Some(text) => text
                        .resolve(path)
                        .ok_or_else(|| no_variant(format!("the description of agent `{agent}`")))?
                        .clone(),
                    None => format!("Delegates to the `{agent}` agent."),
                };
                let tool = name.as_deref().unwrap_or(agent);
                tools::patch::agent(tool, description, ctx.agents, agent, START.into())
                    .ok_or_else(|| AgentError::UnknownAgent(agent.clone()))?
            }
        });
    }
    let world = World { profiles };
    let facilitator = Facilitator::new(
        FacilitatorParts {
            agent: &args.agent,
            provider: binding.provider.clone(),
            system,
            world: &world,
            exits,
            max_turns: args.max_turns,
        },
        ctx.services.clone(),
    )?;
    Ok(Arc::new(facilitator))
}
