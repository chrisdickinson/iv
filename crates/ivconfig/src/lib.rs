//! Configuration: loads `iv.kdl` and assembles providers, worlds, and agents
//! into runnable patches.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use ivagent::tools;
use ivagent::tools::command::CommandConfig;
use ivagent::tools::fs::FsConfig;
use ivagent::{Agent, AgentError, START, Services, Template, TemplateError, ToolProfile, World};
use ivcore::schema::{Kind, Object};
use ivcore::{Patch, Schema};
use ivllm::{OpenAiCompatible, OpenAiConfig, Provider, SendReasoning, ToolDefinition};
use kdl::KdlNode;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: Option<String>,
    /// The agent the TUI opens with. Defaults to the first agent.
    pub default_agent: Option<String>,
    pub providers: IndexMap<String, ProviderConfig>,
    pub profiles: IndexMap<String, ProfileConfig>,
    pub agents: IndexMap<String, AgentConfig>,
    /// The directory relative paths are resolved against.
    pub root: PathBuf,
}

#[derive(Clone, Debug)]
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
        /// `never`, `turn` or `always`; see `SendReasoning`.
        send_reasoning: SendReasoning,
    },
}

#[derive(Clone, Debug)]
pub enum ProfileConfig {
    /// `now`.
    Time,
    /// `list_dir`, `read_file`, and `search`, confined to `root`; with
    /// `write`, also `write_file` and `edit_file`.
    Fs {
        root: PathBuf,
        write: bool,
        /// Prepended to each tool's name, e.g. `deps_` for `deps_read_file`.
        prefix: String,
    },
    /// `run`, for commands starting with one of the `allow` prefixes, e.g.
    /// `"cargo check"`. Commands run in `root` without a shell.
    Command {
        root: PathBuf,
        allow: Vec<String>,
        timeout_secs: u64,
    },
    /// One tool, named after the profile, that calls an agent: a subagent.
    Agent {
        agent: String,
        description: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub provider: String,
    pub system: String,
    /// The prompt template; the agent's input schema is inferred from it.
    pub prompt: String,
    /// The tool profiles that form the agent's world.
    pub world: Vec<String>,
    /// The exit requirement: tools the agent must conclude by calling.
    pub exits: Vec<ExitConfig>,
    pub max_turns: usize,
    /// Describes the agent to callers that use it as a tool.
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ExitConfig {
    pub name: String,
    pub description: String,
    pub parameters: Schema,
}

fn default_prompt() -> String {
    "{{message}}".to_owned()
}

fn default_max_turns() -> usize {
    16
}

fn default_timeout_secs() -> u64 {
    300
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading `{path}`: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing `{path}`: {message}")]
    Parse { path: PathBuf, message: String },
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
        let doc: kdl::KdlDocument =
            text.parse::<kdl::KdlDocument>()
                .map_err(|error| ConfigError::Parse {
                    path: path.to_owned(),
                    message: format_kdl_error(&text, &error),
                })?;
        let mut config = parse(&doc, path)?;
        config.root = path
            .parent()
            .map(Path::to_owned)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(config)
    }
}

fn format_kdl_error(input: &str, error: &kdl::KdlError) -> String {
    let mut lines = Vec::new();
    for diagnostic in error.diagnostics.iter().take(5) {
        let offset = diagnostic.span.offset();
        let line = input[..offset.min(input.len())].matches('\n').count() + 1;
        let mut message = format!(
            "line {line}: {}",
            diagnostic.message.as_deref().unwrap_or("invalid KDL")
        );
        if let Some(label) = &diagnostic.label {
            message.push_str(&format!(" ({label})"));
        }
        if let Some(help) = &diagnostic.help {
            message.push_str(&format!(": {help}"));
        }
        lines.push(message);
    }
    if lines.is_empty() {
        "invalid KDL document".to_owned()
    } else {
        let mut message = lines.join("; ");
        if error.diagnostics.len() > 5 {
            message.push_str(&format!(
                " (and {} more diagnostics)",
                error.diagnostics.len() - 5
            ));
        }
        message
    }
}

fn parse(doc: &kdl::KdlDocument, path: &Path) -> Result<Config, ConfigError> {
    let mut database_url = None;
    let mut default_agent = None;
    let mut providers = IndexMap::new();
    let mut profiles = IndexMap::new();
    let mut agents = IndexMap::new();
    for node in doc.nodes() {
        match node.name().value() {
            "database_url" => database_url = Some(arg_string(node, 0, path)?),
            "default_agent" => default_agent = Some(arg_string(node, 0, path)?),
            "provider" => {
                let name = arg_string(node, 0, path)?;
                providers.insert(name.clone(), parse_provider(node, &name, path)?);
            }
            "profile" => {
                let name = arg_string(node, 0, path)?;
                profiles.insert(name.clone(), parse_profile(node, &name, path)?);
            }
            "agent" => {
                let name = arg_string(node, 0, path)?;
                agents.insert(name.clone(), parse_agent(node, &name, path)?);
            }
            other => {
                return Err(ConfigError::Parse {
                    path: path.to_owned(),
                    message: format!("unknown top-level node `{other}`"),
                });
            }
        }
    }
    Ok(Config {
        database_url,
        default_agent,
        providers,
        profiles,
        agents,
        root: PathBuf::new(),
    })
}

fn arg_string(node: &KdlNode, index: usize, path: &Path) -> Result<String, ConfigError> {
    let value = node.entries().get(index).map(|entry| entry.value());
    match value.and_then(|value| value.as_string()) {
        Some(text) => Ok(text.to_owned()),
        None => Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!(
                "node `{}` is missing a string argument at position {index}",
                node.name().value()
            ),
        }),
    }
}

fn child<'a>(node: &'a KdlNode, key: &str) -> Option<&'a KdlNode> {
    let mut found = None;
    for candidate in node.iter_children() {
        if candidate.name().value() == key {
            found = Some(candidate);
        }
    }
    found
}

fn children_named<'a>(node: &'a KdlNode, key: &str) -> Vec<&'a KdlNode> {
    node.iter_children()
        .filter(|candidate| candidate.name().value() == key)
        .collect()
}

fn child_arg0<'a>(
    child: &'a KdlNode,
    path: &Path,
    what: &str,
) -> Result<&'a kdl::KdlValue, ConfigError> {
    match child.entries().first().map(|entry| entry.value()) {
        Some(value) => Ok(value),
        None => Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!("node `{what}` is missing its argument"),
        }),
    }
}

fn prop<'a>(
    node: &'a KdlNode,
    key: &str,
    path: &Path,
) -> Result<Option<&'a kdl::KdlValue>, ConfigError> {
    match child(node, key) {
        None => Ok(None),
        Some(candidate) => child_arg0(candidate, path, key).map(Some),
    }
}

fn prop_string(node: &KdlNode, key: &str, path: &Path) -> Result<Option<String>, ConfigError> {
    let Some(value) = prop(node, key, path)? else {
        return Ok(None);
    };
    value
        .as_string()
        .map(|text| Some(text.to_owned()))
        .ok_or_else(|| ConfigError::Parse {
            path: path.to_owned(),
            message: format!("node `{key}` must be a string argument"),
        })
}

fn required_string(node: &KdlNode, key: &str, path: &Path) -> Result<String, ConfigError> {
    prop_string(node, key, path)?.ok_or_else(|| ConfigError::Parse {
        path: path.to_owned(),
        message: format!("missing required node `{key}`"),
    })
}

fn prop_bool(node: &KdlNode, key: &str, path: &Path) -> Result<Option<bool>, ConfigError> {
    let Some(value) = prop(node, key, path)? else {
        return Ok(None);
    };
    value.as_bool().map(Some).ok_or_else(|| ConfigError::Parse {
        path: path.to_owned(),
        message: format!("node `{key}` must be a boolean argument"),
    })
}

fn prop_int<T>(node: &KdlNode, key: &str, path: &Path) -> Result<Option<T>, ConfigError>
where
    T: TryFrom<i128>,
{
    let Some(value) = prop(node, key, path)? else {
        return Ok(None);
    };
    value
        .as_integer()
        .and_then(|i| T::try_from(i).ok())
        .map(Some)
        .ok_or_else(|| ConfigError::Parse {
            path: path.to_owned(),
            message: format!("node `{key}` must be a non-negative integer argument"),
        })
}

fn prop_f32(node: &KdlNode, key: &str, path: &Path) -> Result<Option<f32>, ConfigError> {
    let Some(value) = prop(node, key, path)? else {
        return Ok(None);
    };
    value
        .as_float()
        .map(|f| Some(f as f32))
        .ok_or_else(|| ConfigError::Parse {
            path: path.to_owned(),
            message: format!("node `{key}` must be a number argument"),
        })
}

fn prop_strings(node: &KdlNode, key: &str, path: &Path) -> Result<Vec<String>, ConfigError> {
    children_named(node, key)
        .iter()
        .map(|candidate| {
            child_arg0(candidate, path, key).and_then(|value| {
                value
                    .as_string()
                    .map(str::to_owned)
                    .ok_or_else(|| ConfigError::Parse {
                        path: path.to_owned(),
                        message: format!("node `{key}` must be a string argument"),
                    })
            })
        })
        .collect()
}

fn parse_provider(node: &KdlNode, name: &str, path: &Path) -> Result<ProviderConfig, ConfigError> {
    for child in node.iter_children() {
        match child.name().value() {
            "kind" | "base_url" | "model" | "api_key_env" | "max_tokens" | "temperature"
            | "reasoning_effort" | "send_reasoning" => {}
            other => {
                return Err(ConfigError::Parse {
                    path: path.to_owned(),
                    message: format!("provider `{name}` has unknown child node `{other}`"),
                });
            }
        }
    }
    let kind = required_string(node, "kind", path)?;
    match kind.as_str() {
        "openai" => Ok(ProviderConfig::Openai {
            base_url: required_string(node, "base_url", path)?,
            model: required_string(node, "model", path)?,
            api_key_env: prop_string(node, "api_key_env", path)?,
            max_tokens: prop_int::<u32>(node, "max_tokens", path)?,
            temperature: prop_f32(node, "temperature", path)?,
            reasoning_effort: prop_string(node, "reasoning_effort", path)?,
            send_reasoning: match prop_string(node, "send_reasoning", path)?.as_deref() {
                None | Some("never") => SendReasoning::Never,
                Some("turn") => SendReasoning::Turn,
                Some("always") => SendReasoning::Always,
                Some(other) => {
                    return Err(ConfigError::Parse {
                        path: path.to_owned(),
                        message: format!(
                            "provider `{name}`: `send_reasoning` must be \"never\", \"turn\" or \
                             \"always\", not `{other}`"
                        ),
                    });
                }
            },
        }),
        other => Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!("provider `{name}` has unknown kind `{other}`"),
        }),
    }
}

fn parse_profile(node: &KdlNode, name: &str, path: &Path) -> Result<ProfileConfig, ConfigError> {
    for child in node.iter_children() {
        match child.name().value() {
            "kind" | "root" | "write" | "prefix" | "allow" | "timeout_secs" | "agent"
            | "description" => {}
            other => {
                return Err(ConfigError::Parse {
                    path: path.to_owned(),
                    message: format!("profile `{name}` has unknown child node `{other}`"),
                });
            }
        }
    }
    let kind = required_string(node, "kind", path)?;
    match kind.as_str() {
        "time" => Ok(ProfileConfig::Time),
        "fs" => Ok(ProfileConfig::Fs {
            root: PathBuf::from(required_string(node, "root", path)?),
            write: prop_bool(node, "write", path)?.unwrap_or(false),
            prefix: prop_string(node, "prefix", path)?.unwrap_or_default(),
        }),
        "command" => {
            let allow = prop_strings(node, "allow", path)?;
            Ok(ProfileConfig::Command {
                root: PathBuf::from(required_string(node, "root", path)?),
                allow,
                timeout_secs: prop_int::<u64>(node, "timeout_secs", path)?
                    .unwrap_or_else(default_timeout_secs),
            })
        }
        "agent" => Ok(ProfileConfig::Agent {
            agent: required_string(node, "agent", path)?,
            description: prop_string(node, "description", path)?,
        }),
        other => Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!("profile `{name}` has unknown kind `{other}`"),
        }),
    }
}

fn parse_agent(node: &KdlNode, name: &str, path: &Path) -> Result<AgentConfig, ConfigError> {
    let mut exits = Vec::new();
    for child in node.iter_children() {
        match child.name().value() {
            "exit" => exits.push(parse_exit(child, name, path)?),
            "provider" | "system" | "prompt" | "world" | "max_turns" | "description" => {}
            other => {
                return Err(ConfigError::Parse {
                    path: path.to_owned(),
                    message: format!("agent `{name}` has unknown child node `{other}`"),
                });
            }
        }
    }
    let world = prop_strings(node, "world", path)?;
    Ok(AgentConfig {
        provider: required_string(node, "provider", path)?,
        system: prop_string(node, "system", path)?.unwrap_or_default(),
        prompt: prop_string(node, "prompt", path)?.unwrap_or_else(default_prompt),
        world,
        exits,
        max_turns: prop_int::<usize>(node, "max_turns", path)?.unwrap_or_else(default_max_turns),
        description: prop_string(node, "description", path)?,
    })
}

fn parse_exit(node: &KdlNode, agent: &str, path: &Path) -> Result<ExitConfig, ConfigError> {
    let name = arg_string(node, 0, path)?;
    for child in node.iter_children() {
        match child.name().value() {
            "description" | "param" => {}
            other => {
                return Err(ConfigError::Parse {
                    path: path.to_owned(),
                    message: format!(
                        "agent `{agent}` exit `{name}` has unknown child node `{other}`"
                    ),
                });
            }
        }
    }
    let description = prop_string(node, "description", path)?.unwrap_or_default();
    let params = parse_param_children(node, agent, &name, path)?;
    let parameters = object_schema(params);
    Ok(ExitConfig {
        name,
        description,
        parameters,
    })
}

struct Param {
    name: String,
    schema: Schema,
    optional: bool,
}

fn parse_param_children(
    node: &KdlNode,
    agent: &str,
    exit: &str,
    path: &Path,
) -> Result<Vec<Param>, ConfigError> {
    let mut params = Vec::new();
    for child in node.iter_children() {
        if child.name().value() != "param" {
            continue;
        }
        params.push(parse_param(child, agent, exit, path)?);
    }
    Ok(params)
}

fn parse_param(node: &KdlNode, agent: &str, exit: &str, path: &Path) -> Result<Param, ConfigError> {
    let mut args = Vec::new();
    let mut description = None;
    let mut optional = false;
    let mut items: Option<String> = None;
    for entry in node.entries() {
        match entry.name() {
            Some(key) => {
                match key.value() {
                    "description" => {
                        description = Some(entry.value().as_string().ok_or_else(|| ConfigError::Parse {
                        path: path.to_owned(),
                        message: format!("agent `{agent}` exit `{exit}` param: `description=` must be a string"),
                    })?.to_owned());
                    }
                    "optional" => {
                        optional = entry.value().as_bool().ok_or_else(|| ConfigError::Parse {
                            path: path.to_owned(),
                            message: format!(
                                "agent `{agent}` exit `{exit}` param: `optional=` must be a boolean"
                            ),
                        })?;
                    }
                    "items" => {
                        items = Some(entry.value().as_string().ok_or_else(|| ConfigError::Parse {
                        path: path.to_owned(),
                        message: format!("agent `{agent}` exit `{exit}` param: `items=` must be a string"),
                    })?.to_owned());
                    }
                    other => {
                        return Err(ConfigError::Parse {
                            path: path.to_owned(),
                            message: format!(
                                "agent `{agent}` exit `{exit}` param has unknown property `{other}`"
                            ),
                        });
                    }
                }
            }
            None => args.push(entry.value().clone()),
        }
    }
    if args.len() != 2 {
        return Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!("agent `{agent}` exit `{exit}` param must have a name and a type"),
        });
    }
    let name = args[0].as_string().ok_or_else(|| ConfigError::Parse {
        path: path.to_owned(),
        message: format!("agent `{agent}` exit `{exit}` param must have a string name"),
    })?;
    let type_name = args[1].as_string().ok_or_else(|| ConfigError::Parse {
        path: path.to_owned(),
        message: format!("agent `{agent}` exit `{exit}` param `{name}` must have a string type"),
    })?;
    for child in node.iter_children() {
        if child.name().value() != "param" {
            return Err(ConfigError::Parse {
                path: path.to_owned(),
                message: format!(
                    "agent `{agent}` exit `{exit}` param `{name}` has unknown child node `{}`",
                    child.name().value()
                ),
            });
        }
    }
    let mut schema = build_type(type_name, items.as_deref(), node, agent, exit, path)?;
    if let Some(description) = description {
        schema = schema.describe(description);
    }
    Ok(Param {
        name: name.to_owned(),
        schema,
        optional,
    })
}

fn build_type(
    type_name: &str,
    items: Option<&str>,
    node: &KdlNode,
    agent: &str,
    exit: &str,
    path: &Path,
) -> Result<Schema, ConfigError> {
    let error = |message: String| ConfigError::Parse {
        path: path.to_owned(),
        message: format!("agent `{agent}` exit `{exit}` param: {message}"),
    };
    match type_name {
        "string" => Ok(Schema::string()),
        "integer" => Ok(Schema::integer()),
        "number" => Ok(Schema::number()),
        "boolean" => Ok(Schema::boolean()),
        "array" => {
            let items = items.ok_or_else(|| error("array param is missing `items=`".to_owned()))?;
            let element = match items {
                "string" => Schema::string(),
                "integer" => Schema::integer(),
                "number" => Schema::number(),
                "boolean" => Schema::boolean(),
                "object" => object_schema(parse_param_children(node, agent, exit, path)?),
                other => {
                    return Err(error(format!(
                        "array param `items=` must be a scalar type or \"object\", found `{other}`"
                    )));
                }
            };
            Ok(Schema::array(element))
        }
        "object" => Ok(object_schema(parse_param_children(
            node, agent, exit, path,
        )?)),
        other => Err(error(format!(
            "unknown param type `{other}` (expected string, integer, number, boolean, array or object)"
        ))),
    }
}

fn object_schema(params: Vec<Param>) -> Schema {
    let mut properties = IndexMap::new();
    let mut required = IndexSet::new();
    for param in params {
        if !param.optional {
            required.insert(param.name.clone());
        }
        properties.insert(param.name, param.schema);
    }
    Schema {
        description: None,
        kind: Kind::Object(Object {
            properties,
            required,
            closed: true,
        }),
    }
}

impl Config {
    /// Resolves a configured path: `~/` is the home directory, and other
    /// relative paths are relative to the configuration file.
    pub fn resolve(&self, path: &Path) -> PathBuf {
        if let Ok(rest) = path.strip_prefix("~")
            && let Some(home) = std::env::var_os("HOME")
        {
            return PathBuf::from(home).join(rest);
        }
        self.root.join(path)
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
            send_reasoning,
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
                    send_reasoning: *send_reasoning,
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
            ProfileConfig::Fs {
                root,
                write,
                prefix,
            } => Ok(tools::fs::profile(
                name,
                FsConfig {
                    root: self.config.resolve(root),
                    write: *write,
                    prefix: prefix.clone(),
                },
            )),
            ProfileConfig::Command {
                root,
                allow,
                timeout_secs,
            } => Ok(tools::command::profile(
                name,
                CommandConfig {
                    root: self.config.resolve(root),
                    allow: allow
                        .iter()
                        .map(|prefix| prefix.split_whitespace().map(str::to_owned).collect())
                        .collect(),
                    timeout: Duration::from_secs(*timeout_secs),
                },
            )),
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

#[cfg(test)]
mod tests {
    use super::*;
    use ivcore::schema::{Kind, Object};

    fn parse_exit_text(text: &str) -> Result<ExitConfig, ConfigError> {
        let doc: kdl::KdlDocument = text.parse().unwrap();
        let node = doc.nodes().first().expect("one exit node");
        parse_exit(node, "agent", Path::new("iv.kdl"))
    }

    fn object_of(schema: &Schema) -> &Object {
        match &schema.kind {
            Kind::Object(object) => object,
            other => panic!("expected an object schema, found {other:?}"),
        }
    }

    #[test]
    fn test_required_and_optional_params() {
        let exit = parse_exit_text(
            r#"
exit report {
    param answer "string" description="The answer."
    param note "string" optional=#true
}
"#,
        )
        .unwrap();
        let object = object_of(&exit.parameters);
        assert!(object.required.contains("answer"));
        assert!(!object.required.contains("note"));
        assert!(object.properties.contains_key("answer"));
        assert!(object.properties.contains_key("note"));
        assert_eq!(
            object.properties["answer"].description.as_deref(),
            Some("The answer.")
        );
    }

    #[test]
    fn test_object_param_with_nested_params() {
        let exit = parse_exit_text(
            r#"
exit report {
    param meta "object" {
        param name "string"
        param count "integer" optional=#true
    }
}
"#,
        )
        .unwrap();
        let object = object_of(&exit.parameters);
        let nested = object_of(&object.properties["meta"]);
        assert!(nested.required.contains("name"));
        assert!(!nested.required.contains("count"));
        assert_eq!(nested.properties["count"].kind, Kind::Integer);
    }

    #[test]
    fn test_array_param_with_object_items() {
        let exit = parse_exit_text(
            r#"
exit report {
    param items "array" items="object" {
        param id "string"
    }
}
"#,
        )
        .unwrap();
        let object = object_of(&exit.parameters);
        match &object.properties["items"].kind {
            Kind::Array(element) => {
                let nested = object_of(element);
                assert!(nested.required.contains("id"));
            }
            other => panic!("expected an array schema, found {other:?}"),
        }
    }

    #[test]
    fn test_unknown_type_is_an_error() {
        let error = parse_exit_text(
            r#"
exit report {
    param x "wat"
}
"#,
        )
        .unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }));
    }
}
