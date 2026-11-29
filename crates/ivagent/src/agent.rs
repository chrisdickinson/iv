//! Agents: actions defined by the internal patch
//! `start → render → facilitator → Terminal Actions`.

use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, BuildError, Emission, Intrinsic, OUT, Patch, Signature};
use ivllm::{Provider, ToolDefinition};
use serde_json::{Value, json};

use crate::Services;
use crate::facilitator::Facilitator;
use crate::template::Template;
use crate::world::{DuplicateTool, World};

/// The hook every agent is entered through.
pub const START: &str = "start";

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

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    DuplicateTool(#[from] DuplicateTool),
    #[error("exit tool `{0}` shadows a tool in the agent's world")]
    ShadowedExit(String),
    #[error(transparent)]
    Build(#[from] BuildError),
}

impl Agent {
    /// Builds the agent's internal patch.
    pub fn build(self, services: Services) -> Result<Arc<Patch>, AgentError> {
        let (spec, binding) = self.world.bind()?;
        if let Some(exit) = self
            .exits
            .iter()
            .find(|exit| spec.find(&exit.name).is_some())
        {
            return Err(AgentError::ShadowedExit(exit.name.clone()));
        }
        // The context is the system prompt plus every profile's instructions.
        let system = std::iter::once(self.system.as_str())
            .chain(spec.instructions.iter().map(String::as_str))
            .map(str::trim)
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let facilitator = Facilitator {
            agent: self.name.as_str().into(),
            provider: self.provider,
            system,
            spec,
            binding,
            exits: self.exits,
            max_turns: self.max_turns,
            services,
        };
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
