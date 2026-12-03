//! Configuration: builds `iv.kdl` into an image, and loads `runner.kdl`, the
//! deployment an image is linked against.
//!
//! `iv.kdl` says what the harness is. A profile names an interface, from the
//! prelude (`std.kdl`) or the document; a world names the profiles and
//! agents it offers; an agent names a provider slot and the world it uses
//! (`using`, or an inline `world { }` named after the agent). The [`build`]
//! validates the graph and emits an [`Image`]. `runner.kdl` says where the
//! harness runs: the provider filling each slot, MCP servers implementing
//! interfaces (`implement`), the database, and the root relative profile
//! paths resolve against.
//!
//! A profile's parameters split the same way. Its *binding* (`binding { }`
//! in `iv.kdl`) is build-time parameterization, baked into the image and
//! visible to model-facing text. Its *configuration* is supplied when the
//! runner links the image: `profile <name> { }` in `runner.kdl` configures
//! it in every world, and `world <name> { profile <name> { } }` in one,
//! over that. Each interface declares which of its keys are which. A
//! world's `implement <profile> { }` implements one of its profiles with an
//! MCP server.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivagent::interface::ProfileError;
use ivagent::mcp::{McpServer, Transport};
use ivagent::{
    AgentSpec, Capability, Deployment, ExitSpec, Image, ImageAgent, ImageProfile, Interface,
    LinkFailure, ProfileConfig, ProfileSpec, ProviderBinding, ProviderPath, Registry, Runtime,
    Services, Slot, Template, Text, WorldEntry,
};
use ivllm::{
    Anthropic, AnthropicConfig, Bedrock, BedrockConfig, OpenAiCompatible, OpenAiConfig, Provider,
    SendReasoning,
};

mod parse;

/// What the harness is: `iv.kdl`, parsed.
#[derive(Clone, Debug)]
pub struct Config {
    /// The agent the TUI opens with. Defaults to the first agent.
    pub default_agent: Option<String>,
    /// Provider requirement slots, with the requirements they declare.
    pub slots: IndexMap<String, Slot>,
    /// The prelude's interfaces, then the document's.
    pub interfaces: IndexMap<String, Arc<Interface>>,
    pub profiles: IndexMap<String, ProfileSpec>,
    /// Top-level worlds, then agents' inline ones. An agent entry's
    /// description is its `description=` override, if any.
    pub worlds: IndexMap<String, Vec<WorldEntry>>,
    pub agents: IndexMap<String, AgentConfig>,
}

#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// The provider slot the agent runs on.
    pub provider: String,
    pub system: Text,
    /// The prompt template; the agent's input schema is inferred from it,
    /// and every variant infers the same one.
    pub prompt: Text<Template>,
    /// The world the agent uses, by name.
    pub world: Option<String>,
    /// The exit requirement: tools the agent must conclude by calling.
    pub exits: Vec<ExitSpec>,
    pub max_turns: usize,
    /// Describes the agent to callers that use it as a tool, resolved for
    /// each caller's provider.
    pub description: Option<Text>,
}

/// Where the harness runs: `runner.kdl`, parsed.
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub database_url: Option<String>,
    /// The directory relative paths in profile config resolve against.
    pub root: PathBuf,
    /// Providers by the slot each fills.
    pub providers: IndexMap<String, ProviderConfig>,
    /// MCP servers by the interface each implements, in place of any
    /// built-in implementation.
    pub implementations: IndexMap<String, Transport>,
    /// Configuration by profile and world; see
    /// [`RunnerConfig::profile_config`].
    pub(crate) profiles: parse::RunnerProfiles,
}

#[derive(Clone, Debug)]
pub struct ProviderConfig {
    /// Selects text variants for agents bound to this provider. With none,
    /// only fallbacks apply.
    pub path: ProviderPath,
    /// What the provider can do, checked against its slot's requirements.
    pub capabilities: IndexSet<Capability>,
    pub kind: ProviderKind,
}

#[derive(Clone, Debug)]
pub enum ProviderKind {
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
    /// Anthropic's Messages API.
    Anthropic {
        base_url: String,
        model: String,
        /// The environment variable holding the API key; by default
        /// `ANTHROPIC_API_KEY`.
        api_key_env: String,
        max_tokens: u32,
        effort: Option<String>,
        /// Whether declined requests are retried on a fallback model.
        fallbacks: bool,
    },
    /// Amazon Bedrock's Converse API. Credentials come from the standard AWS
    /// chain (environment, profile, SSO, instance metadata).
    Bedrock {
        /// A model ID or inference profile.
        model: String,
        region: Option<String>,
        /// The AWS profile to load.
        profile: Option<String>,
        max_tokens: Option<u32>,
        effort: Option<String>,
        /// Model-specific request fields, e.g. `thinking`.
        additional_model_request_fields: Option<serde_json::Value>,
        /// Whether requests mark cache points.
        cache: bool,
    },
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
    #[error("world `{world}` uses unknown agent `{callee}`")]
    UnknownCallee { world: String, callee: String },
    #[error("agent `{agent}` uses unknown provider slot `{slot}`")]
    UnknownSlot { agent: String, slot: String },
    #[error("agent `{agent}` uses unknown world `{world}`")]
    UnknownWorld { agent: String, world: String },
    #[error("world `{world}` uses unknown profile `{profile}`")]
    UnknownProfile { world: String, profile: String },
    #[error("world `{world}` has two tools named `{tool}`")]
    DuplicateTool { world: String, tool: String },
    #[error("agent `{agent}`: exit `{exit}` shadows a tool in world `{world}`")]
    ShadowedExit {
        agent: String,
        world: String,
        exit: String,
    },
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error("provider `{provider}` reads its API key from `{var}`, which is not set")]
    MissingKey { provider: String, var: String },
    #[error(transparent)]
    Link(#[from] LinkFailure),
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read(path)?, path)
    }

    /// Parses `text` as if read from `path`.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        parse::config(text, path)
    }

    /// Returns each world, with each agent entry lacking a `description=`
    /// described by the agent's own `description`.
    pub fn worlds(&self) -> Result<IndexMap<String, Vec<WorldEntry>>, ConfigError> {
        let mut worlds = self.worlds.clone();
        for (name, world) in &mut worlds {
            for entry in world {
                let WorldEntry::Agent {
                    agent: callee,
                    description,
                    ..
                } = entry
                else {
                    continue;
                };
                let callee_config =
                    self.agents
                        .get(callee)
                        .ok_or_else(|| ConfigError::UnknownCallee {
                            world: name.clone(),
                            callee: callee.clone(),
                        })?;
                if description.is_none() {
                    description.clone_from(&callee_config.description);
                }
            }
        }
        Ok(worlds)
    }

    /// Returns each agent as data.
    pub fn agent_specs(&self) -> IndexMap<String, AgentSpec> {
        self.agents
            .iter()
            .map(|(name, agent)| {
                let spec = AgentSpec {
                    name: name.clone(),
                    provider: agent.provider.clone(),
                    system: agent.system.clone(),
                    prompt: agent.prompt.clone(),
                    world: agent.world.clone(),
                    exits: agent.exits.clone(),
                    max_turns: agent.max_turns,
                };
                (name.clone(), spec)
            })
            .collect()
    }
}

impl RunnerConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read(path)?, path)
    }

    /// Parses `text` as if read from `path`. The `root` resolves against
    /// the file's directory, and is that directory when unset.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let mut runner = parse::runner(text, path)?;
        let dir = path
            .parent()
            .map(Path::to_owned)
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."));
        runner.root = if runner.root.as_os_str().is_empty() {
            dir
        } else {
            dir.join(&runner.root)
        };
        for transport in runner.implementations.values_mut() {
            if let Transport::Stdio { dir, .. } = transport {
                dir.clone_from(&runner.root);
            }
        }
        Ok(runner)
    }

    /// Returns `base` with the runner's MCP servers registered.
    pub fn registry(&self, base: &Registry) -> Registry {
        let mut registry = base.clone();
        for (interface, transport) in &self.implementations {
            registry.register_remote(
                interface.clone(),
                Arc::new(McpServer::new(transport.clone())),
            );
        }
        registry
    }

    /// Returns how the runner configures profiles, in every world and in
    /// each, shaped by the config schema `image` gives each profile's
    /// interface, with each world's MCP servers.
    pub fn profile_config(&self, image: &Image) -> Result<ProfileConfig, ConfigError> {
        self.profiles.config(image, &self.root)
    }

    /// Builds each provider, reading API keys from the environment.
    pub fn providers(&self) -> Result<IndexMap<String, ProviderBinding>, ConfigError> {
        let mut providers = IndexMap::with_capacity(self.providers.len());
        for (name, provider) in &self.providers {
            providers.insert(
                name.clone(),
                ProviderBinding {
                    provider: build_provider(name, &provider.kind)?,
                    path: provider.path.clone(),
                    capabilities: provider.capabilities.clone(),
                },
            );
        }
        Ok(providers)
    }
}

fn read(path: &Path) -> Result<String, ConfigError> {
    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_owned(),
        source,
    })
}

// MARK: Building

/// Validates `config` and builds its image. Each slot's requirements are
/// those it declares plus those its agents imply, e.g. structured output
/// for an agent with exits. Agents may call each other in cycles: an agent
/// is called by name when its tool runs.
pub fn build(config: &Config) -> Result<Image, ConfigError> {
    let default_agent = match &config.default_agent {
        Some(name) if config.agents.contains_key(name) => name.clone(),
        Some(name) => return Err(ConfigError::UnknownAgent(name.clone())),
        None => config
            .agents
            .keys()
            .next()
            .cloned()
            .ok_or(ConfigError::NoAgents)?,
    };
    let mut selected = IndexMap::with_capacity(config.profiles.len());
    for (name, profile) in &config.profiles {
        let tools: Vec<&str> = profile
            .check()?
            .into_iter()
            .map(|tool| tool.name.as_str())
            .collect();
        selected.insert(name.as_str(), tools);
    }
    let worlds = config.worlds()?;
    let mut tools = IndexMap::with_capacity(worlds.len());
    for (name, world) in &worlds {
        tools.insert(name.as_str(), world_tools(name, world, &selected)?);
    }
    let specs = config.agent_specs();
    let mut slots = config.slots.clone();
    for spec in specs.values() {
        let world = match &spec.world {
            None => &[][..],
            Some(world) => {
                let names = tools
                    .get(world.as_str())
                    .ok_or_else(|| ConfigError::UnknownWorld {
                        agent: spec.name.clone(),
                        world: world.clone(),
                    })?;
                if let Some(exit) = spec.exits.iter().find(|exit| names.contains(&exit.name)) {
                    return Err(ConfigError::ShadowedExit {
                        agent: spec.name.clone(),
                        world: world.clone(),
                        exit: exit.name.clone(),
                    });
                }
                &worlds[world][..]
            }
        };
        let slot = slots
            .get_mut(&spec.provider)
            .ok_or_else(|| ConfigError::UnknownSlot {
                agent: spec.name.clone(),
                slot: spec.provider.clone(),
            })?;
        for requirement in spec.requirements(world) {
            if !slot.requires.contains(&requirement) {
                slot.requires.push(requirement);
            }
        }
    }
    let used: HashSet<&str> = config
        .profiles
        .values()
        .map(|profile| profile.interface.name.as_str())
        .collect();
    Ok(Image {
        default_agent,
        slots,
        interfaces: config
            .interfaces
            .iter()
            .filter(|(name, _)| used.contains(name.as_str()))
            .map(|(name, interface)| (name.clone(), Interface::clone(interface)))
            .collect(),
        profiles: config
            .profiles
            .iter()
            .map(|(name, profile)| (name.clone(), ImageProfile::from(profile)))
            .collect(),
        worlds,
        agents: specs
            .iter()
            .map(|(name, spec)| (name.clone(), ImageAgent::from(spec)))
            .collect(),
    })
}

/// Returns the names of world `name`'s tools, checking that it uses known
/// profiles and that its tools have distinct names after renaming.
/// `selected` holds each profile's tools.
fn world_tools(
    name: &str,
    world: &[WorldEntry],
    selected: &IndexMap<&str, Vec<&str>>,
) -> Result<HashSet<String>, ConfigError> {
    let mut names = HashSet::new();
    let mut add = |tool: String| {
        if names.insert(tool.clone()) {
            Ok(())
        } else {
            Err(ConfigError::DuplicateTool {
                world: name.to_owned(),
                tool,
            })
        }
    };
    for entry in world {
        match entry {
            WorldEntry::Profile { profile, rename } => {
                let tools =
                    selected
                        .get(profile.as_str())
                        .ok_or_else(|| ConfigError::UnknownProfile {
                            world: name.to_owned(),
                            profile: profile.clone(),
                        })?;
                for tool in tools {
                    add(rename
                        .as_ref()
                        .map_or_else(|| (*tool).to_owned(), |rename| rename.apply(tool)))?;
                }
            }
            WorldEntry::Agent { agent, name, .. } => {
                add(name.clone().unwrap_or_else(|| agent.clone()))?;
            }
        }
    }
    Ok(names)
}

// MARK: Loading

/// Builds `config` and links its image against `runner`, as a runner given
/// the source rather than a built image does.
pub fn assemble(
    config: &Config,
    runner: &RunnerConfig,
    services: &Services,
    registry: &Registry,
) -> Result<Runtime, ConfigError> {
    let image = build(config)?;
    let providers = runner.providers()?;
    let profile_config = runner.profile_config(&image)?;
    let registry = runner.registry(registry);
    Ok(image.link(Deployment {
        registry: &registry,
        services,
        providers: &providers,
        config: &profile_config,
        root: &runner.root,
    })?)
}

fn build_provider(name: &str, kind: &ProviderKind) -> Result<Arc<dyn Provider>, ConfigError> {
    match kind {
        ProviderKind::Openai {
            base_url,
            model,
            api_key_env,
            max_tokens,
            temperature,
            reasoning_effort,
            send_reasoning,
        } => {
            let api_key = api_key_env
                .as_deref()
                .map(|var| api_key(name, var))
                .transpose()?;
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
        ProviderKind::Anthropic {
            base_url,
            model,
            api_key_env,
            max_tokens,
            effort,
            fallbacks,
        } => Ok(Arc::new(Anthropic::new(
            name,
            AnthropicConfig {
                base_url: base_url.clone(),
                model: model.clone(),
                api_key: api_key(name, api_key_env)?,
                max_tokens: *max_tokens,
                effort: effort.clone(),
                fallbacks: *fallbacks,
            },
        ))),
        ProviderKind::Bedrock {
            model,
            region,
            profile,
            max_tokens,
            effort,
            additional_model_request_fields,
            cache,
        } => Ok(Arc::new(Bedrock::new(
            name,
            BedrockConfig {
                model: model.clone(),
                region: region.clone(),
                profile: profile.clone(),
                max_tokens: *max_tokens,
                effort: effort.clone(),
                additional_model_request_fields: additional_model_request_fields.clone(),
                cache: *cache,
            },
        ))),
    }
}

fn api_key(provider: &str, var: &str) -> Result<String, ConfigError> {
    std::env::var(var).map_err(|_| ConfigError::MissingKey {
        provider: provider.to_owned(),
        var: var.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use ivagent::{
        AllowAll, Image, ImageError, LinkProblem, MemoryStore, ProviderPath, Registry, Services,
        World, tools,
    };
    use serde_json::{Value, json};

    use ivagent::mcp::{Auth, Transport};
    use ivcore::PatchSpec;

    use super::{
        Config, ConfigError, ProviderKind, RunnerConfig, Text, WorldEntry, assemble, build,
    };

    // MARK: Linking

    #[test]
    fn test_assemble_names_the_mismatched_tool_and_parameter() {
        let config = Config::parse(
            r#"
provider local
interface shell {
    binding {
        param allow "array" items="string"
    }
    config {
        param root "string" optional=#true
    }
    tool run {
        param args "string"
    }
}
profile shell {
    interface "shell"
    binding {
        allow "ls"
    }
}
agent a {
    provider "local"
    world {
        profile "shell"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider local {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let mut registry = Registry::builtin();
        registry.register("shell", tools::command::provide);
        let error = assemble(&config, &runner, &services, &registry).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        assert!(
            matches!(failure.problems[..], [LinkProblem::Profile { .. }]),
            "{failure:?}"
        );
        assert_eq!(
            failure.problems[0].to_string(),
            "world `a`: profile `shell` doesn't satisfy interface `shell` (1 problem):\n  tool `run`, \
             parameter `args`: the spec allows string; the implementation accepts only \
             array<string>"
        );
    }

    #[test]
    fn test_assemble_requires_a_registered_implementation() {
        let config = Config::parse(
            r#"
interface issues {
    tool search_issues {
        param query "string"
    }
}
profile tracker {
    interface "issues"
}
provider local
agent a {
    provider "local"
    world {
        profile "tracker"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider local {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let error = assemble(&config, &runner, &services, &Registry::builtin()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        // The agent using the failed profile is skipped, not reported again.
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            ["world `a`: profile `tracker`: no implementation of interface `issues` is registered"]
        );
    }

    #[test]
    fn test_except_removes_tools_from_spec_and_binding() {
        let config = Config::parse(
            r#"
profile reader {
    interface "fs"
    except "write_file" "edit_file" "delete_file"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.profiles["reader"], Path::new("."))
            .unwrap();
        let profile = linked.instantiate(None, &ProviderPath::default()).unwrap();
        let instructions = profile.instructions.clone().unwrap();
        let (spec, binding) = World {
            profiles: vec![profile],
        }
        .bind()
        .unwrap();
        let names: Vec<&str> = spec.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["list_dir", "read_file", "search"]);
        assert!(binding.get("read_file").is_some());
        assert!(binding.get("write_file").is_none());
        assert!(!instructions.contains("write_file"), "{instructions}");
    }

    #[test]
    fn test_rename_updates_tool_references_in_text() {
        let config = Config::parse(
            r#"
profile deps {
    interface "fs"
    only "list_dir" "read_file" "search"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.profiles["deps"], Path::new("."))
            .unwrap();
        let profile = linked
            .instantiate(Some(&"deps_*".parse().unwrap()), &ProviderPath::default())
            .unwrap();
        let names: Vec<&str> = profile
            .tools
            .iter()
            .map(|tool| tool.definition.name.as_str())
            .collect();
        assert_eq!(names, ["deps_list_dir", "deps_read_file", "deps_search"]);
        assert_eq!(
            profile.instructions.as_deref(),
            Some(
                "`deps_list_dir`, `deps_read_file`, and `deps_search` read a directory. Paths \
                 are relative to its root. Prefer `deps_search` to find code over reading \
                 files one by one."
            )
        );
    }

    #[test]
    fn test_selected_tools_contribute_their_instructions() {
        let config = Config::parse(
            r#"
profile workspace {
    interface "fs"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.profiles["workspace"], Path::new("."))
            .unwrap();
        let instructions = linked
            .instantiate(None, &ProviderPath::default())
            .unwrap()
            .instructions
            .unwrap();
        assert!(
            instructions.ends_with(
                "one by one. `write_file` creates or overwrites a file. `edit_file` replaces \
                 exact text in a file; read the file before editing it. `delete_file` removes \
                 a file."
            ),
            "{instructions}"
        );
    }

    #[test]
    fn test_command_text_lists_allowed_prefixes() {
        let config = Config::parse(
            r#"
profile cargo {
    interface "command"
    binding {
        allow "cargo check"
        allow "cargo test"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            config.profiles["cargo"].binding,
            json!({"allow": ["cargo check", "cargo test"]})
        );
        let linked = Registry::builtin()
            .link_profile(&config.profiles["cargo"], Path::new("."))
            .unwrap();
        let profile = linked.instantiate(None, &ProviderPath::default()).unwrap();
        assert_eq!(
            profile.tools[0].definition.description,
            "Runs a command without a shell and returns its exit status and output. Allowed \
             prefixes: `cargo check`, `cargo test`."
        );
    }

    // MARK: Parsing

    #[test]
    fn test_rename_without_one_star_is_an_error() {
        let error = Config::parse(
            r#"
agent a {
    provider "local"
    world {
        profile "deps" as="deps_"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 5: agent `a`: rename pattern `deps_` must contain exactly \
             one `*`"
        );
    }

    #[test]
    fn test_world_lists_profiles_and_agents() {
        let config = Config::parse(
            r#"
agent a {
    provider "local"
    world {
        profile "deps" as="deps_*"
        agent "b" as="ask" description="Asks b."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(config.agents["a"].world.as_deref(), Some("a"));
        assert_eq!(
            config.worlds["a"],
            [
                WorldEntry::Profile {
                    profile: "deps".to_owned(),
                    rename: Some("deps_*".parse().unwrap()),
                },
                WorldEntry::Agent {
                    agent: "b".to_owned(),
                    name: Some("ask".to_owned()),
                    description: Some(Text::plain("Asks b.".to_owned())),
                },
            ]
        );
    }

    #[test]
    fn test_selection_must_name_interface_tools() {
        let error = Config::parse(
            r#"
profile reader {
    interface "fs"
    only "read_file" "cat"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: profile `reader` selects `cat`, which interface `fs` \
             doesn't define"
        );
    }

    #[test]
    fn test_binding_must_conform_to_interface_schema() {
        let error = Config::parse(
            r#"
profile cargo {
    interface "command"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: profile `cargo` has an invalid binding for interface \
             `command` at `$`: missing required property `allow`"
        );
    }

    #[test]
    fn test_text_must_render_for_the_selection() {
        let error = Config::parse(
            r#"
profile one {
    interface "fs"
    only "read_file"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: profile `one`: instructions: input has no value at \
             `tool.list_dir`"
        );
    }

    #[test]
    fn test_interface_text_must_name_its_own_tools() {
        let error = Config::parse(
            r#"
interface clock {
    instructions "Call `{{tool.later}}`."
    tool now
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: interface `clock`: `{{tool.later}}` names a tool the \
             interface lacks"
        );
    }

    #[test]
    fn test_redefining_a_prelude_interface_is_an_error() {
        let error = Config::parse("interface fs {\n}\n", Path::new("iv.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 1: interface `fs` is already defined by the prelude \
             (std.kdl)"
        );
    }

    #[test]
    fn test_retired_profile_syntax_explains_its_replacement() {
        let error = Config::parse(
            "profile workspace {\n    kind \"fs\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: profile `workspace`: `kind` is now `interface`, e.g. \
             `interface \"fs\"`"
        );
    }

    #[test]
    fn test_schemaless_binding_infers_arrays_and_objects() {
        let config = Config::parse(
            r#"
interface issues {
    tool search_issues
}
profile tracker {
    interface "issues"
    binding {
        endpoint "https://example.com"
        label "bug"
        label "p1"
        scopes "read" "write"
        limits {
            per_minute 60
        }
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            config.profiles["tracker"].binding,
            json!({
                "endpoint": "https://example.com",
                "label": ["bug", "p1"],
                "scopes": ["read", "write"],
                "limits": {"per_minute": 60},
            })
        );
    }

    // MARK: Text variants

    #[test]
    fn test_variants_resolve_for_the_agents_provider() {
        let config = Config::parse(
            r#"
provider local
agent researcher {
    provider "local"
    system "Be thorough." {
        anthropic "Be thorough, Claude."
    }
    prompt "{{question}}"
    exit report {
        description "Reports findings." {
            thinkingmachines "Reports findings to the caller."
        }
        param answer "string" {
            description "The answer, in a few sentences." {
                thinkingmachines:inkling "The answer, in at most three sentences."
                thinkingmachines:inkling:3 "Unused."
            }
        }
        param sources "array" items="string" description="Workspace paths."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider local {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "thinkingmachines/inkling-2-mini"
    path "thinkingmachines:inkling:2-mini"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        let patch = &runtime.agents["researcher"];
        // The image is provider-agnostic: terminals keep the fallbacks, and
        // the facilitator, linked for the provider, carries the variants.
        let terminal = |id: &str| {
            let (_, schema) = patch.terminals().find(|(t, _)| t.as_str() == id).unwrap();
            serde_json::to_value(schema).unwrap()
        };
        let facilitator = patch.node(&"facilitator".into()).unwrap();
        let report = serde_json::to_value(&facilitator.outputs["report"]).unwrap();
        assert_eq!(
            report["properties"]["answer"]["description"],
            "The answer, in at most three sentences."
        );
        assert_eq!(
            terminal("report")["properties"]["answer"]["description"],
            "The answer, in a few sentences."
        );
        assert_eq!(
            report["properties"]["sources"]["description"],
            "Workspace paths."
        );
    }

    #[test]
    fn test_text_without_a_match_or_fallback_fails_assemble() {
        let config = Config::parse(
            r#"
provider local
agent a {
    provider "local"
    system {
        anthropic "Hello, Claude."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider local {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "gpt"
    path "openai:gpt"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let error = assemble(&config, &runner, &services, &Registry::builtin()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.problems.len(), 1, "{failure}");
        assert_eq!(
            failure.problems[0].to_string(),
            "agent `a`: node `facilitator` (`iv:facilitator`): `system` has no variant for \
             provider path `openai:gpt` and no fallback"
        );
    }

    #[test]
    fn test_tool_text_resolves_for_the_provider_path() {
        let config = Config::parse(
            r#"
interface clock {
    instructions "Call `{{tool.now}}` for the time." {
        openai "Call `{{tool.now}}` whenever the time matters."
    }
    tool now {
        description "Returns the time." {
            openai:gpt "Returns the current time."
        }
    }
}
profile clock {
    interface "clock"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let mut registry = Registry::builtin();
        registry.register("clock", tools::time::provide);
        let linked = registry
            .link_profile(&config.profiles["clock"], Path::new("."))
            .unwrap();
        let profile = linked
            .instantiate(
                Some(&"clock_*".parse().unwrap()),
                &"openai:gpt:5".parse().unwrap(),
            )
            .unwrap();
        assert_eq!(
            profile.instructions.as_deref(),
            Some("Call `clock_now` whenever the time matters.")
        );
        assert_eq!(
            profile.tools[0].definition.description,
            "Returns the current time."
        );
        let fallback = linked
            .instantiate(None, &"anthropic".parse().unwrap())
            .unwrap();
        assert_eq!(
            fallback.tools[0].definition.description,
            "Returns the time."
        );
    }

    #[test]
    fn test_prompt_variants_must_infer_the_same_input() {
        let error = Config::parse(
            r#"
agent a {
    provider "local"
    prompt "{{message}}" {
        anthropic "{{message}} ({{context}})"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 4: agent `a`: every `prompt` variant must infer the same \
             input, but `anthropic` infers {message, context, ..} and the fallback infers \
             {message, ..}"
        );
    }

    #[test]
    fn test_variant_keys_must_be_provider_paths() {
        let error = Config::parse(
            r#"
agent a {
    provider "local"
    system "Hi." {
        "anthropic::claude" "Hi, Claude."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 5: agent `a`: `system` variant: `anthropic::claude` is not \
             a provider path (`:`-separated, non-empty segments)"
        );
    }

    // MARK: The workspace's configuration

    #[test]
    fn test_iv_kdl_assembles() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let config = Config::load(&path).unwrap();
        let runner =
            RunnerConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runner.kdl"))
                .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert!(runtime.agents.contains_key(&runtime.default_agent));
    }

    // MARK: Patches as data

    #[test]
    fn test_assembled_patches_are_their_specs() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let config = Config::load(&path).unwrap();
        let runner =
            RunnerConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runner.kdl"))
                .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        let specs = config.agent_specs();
        for (name, patch) in &runtime.agents {
            let spec = specs[name].patch();
            assert_eq!(patch.spec().unwrap(), spec, "{name}");
            let json = serde_json::to_value(&**patch).unwrap();
            assert_eq!(serde_json::from_value::<PatchSpec>(json).unwrap(), spec);
        }
    }

    #[test]
    fn test_unregistered_intrinsic_fails_assemble() {
        let config = Config::parse(
            r#"
provider local
agent a {
    provider "local"
    system "Hi."
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider local {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let error = assemble(&config, &runner, &services, &Registry::default()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.problems.len(), 1, "{failure}");
        assert_eq!(
            failure.problems[0].to_string(),
            "agent `a`: node `render` (`iv:render`): no intrinsic named `iv:render` is registered"
        );
    }

    // MARK: Images

    #[test]
    fn test_image_round_trips_through_json() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let image = build(&Config::load(&path).unwrap()).unwrap();
        let text = image.to_json();
        let read = Image::from_json(&text).unwrap();
        assert_eq!(read, image);
        assert_eq!(read.hash(), image.hash());
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["format"], 3);
        assert_eq!(file["hash"], image.hash().to_string());
    }

    #[test]
    fn test_edited_image_fails_its_hash() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let image = build(&Config::load(&path).unwrap()).unwrap();
        let text = image
            .to_json()
            .replace("\"max_turns\": 80", "\"max_turns\": 81");
        let error = Image::from_json(&text).unwrap_err();
        assert!(matches!(error, ImageError::Hash { .. }), "{error}");
    }

    #[test]
    fn test_image_of_another_format_is_rejected() {
        let error =
            Image::from_json(r#"{"format": 1, "hash": "?", "image": {"old": true}}"#).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the image is format 1; this runner reads format 3"
        );
    }

    #[test]
    fn test_build_derives_slot_requirements() {
        let config = Config::parse(
            r#"
provider main {
    requires "tools"
}
agent a {
    provider "main"
    world {
        agent "b"
    }
}
agent b {
    provider "main"
    exit done {
        description "Finishes."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let image = build(&config).unwrap();
        let requires: Vec<String> = image.slots["main"]
            .requires
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            requires,
            [
                "the slot requires `tools`",
                "agent `a` has tools and requires `tools`",
                "agent `b` has tools and requires `tools`",
                "agent `b` has exits and requires `structured_output`",
            ]
        );
        assert_eq!(image.agents["a"].world.as_deref(), Some("a"));
        assert_eq!(image.agents["b"].world, None);
    }

    #[test]
    fn test_link_reports_every_problem() {
        let config = Config::parse(
            r#"
interface issues {
    tool search_issues {
        param query "string"
    }
}
profile tracker {
    interface "issues"
}
provider main
provider spare
agent a {
    provider "main"
    world {
        profile "tracker"
    }
}
agent b {
    provider "spare"
}
agent c {
    provider "main"
    exit done {
        description "Finishes."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider main {
    kind "openai"
    path "thinkingmachines:inkling:2-mini"
    capabilities "tools"
    base_url "http://localhost:1234/v1"
    model "m"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let error = assemble(&config, &runner, &services, &Registry::builtin()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let text = failure.to_string();
        let (header, problems) = text.split_once('\n').unwrap();
        assert_eq!(
            header,
            format!(
                "image {} failed to link (3 problems)",
                failure.image.abbrev()
            )
        );
        assert_eq!(
            problems,
            "  provider slot `main` (thinkingmachines:inkling:2-mini):\n    agent `c` has exits \
             and requires `structured_output`; the provider doesn't declare it\n  provider slot \
             `spare`: the runner doesn't fill it\n  world `a`: profile `tracker`: no implementation of \
             interface `issues` is registered"
        );
    }

    #[test]
    fn test_linked_patches_record_their_image() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let config = Config::load(&path).unwrap();
        let runner =
            RunnerConfig::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runner.kdl"))
                .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert_eq!(runtime.image, build(&config).unwrap().hash());
        for patch in runtime.agents.values() {
            assert_eq!(patch.image(), Some(runtime.image));
        }
    }

    // MARK: Build validation

    #[test]
    fn test_build_rejects_an_unknown_slot() {
        let config =
            Config::parse("agent a {\n    provider \"main\"\n}\n", Path::new("iv.kdl")).unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `a` uses unknown provider slot `main`"
        );
    }

    #[test]
    fn test_build_rejects_an_unknown_profile() {
        let config = Config::parse(
            r#"
provider main
agent a {
    provider "main"
    world {
        profile "nope"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "world `a` uses unknown profile `nope`"
        );
    }

    #[test]
    fn test_build_rejects_tools_that_collide_after_renaming() {
        let config = Config::parse(
            r#"
provider main
profile a {
    interface "time"
}
profile b {
    interface "time"
}
agent x {
    provider "main"
    world {
        profile "a" as="clock_*"
        profile "b" as="clock_*"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "world `x` has two tools named `clock_now`"
        );
    }

    #[test]
    fn test_build_rejects_an_exit_shadowing_a_tool() {
        let config = Config::parse(
            r#"
provider main
profile time {
    interface "time"
}
agent x {
    provider "main"
    world {
        profile "time"
    }
    exit now {
        description "Ends."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `x`: exit `now` shadows a tool in world `x`"
        );
    }

    // MARK: Harness and runner

    #[test]
    fn test_provider_settings_in_iv_kdl_point_to_runner_kdl() {
        let error = Config::parse(
            "provider main {\n    kind \"openai\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: provider slot `main`: `kind` configures the provider that \
             fills the slot, so it belongs in runner.kdl"
        );
    }

    #[test]
    fn test_harness_nodes_in_runner_kdl_point_to_iv_kdl() {
        let error = RunnerConfig::parse("agent a {\n}\n", Path::new("runner.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 1: `agent` describes the harness: it belongs in iv.kdl"
        );
    }

    #[test]
    fn test_anthropic_provider_defaults() {
        let runner = RunnerConfig::parse(
            "provider main {\n    kind \"anthropic\"\n    model \"claude-opus-5-5\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        let ProviderKind::Anthropic {
            base_url,
            model,
            api_key_env,
            max_tokens,
            effort,
            fallbacks,
        } = &runner.providers["main"].kind
        else {
            panic!("{:?}", runner.providers["main"].kind);
        };
        assert_eq!(base_url, "https://api.anthropic.com");
        assert_eq!(model, "claude-opus-5-5");
        assert_eq!(api_key_env, "ANTHROPIC_API_KEY");
        assert_eq!(*max_tokens, 16_000);
        assert_eq!(*effort, None);
        assert!(*fallbacks);
    }

    #[test]
    fn test_bedrock_provider() {
        let runner = RunnerConfig::parse(
            "provider main {\n    kind \"bedrock\"\n    model \"m\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        let ProviderKind::Bedrock {
            model,
            region,
            profile,
            max_tokens,
            effort,
            additional_model_request_fields,
            cache,
        } = &runner.providers["main"].kind
        else {
            panic!("{:?}", runner.providers["main"].kind);
        };
        assert_eq!(model, "m");
        assert_eq!(*region, None);
        assert_eq!(*profile, None);
        assert_eq!(*max_tokens, None);
        assert_eq!(*effort, None);
        assert_eq!(*additional_model_request_fields, None);
        assert!(!*cache);

        let runner = RunnerConfig::parse(
            r##"
provider main {
    kind "bedrock"
    model "m"
    region "us-west-2"
    profile "dev"
    max_tokens 8000
    cache #true
    additional_model_request_fields #"{"thinking": {"type": "adaptive"}}"#
}
"##,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let ProviderKind::Bedrock {
            region,
            profile,
            max_tokens,
            additional_model_request_fields,
            cache,
            ..
        } = &runner.providers["main"].kind
        else {
            panic!("{:?}", runner.providers["main"].kind);
        };
        assert_eq!(region.as_deref(), Some("us-west-2"));
        assert_eq!(profile.as_deref(), Some("dev"));
        assert_eq!(*max_tokens, Some(8000));
        assert_eq!(
            *additional_model_request_fields,
            Some(json!({"thinking": {"type": "adaptive"}}))
        );
        assert!(*cache);
    }

    #[test]
    fn test_bedrock_provider_rejects_foreign_keys_and_bad_fields() {
        let error = RunnerConfig::parse(
            "provider main {\n    kind \"bedrock\"\n    model \"m\"\n    api_key_env \"K\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 4: provider `main`: kind `bedrock` doesn't take \
             `api_key_env`"
        );
        let error = RunnerConfig::parse(
            "provider main {\n    kind \"bedrock\"\n    model \"m\"\n    \
             additional_model_request_fields \"[1]\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 4: provider `main`: `additional_model_request_fields` \
             must be a JSON object"
        );
    }

    #[test]
    fn test_provider_keys_belong_to_their_kind() {
        let error = RunnerConfig::parse(
            "provider main {\n    kind \"anthropic\"\n    model \"m\"\n    temperature 0.5\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 4: provider `main`: kind `anthropic` doesn't take \
             `temperature`"
        );
    }

    #[test]
    fn test_retired_tool_choice_names_its_replacement() {
        let error = RunnerConfig::parse(
            "provider main {\n    kind \"anthropic\"\n    model \"m\"\n    capabilities \"tools\" \
             \"tool_choice\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 4: provider `main`: `tool_choice` is retired: exits \
             conclude with structured output; declare `structured_output`"
        );
    }

    #[test]
    fn test_runner_root_resolves_against_its_file() {
        let runner = RunnerConfig::parse("", Path::new("deploy/runner.kdl")).unwrap();
        assert_eq!(runner.root, Path::new("deploy"));
        let runner =
            RunnerConfig::parse("root \"../..\"\n", Path::new("deploy/runner.kdl")).unwrap();
        assert_eq!(runner.root, Path::new("deploy/../.."));
    }

    // MARK: Implementations

    #[test]
    fn test_runner_implements_interfaces_with_mcp_servers() {
        let runner = RunnerConfig::parse(
            r#"
implement "issues" {
    mcp "https://mcp.example.com/issues"
    auth "bearer" env="ISSUES_TOKEN"
}
implement everything {
    command "npx" "-y" "@modelcontextprotocol/server-everything"
    env DEBUG="1"
}
"#,
            Path::new("deploy/runner.kdl"),
        )
        .unwrap();
        let Transport::Http { url, auth } = &runner.implementations["issues"] else {
            panic!("{:?}", runner.implementations);
        };
        assert_eq!(url, "https://mcp.example.com/issues");
        assert_eq!(
            auth,
            &Auth::Bearer {
                env: "ISSUES_TOKEN".to_owned()
            }
        );
        let Transport::Stdio {
            command,
            args,
            env,
            dir,
        } = &runner.implementations["everything"]
        else {
            panic!("{:?}", runner.implementations);
        };
        assert_eq!(command, "npx");
        assert_eq!(args, &["-y", "@modelcontextprotocol/server-everything"]);
        assert_eq!(env["DEBUG"], "1");
        assert_eq!(dir, Path::new("deploy"));
    }

    #[test]
    fn test_oauth_is_not_supported_yet() {
        let error = RunnerConfig::parse(
            "implement issues {\n    mcp \"https://mcp.example.com\"\n    auth \"oauth\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 3: implementation of `issues`: OAuth isn't supported yet; \
             use `auth \"bearer\" env=\"…\"`"
        );
    }

    #[test]
    fn test_an_implementation_needs_one_transport() {
        let error = RunnerConfig::parse(
            "implement issues {\n    mcp \"https://mcp.example.com\"\n    command \"x\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 1: implementation of `issues` needs exactly one of \
             `command` or `mcp`"
        );
    }

    #[test]
    fn test_remote_profiles_link_without_connecting() {
        let config = Config::parse(
            r#"
interface issues {
    tool search_issues {
        param query "string"
    }
}
profile tracker {
    interface "issues"
}
provider main
agent a {
    provider "main"
    world {
        profile "tracker"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = RunnerConfig::parse(
            r#"
provider main {
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}
implement issues {
    command "/nonexistent/mcp-server"
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert!(runtime.agents.contains_key("a"));
    }

    // MARK: Binding and configuration

    fn services() -> Services {
        Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        }
    }

    fn parse_error(text: &str) -> String {
        Config::parse(text, Path::new("iv.kdl"))
            .unwrap_err()
            .to_string()
    }

    const HARNESS: &str = r#"
provider main
interface hosts {
    binding {
        param label "string"
    }
    config {
        param hosts "array" items="string"
    }
    tool ping
}
profile net {
    interface "hosts"
    binding {
        label "net"
    }
}
profile cargo {
    interface "command"
    binding {
        allow "cargo check"
    }
}
agent a {
    provider "main"
    world {
        profile "cargo"
    }
}
"#;

    fn runner(profiles: &str) -> RunnerConfig {
        RunnerConfig::parse(
            &format!(
                r#"
provider main {{
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}}
{profiles}"#
            ),
            Path::new("runner.kdl"),
        )
        .unwrap()
    }

    #[test]
    fn test_config_in_iv_kdl_points_to_runner_kdl() {
        assert_eq!(
            parse_error("profile cargo {\n    interface \"command\"\n    config {\n    }\n}\n"),
            "parsing `iv.kdl`: line 3: profile `cargo`: config is the runner's: give it in \
             runner.kdl as `profile \"cargo\" { … }`, and bind `allow`, `timeout_secs` here in \
             `binding { }`"
        );
        assert_eq!(
            parse_error(
                "profile cargo {\n    interface \"command\"\n    binding {\n        root \".\"\n    \
                 }\n}\n"
            ),
            "parsing `iv.kdl`: line 4: profile `cargo`: `root` is config, which the runner \
             supplies: give it in runner.kdl as `profile \"cargo\" { root … }`"
        );
    }

    #[test]
    fn test_bare_profile_keys_say_where_they_belong() {
        assert_eq!(
            parse_error("profile cargo {\n    interface \"command\"\n    allow \"ls\"\n}\n"),
            "parsing `iv.kdl`: line 3: profile `cargo`: move `allow` into the profile's \
             `binding { }` block"
        );
        assert_eq!(
            parse_error("profile w {\n    interface \"fs\"\n    root \".\"\n}\n"),
            "parsing `iv.kdl`: line 3: profile `w`: `root` is config, which the runner \
             supplies: give it in runner.kdl as `profile \"w\" { root … }`"
        );
    }

    #[test]
    fn test_text_cannot_substitute_config() {
        assert_eq!(
            parse_error(
                "interface net {\n    config {\n        param host \"string\"\n    }\n    \
                 instructions \"Reach {{config.host}}.\"\n    tool ping\n}\n"
            ),
            "parsing `iv.kdl`: line 1: interface `net`: `{{config.host}}`: config is the \
             runner's, so text can't depend on it; declare the key in `binding` instead"
        );
    }

    #[test]
    fn test_a_key_is_binding_or_config_not_both() {
        assert_eq!(
            parse_error(
                "interface net {\n    binding {\n        param host \"string\"\n    }\n    \
                 config {\n        param host \"string\"\n    }\n}\n"
            ),
            "parsing `iv.kdl`: line 1: interface `net`: `host` is in both `binding` and \
             `config`; pick one"
        );
    }

    #[test]
    fn test_runner_config_is_shaped_by_the_images_schema() {
        let image = build(&Config::parse(HARNESS, Path::new("iv.kdl")).unwrap()).unwrap();
        let config = runner("profile net {\n    hosts \"example.com\"\n}\n")
            .profile_config(&image)
            .unwrap();
        assert_eq!(config.profiles["net"], json!({"hosts": ["example.com"]}));
        assert_eq!(image.profiles["net"].binding, json!({"label": "net"}));
    }

    #[test]
    fn test_runner_cannot_configure_a_binding() {
        let image = build(&Config::parse(HARNESS, Path::new("iv.kdl")).unwrap()).unwrap();
        let error = runner("profile cargo {\n    allow \"rm\"\n}\n")
            .profile_config(&image)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 9: profile `cargo`: `allow` is bound by the image (in \
             iv.kdl's `binding { }`), so the runner can't configure it"
        );
    }

    #[test]
    fn test_link_checks_runner_config() {
        let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
        let mut registry = Registry::builtin();
        registry.register(
            "hosts",
            |_: &ivagent::interface::Request<'_>| Ok(Vec::new()),
        );
        let error = assemble(
            &config,
            &runner("profile cargo {\n    root 5\n}\nprofile nope {\n    root \".\"\n}\n"),
            &services(),
            &registry,
        )
        .unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        // `net` isn't in a world, so it isn't linked or checked.
        assert_eq!(problems.len(), 2, "{problems:#?}");
        assert_eq!(
            problems[0],
            "the runner configures profile `nope`, which the image doesn't have"
        );
        assert!(
            problems[1].starts_with(
                "world `a`: profile `cargo` has invalid runner config for interface `command` at `$.root`"
            ),
            "{problems:#?}"
        );
    }

    #[test]
    fn test_implementation_receives_binding_and_config_as_one() {
        let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
        let image = build(&config).unwrap();
        let profile_config = runner("profile cargo {\n    root \"/work\"\n}\n")
            .profile_config(&image)
            .unwrap();
        let mut spec = config.profiles["cargo"].clone();
        spec.config = profile_config.profiles["cargo"].clone();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let mut registry = Registry::builtin();
        let capture = seen.clone();
        registry.register(
            "command",
            move |request: &ivagent::interface::Request<'_>| {
                *capture.lock().unwrap() = Some(request.config.clone());
                tools::command::provide(request)
            },
        );
        registry.link_profile(&spec, Path::new(".")).unwrap();
        assert_eq!(
            seen.lock().unwrap().take(),
            Some(json!({"allow": ["cargo check"], "root": "/work"}))
        );
    }

    // MARK: Worlds

    const WORLDS: &str = r#"
provider main
profile files {
    interface "fs"
    except "write_file" "edit_file" "delete_file"
}
world shared {
    profile "files"
}
agent x {
    provider "main"
    using "shared"
}
agent y {
    provider "main"
    using "shared"
}
agent z {
    provider "main"
    world {
        profile "files"
        agent "z"
    }
}
"#;

    #[test]
    fn test_agents_name_a_world_or_hold_their_own() {
        let config = Config::parse(WORLDS, Path::new("iv.kdl")).unwrap();
        assert_eq!(config.worlds.keys().collect::<Vec<_>>(), ["shared", "z"]);
        let image = build(&config).unwrap();
        assert_eq!(image.agents["x"].world.as_deref(), Some("shared"));
        assert_eq!(image.agents["y"].world.as_deref(), Some("shared"));
        assert_eq!(image.agents["z"].world.as_deref(), Some("z"));
    }

    #[test]
    fn test_inline_world_may_be_named() {
        let config = Config::parse(
            "provider main\nagent a {\n    provider \"main\"\n    world tools {\n    }\n}\n\
             agent b {\n    provider \"main\"\n    using \"tools\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(config.agents["a"].world.as_deref(), Some("tools"));
        build(&config).unwrap();
    }

    #[test]
    fn test_worlds_must_be_named_once() {
        let error = Config::parse(
            "world a {\n}\nagent a {\n    provider \"main\"\n    world {\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 5: world `a` is defined twice"
        );
        let error = Config::parse(
            "agent a {\n    provider \"main\"\n    using \"b\"\n    world {\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 4: agent `a` has both `using` and `world`; use one"
        );
    }

    #[test]
    fn test_build_rejects_an_unknown_world() {
        let config = Config::parse(
            "provider main\nagent a {\n    provider \"main\"\n    using \"nope\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `a` uses unknown world `nope`"
        );
    }

    #[test]
    fn test_agents_may_call_each_other_in_cycles() {
        let config = Config::parse(
            "provider main\nagent a {\n    provider \"main\"\n    world {\n        agent \"b\"\n    \
             }\n}\nagent b {\n    provider \"main\"\n    world {\n        agent \"a\"\n        \
             agent \"b\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runtime = assemble(&config, &runner(""), &services(), &Registry::builtin()).unwrap();
        assert_eq!(runtime.agents.keys().collect::<Vec<_>>(), ["a", "b"]);
    }

    /// Links `WORLDS` against `runner`, returning the root each linking of
    /// `files` was configured with.
    fn roots(runner: &RunnerConfig) -> Result<Vec<Value>, ConfigError> {
        let config = Config::parse(WORLDS, Path::new("iv.kdl")).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = seen.clone();
        let mut registry = Registry::builtin();
        registry.register("fs", move |request: &ivagent::interface::Request<'_>| {
            capture.lock().unwrap().push(request.config["root"].clone());
            tools::fs::provide(request)
        });
        assemble(&config, runner, &services(), &registry)?;
        Ok(seen.lock().unwrap().clone())
    }

    #[test]
    fn test_world_config_overrides_profile_config() {
        let runner = runner(
            "profile files {\n    root \"/everywhere\"\n}\nworld z {\n    profile files {\n        \
             root \"/z\"\n    }\n}\n",
        );
        // `shared` links `files` once, for both of its agents.
        assert_eq!(roots(&runner).unwrap(), [json!("/everywhere"), json!("/z")]);
    }

    #[test]
    fn test_link_checks_world_config() {
        let error = roots(&runner(
            "world nope {\n}\nworld z {\n    profile other {\n    }\n}\n",
        ))
        .unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            [
                "the runner configures world `nope`, which the image doesn't have",
                "the runner configures profile `other` in world `z`, which doesn't use it",
            ]
        );
    }
}
