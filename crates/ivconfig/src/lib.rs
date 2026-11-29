//! Configuration: loads `iv.toml` and assembles providers, worlds, and agents
//! into runnable patches.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivagent::tools;
use ivagent::{Agent, AgentError, START, Services, Template, TemplateError, ToolProfile, World};
use ivcore::{Patch, Schema};
use ivllm::{OpenAiCompatible, OpenAiConfig, Provider, ToolDefinition};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub database_url: Option<String>,
    /// The agent the TUI opens with. Defaults to the first agent.
    pub default_agent: Option<String>,
    #[serde(default)]
    pub providers: IndexMap<String, ProviderConfig>,
    #[serde(default)]
    pub profiles: IndexMap<String, ProfileConfig>,
    #[serde(default)]
    pub agents: IndexMap<String, AgentConfig>,
    /// The directory relative paths are resolved against.
    #[serde(skip)]
    pub root: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderConfig {
    /// An OpenAI-compatible chat completions API, e.g. LM Studio.
    Openai {
        base_url: String,
        model: String,
        /// The environment variable holding the API key, if one is needed.
        /// Keys never appear in configuration or persisted state.
        api_key_env: Option<String>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        reasoning_effort: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProfileConfig {
    /// `now`.
    Time,
    /// `list_dir` and `read_file`, confined to `root`.
    Fs { root: PathBuf },
    /// One tool, named after the profile, that calls an agent: a subagent.
    Agent {
        agent: String,
        description: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub provider: String,
    #[serde(default)]
    pub system: String,
    /// The prompt template; the agent's input schema is inferred from it.
    #[serde(default = "default_prompt")]
    pub prompt: String,
    /// The tool profiles that form the agent's world.
    #[serde(default)]
    pub world: Vec<String>,
    /// The exit requirement: tools the agent must conclude by calling.
    #[serde(default)]
    pub exits: Vec<ExitConfig>,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
    /// Describes the agent to callers that use it as a tool.
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub parameters: Schema,
}

fn default_prompt() -> String {
    "{{message}}".to_owned()
}

fn default_max_turns() -> usize {
    16
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading `{path}`: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing `{path}`: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("no agents are configured")]
    NoAgents,
    #[error("unknown agent `{0}`")]
    UnknownAgent(String),
    #[error("agent `{agent}` uses unknown provider `{provider}`")]
    UnknownProvider { agent: String, provider: String },
    #[error("agent `{agent}` uses unknown profile `{profile}`")]
    UnknownProfile { agent: String, profile: String },
    #[error("provider `{provider}` reads its API key from `{var}`, which is not set")]
    MissingKey { provider: String, var: String },
    #[error("agent `{agent}` has an invalid prompt: {source}")]
    Template {
        agent: String,
        source: TemplateError,
    },
    #[error("agents call each other in a cycle: {0}")]
    Cycle(String),
    #[error("agent `{agent}`: {source}")]
    Agent { agent: String, source: AgentError },
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        let mut config: Config = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })?;
        config.root = path
            .parent()
            .map(Path::to_owned)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(config)
    }
}

/// The agents a configuration describes, built into patches.
#[derive(Debug)]
pub struct Runtime {
    pub agents: IndexMap<String, Arc<Patch>>,
    pub default_agent: String,
}

/// Builds every configured agent. Agents used as tools by other agents are
/// built first; cycles are rejected.
pub fn assemble(config: &Config, services: &Services) -> Result<Runtime, ConfigError> {
    let mut providers: IndexMap<&str, Arc<dyn Provider>> = IndexMap::new();
    for (name, provider) in &config.providers {
        providers.insert(name, build_provider(name, provider)?);
    }
    let mut assembler = Assembler {
        config,
        services,
        providers,
        built: IndexMap::new(),
        visiting: IndexSet::new(),
    };
    for name in config.agents.keys() {
        assembler.agent(name)?;
    }
    let default_agent = match &config.default_agent {
        Some(name) if assembler.built.contains_key(name) => name.clone(),
        Some(name) => return Err(ConfigError::UnknownAgent(name.clone())),
        None => config
            .agents
            .keys()
            .next()
            .cloned()
            .ok_or(ConfigError::NoAgents)?,
    };
    // Report agents in configuration order rather than build order.
    let mut agents = IndexMap::new();
    for name in config.agents.keys() {
        agents.insert(name.clone(), assembler.built[name].clone());
    }
    Ok(Runtime {
        agents,
        default_agent,
    })
}

fn build_provider(name: &str, config: &ProviderConfig) -> Result<Arc<dyn Provider>, ConfigError> {
    match config {
        ProviderConfig::Openai {
            base_url,
            model,
            api_key_env,
            max_tokens,
            temperature,
            reasoning_effort,
        } => {
            let api_key = match api_key_env {
                None => None,
                Some(var) => Some(std::env::var(var).map_err(|_| ConfigError::MissingKey {
                    provider: name.to_owned(),
                    var: var.clone(),
                })?),
            };
            Ok(Arc::new(OpenAiCompatible::new(
                name,
                OpenAiConfig {
                    base_url: base_url.clone(),
                    model: model.clone(),
                    api_key,
                    max_tokens: *max_tokens,
                    temperature: *temperature,
                    reasoning_effort: reasoning_effort.clone(),
                },
            )))
        }
    }
}

struct Assembler<'a> {
    config: &'a Config,
    services: &'a Services,
    providers: IndexMap<&'a str, Arc<dyn Provider>>,
    built: IndexMap<String, Arc<Patch>>,
    visiting: IndexSet<String>,
}

impl Assembler<'_> {
    fn agent(&mut self, name: &str) -> Result<Arc<Patch>, ConfigError> {
        if let Some(patch) = self.built.get(name) {
            return Ok(patch.clone());
        }
        if !self.visiting.insert(name.to_owned()) {
            let mut chain: Vec<&str> = self.visiting.iter().map(String::as_str).collect();
            chain.push(name);
            return Err(ConfigError::Cycle(chain.join(" -> ")));
        }
        let config = self
            .config
            .agents
            .get(name)
            .ok_or_else(|| ConfigError::UnknownAgent(name.to_owned()))?;
        let provider = self
            .providers
            .get(config.provider.as_str())
            .cloned()
            .ok_or_else(|| ConfigError::UnknownProvider {
                agent: name.to_owned(),
                provider: config.provider.clone(),
            })?;
        let prompt: Template = config
            .prompt
            .parse()
            .map_err(|source| ConfigError::Template {
                agent: name.to_owned(),
                source,
            })?;
        let mut profiles = Vec::with_capacity(config.world.len());
        for profile in &config.world {
            profiles.push(self.profile(name, profile)?);
        }
        let agent = Agent {
            name: name.to_owned(),
            provider,
            system: config.system.clone(),
            prompt,
            world: World { profiles },
            exits: config
                .exits
                .iter()
                .map(|exit| ToolDefinition {
                    name: exit.name.clone(),
                    description: exit.description.clone(),
                    parameters: exit.parameters.clone(),
                })
                .collect(),
            max_turns: config.max_turns,
        };
        let patch = agent
            .build(self.services.clone())
            .map_err(|source| ConfigError::Agent {
                agent: name.to_owned(),
                source,
            })?;
        self.visiting.shift_remove(name);
        self.built.insert(name.to_owned(), patch.clone());
        Ok(patch)
    }

    fn profile(&mut self, agent: &str, name: &str) -> Result<ToolProfile, ConfigError> {
        let unknown = || ConfigError::UnknownProfile {
            agent: agent.to_owned(),
            profile: name.to_owned(),
        };
        match self.config.profiles.get(name).ok_or_else(unknown)? {
            ProfileConfig::Time => Ok(tools::time::profile(name)),
            ProfileConfig::Fs { root } => Ok(tools::fs::profile(name, self.config.root.join(root))),
            ProfileConfig::Agent {
                agent: callee,
                description,
            } => {
                let patch = self.agent(callee)?;
                let description = description
                    .clone()
                    .or_else(|| self.config.agents[callee.as_str()].description.clone())
                    .unwrap_or_else(|| format!("Delegates to the `{callee}` agent."));
                tools::patch::profile(name, description, patch, START.into()).ok_or_else(unknown)
            }
        }
    }
}
