//! Configuration: loads `iv.kdl` and assembles providers, worlds, and agents
//! into runnable patches.
//!
//! A profile names an interface, from the prelude (`std.kdl`) or the
//! document. Assembly links each profile to an implementation registered for
//! its interface, checking that the implementation satisfies it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivagent::interface::ProfileError;
use ivagent::tools;
use ivagent::{
    Agent, AgentError, Interface, Linked, ProfileSpec, Registry, Rename, START, Services, Template,
    TemplateError, ToolProfile, World,
};
use ivcore::{Patch, Schema};
use ivllm::{OpenAiCompatible, OpenAiConfig, Provider, SendReasoning, ToolDefinition};

mod parse;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: Option<String>,
    /// The agent the TUI opens with. Defaults to the first agent.
    pub default_agent: Option<String>,
    pub providers: IndexMap<String, ProviderConfig>,
    /// The prelude's interfaces, then the document's.
    pub interfaces: IndexMap<String, Arc<Interface>>,
    pub profiles: IndexMap<String, ProfileSpec>,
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
pub struct AgentConfig {
    pub provider: String,
    pub system: String,
    /// The prompt template; the agent's input schema is inferred from it.
    pub prompt: String,
    /// What the agent can use: profiles and other agents.
    pub world: Vec<WorldEntry>,
    /// The exit requirement: tools the agent must conclude by calling.
    pub exits: Vec<ExitConfig>,
    pub max_turns: usize,
    /// Describes the agent to callers that use it as a tool.
    pub description: Option<String>,
}

/// One item in an agent's `world { }` block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorldEntry {
    /// A profile's tools, renamed by `as=` for this use.
    Profile {
        profile: String,
        rename: Option<Rename>,
    },
    /// One tool that calls an agent, making it a subagent. The tool is named
    /// after the agent unless `as=` names it, and `description=` overrides
    /// the agent's description.
    Agent {
        agent: String,
        name: Option<String>,
        description: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub struct ExitConfig {
    pub name: String,
    pub description: String,
    pub parameters: Schema,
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
    #[error("agent `{agent}` uses unknown agent `{callee}`")]
    UnknownCallee { agent: String, callee: String },
    #[error("provider `{provider}` reads its API key from `{var}`, which is not set")]
    MissingKey { provider: String, var: String },
    #[error("agent `{agent}` has an invalid prompt: {source}")]
    Template {
        agent: String,
        source: TemplateError,
    },
    #[error("agents call each other in a cycle: {0}")]
    Cycle(String),
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error("agent `{agent}`: {source}")]
    Agent { agent: String, source: AgentError },
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_owned(),
            source,
        })?;
        Self::parse(&text, path)
    }

    /// Parses `text` as if read from `path`, against whose directory
    /// relative paths resolve.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        let mut config = parse::config(text, path)?;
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

/// Builds every configured agent, linking each profile to the factory
/// `registry` holds for its interface. Agents used as tools by other agents
/// are built first; cycles are rejected.
pub fn assemble(
    config: &Config,
    services: &Services,
    registry: &Registry,
) -> Result<Runtime, ConfigError> {
    let mut providers: IndexMap<&str, Arc<dyn Provider>> = IndexMap::new();
    for (name, provider) in &config.providers {
        providers.insert(name, build_provider(name, provider)?);
    }
    let mut linked = IndexMap::new();
    for (name, profile) in &config.profiles {
        linked.insert(name.as_str(), registry.link(profile, &config.root)?);
    }
    let mut assembler = Assembler {
        config,
        services,
        providers,
        linked,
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
    linked: IndexMap<&'a str, Linked>,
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
        for entry in &config.world {
            profiles.push(self.entry(name, entry)?);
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

    /// Returns the tool profile `agent` gets for one item of its world.
    fn entry(&mut self, agent: &str, entry: &WorldEntry) -> Result<ToolProfile, ConfigError> {
        match entry {
            WorldEntry::Profile { profile, rename } => {
                let linked = self.linked.get(profile.as_str()).ok_or_else(|| {
                    ConfigError::UnknownProfile {
                        agent: agent.to_owned(),
                        profile: profile.clone(),
                    }
                })?;
                Ok(linked.instantiate(rename.as_ref())?)
            }
            WorldEntry::Agent {
                agent: callee,
                name,
                description,
            } => {
                let Some(callee_config) = self.config.agents.get(callee) else {
                    return Err(ConfigError::UnknownCallee {
                        agent: agent.to_owned(),
                        callee: callee.clone(),
                    });
                };
                let description = description
                    .clone()
                    .or_else(|| callee_config.description.clone())
                    .unwrap_or_else(|| format!("Delegates to the `{callee}` agent."));
                let patch = self.agent(callee)?;
                let tool = name.as_deref().unwrap_or(callee);
                Ok(
                    tools::patch::profile(tool, description, patch, START.into())
                        .expect("every agent's patch has a `start` hook"),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use ivagent::{AllowAll, MemoryStore, Registry, Services, World, tools};
    use serde_json::json;

    use super::{Config, ConfigError, WorldEntry, assemble};

    // MARK: Linking

    #[test]
    fn test_assemble_names_the_mismatched_tool_and_parameter() {
        let config = Config::parse(
            r#"
provider local {
    kind "openai"
    base_url "http://localhost:1234/v1"
    model "m"
}
interface shell {
    config {
        param root "string"
        param allow "array" items="string"
    }
    tool run {
        param args "string"
    }
}
profile shell {
    interface "shell"
    config {
        root "."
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
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let mut registry = Registry::builtin();
        registry.register("shell", tools::command::provide);
        let error = assemble(&config, &services, &registry).unwrap_err();
        assert!(matches!(error, ConfigError::Profile(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "profile `shell` doesn't satisfy interface `shell` (1 problem):\n  tool `run`, \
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
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let error = assemble(&config, &services, &Registry::builtin()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "profile `tracker`: no implementation of interface `issues` is registered"
        );
    }

    #[test]
    fn test_except_removes_tools_from_spec_and_binding() {
        let config = Config::parse(
            r#"
profile reader {
    interface "fs"
    except "write_file" "edit_file" "delete_file"
    config {
        root "."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link(&config.profiles["reader"], &config.root)
            .unwrap();
        let profile = linked.instantiate(None).unwrap();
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
    config {
        root "~/.cargo/registry/src"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link(&config.profiles["deps"], &config.root)
            .unwrap();
        let profile = linked
            .instantiate(Some(&"deps_*".parse().unwrap()))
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
    config {
        root "."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link(&config.profiles["workspace"], &config.root)
            .unwrap();
        let instructions = linked.instantiate(None).unwrap().instructions.unwrap();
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
    config {
        root "."
        allow "cargo check"
        allow "cargo test"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            config.profiles["cargo"].config,
            json!({"root": ".", "allow": ["cargo check", "cargo test"]})
        );
        let linked = Registry::builtin()
            .link(&config.profiles["cargo"], &config.root)
            .unwrap();
        let profile = linked.instantiate(None).unwrap();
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
        assert_eq!(
            config.agents["a"].world,
            [
                WorldEntry::Profile {
                    profile: "deps".to_owned(),
                    rename: Some("deps_*".parse().unwrap()),
                },
                WorldEntry::Agent {
                    agent: "b".to_owned(),
                    name: Some("ask".to_owned()),
                    description: Some("Asks b.".to_owned()),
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
    config {
        root "."
    }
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
    fn test_config_must_conform_to_interface_schema() {
        let error = Config::parse(
            r#"
profile cargo {
    interface "command"
    config {
        root "."
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: profile `cargo` has invalid config for interface \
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
    config {
        root "."
    }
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
    fn test_schemaless_config_infers_arrays_and_objects() {
        let config = Config::parse(
            r#"
interface issues {
    tool search_issues
}
profile tracker {
    interface "issues"
    config {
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
            config.profiles["tracker"].config,
            json!({
                "endpoint": "https://example.com",
                "label": ["bug", "p1"],
                "scopes": ["read", "write"],
                "limits": {"per_minute": 60},
            })
        );
    }

    // MARK: The workspace's configuration

    #[test]
    fn test_iv_kdl_assembles() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        let config = Config::load(&path).unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            proxy: Arc::new(AllowAll),
        };
        let runtime = assemble(&config, &services, &Registry::builtin()).unwrap();
        assert!(runtime.agents.contains_key(&runtime.default_agent));
    }
}
