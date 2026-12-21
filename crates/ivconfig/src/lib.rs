//! Configuration: builds `iv.kdl` into an image, and loads `runner.kdl`, the
//! deployment an image is linked against.
//!
//! `iv.kdl` says what the harness is. A world holds profiles, each naming an
//! interface: from the prelude (`std.kdl`), the document, or one generated
//! for each patch (`patch:<name>`, with a tool per hook). A world is a type: `instance <name> "<world>"` instantiates it,
//! and patches' nodes (an agent's or script's `using`, a call's address)
//! name instances, never worlds. An agent is a patch node: it names a provider slot and the
//! instance it uses. The [`build`] validates the graph and emits an
//! [`Image`]. `runner.kdl` says where the harness runs: the
//! provider filling each slot, MCP servers implementing interfaces
//! (`implement`), the database, and the root relative profile paths
//! resolve against.
//!
//! A profile's parameters split the same way. Its *binding* (`binding { }`
//! in `iv.kdl`) is build-time parameterization, baked into the image and
//! visible to model-facing text. Its *configuration* (`instance <name> {
//! profile <name> { } }` in `runner.kdl`) is supplied when the runner links
//! the image, per instance. Each interface declares which of its keys are
//! which. A runner instance's `implement <profile> { }` implements one of
//! its profiles with an MCP server.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivagent::interface::ProfileError;
use ivagent::mcp::oauth::Browser;
use ivagent::mcp::{McpServer, Transport};
use ivagent::{
    Address, AddressError, AgentSpec, CALL, CallArgs, Capability, Deployment, Depth,
    FactoryBinding, Image, ImageInstance, ImageProfile, InstanceConfig, InstanceFactory,
    InstanceOwner, Interface, LinkFailure, LocalFactory, NEXT, OBJECT, ObjectArgs, PATCH_INTERFACE,
    ProfileSpec, ProviderBinding, ProviderPath, Registry, RemoteFactory, Runtime, SCRIPT, START,
    ScriptArgs, Services, Slot, Text, Trigger, TriggerError, TriggerSpec,
};
use ivcore::{Edge, IntrinsicRef, NodeSpec, PatchSpec, Schema};
use ivllm::{
    Anthropic, AnthropicConfig, Apple, AppleConfig, Bedrock, BedrockConfig, Mistral, MistralConfig,
    OpenAiCompatible, OpenAiConfig, Provider, SendReasoning,
};

mod import;
mod parse;

pub use import::{Import, import};

/// What the harness is: `iv.kdl`, parsed.
#[derive(Clone, Debug)]
pub struct Config {
    /// The module's world, unnamed: what its consumers reach. Each
    /// profile is a patch's interface, `patch:<name>`.
    pub exports: World,
    /// Provider requirement slots, with the requirements they declare.
    pub slots: IndexMap<String, Slot>,
    /// The prelude's interfaces, then the document's, then each patch's.
    pub interfaces: IndexMap<String, Arc<Interface>>,
    /// World definitions, by name.
    pub worlds: IndexMap<String, World>,
    /// Instances of the worlds, by name.
    pub instances: IndexMap<String, ImageInstance>,
    pub patches: IndexMap<String, PatchConfig>,
    /// Imported modules, by the world each one's export is here.
    pub modules: IndexMap<String, Config>,
}

/// A patch as written: its nodes, by id, and the edges their outputs name.
#[derive(Clone, Debug, Default)]
pub struct PatchConfig {
    /// Describes the patch to callers, as its interface's tool, resolved
    /// for each caller's provider.
    pub description: Option<Text>,
    pub nodes: IndexMap<String, PatchNode>,
    pub edges: Vec<Edge>,
}

/// A node of a patch.
#[derive(Clone, Debug)]
pub enum PatchNode {
    /// An entry point, taking the schema.
    Hook(Schema),
    /// An exit, carrying the schema.
    Terminal(Schema),
    /// Calls a tool of an instance's profile.
    Call(CallArgs),
    /// Runs JavaScript, which calls the tools of an instance's profiles.
    Script(Box<ScriptArgs>),
    /// Renders templates into an object of strings.
    Render(ObjectArgs),
    /// Runs an agent, named `<patch>/<node>`; its outputs are its exits.
    Agent(Box<AgentSpec>),
    /// Continues the call an intercepting patch is handling.
    Next,
    Wait,
    Select,
}

impl PatchConfig {
    /// Returns the patch as data, embedding each agent's internal patch.
    pub fn spec(&self, name: &str) -> PatchSpec {
        let intrinsic = |name: &str, args: serde_json::Value| {
            NodeSpec::Intrinsic(IntrinsicRef {
                name: name.to_owned(),
                args,
            })
        };
        let nodes = self
            .nodes
            .iter()
            .map(|(id, node)| {
                let spec = match node {
                    PatchNode::Hook(schema) => NodeSpec::Hook {
                        schema: schema.clone(),
                    },
                    PatchNode::Terminal(schema) => NodeSpec::Terminal {
                        schema: schema.clone(),
                    },
                    PatchNode::Call(args) => intrinsic(
                        CALL,
                        serde_json::to_value(args).expect("call arguments serialize"),
                    ),
                    PatchNode::Script(args) => intrinsic(
                        SCRIPT,
                        serde_json::to_value(args).expect("script arguments serialize"),
                    ),
                    PatchNode::Render(args) => intrinsic(
                        OBJECT,
                        serde_json::to_value(args).expect("render arguments serialize"),
                    ),
                    PatchNode::Agent(agent) => NodeSpec::Patch {
                        patch: agent.patch(),
                        hook: START.into(),
                    },
                    PatchNode::Next => intrinsic(NEXT, serde_json::json!({})),
                    PatchNode::Wait => NodeSpec::Wait,
                    PatchNode::Select => NodeSpec::Select,
                };
                (id.as_str().into(), spec)
            })
            .collect();
        PatchSpec {
            name: name.into(),
            nodes,
            edges: self.edges.clone(),
        }
    }
}

/// A world: its profiles, by name.
pub type World = IndexMap<String, ProfileSpec>;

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
    /// Commands and keys that call patches, by name; see
    /// [`RunnerConfig::triggers`].
    pub triggers: IndexMap<String, TriggerSpec>,
    /// Shows MCP servers' OAuth authorization URLs.
    pub browser: Arc<dyn Browser>,
    /// Layers between the image's declared tools and their implementations,
    /// in the order listed.
    pub middleware: Vec<ivagent::Layer>,
    /// Configuration by instance and profile; see
    /// [`RunnerConfig::instance_config`].
    pub(crate) instances: parse::RunnerInstances,
    /// How it makes instances of each world, by world; see
    /// [`RunnerConfig::factories`].
    pub(crate) worlds: IndexMap<String, parse::RunnerWorld>,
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
    /// Apple's on-device model, through `fm serve`.
    Apple {
        /// The `fm` program, spawned on first use.
        command: String,
        /// An `fm serve --socket` already running, in place of spawning.
        socket: Option<PathBuf>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    },
    /// Mistral's chat completions API.
    Mistral {
        base_url: String,
        model: String,
        /// The environment variable holding the API key; by default
        /// `MISTRAL_API_KEY`.
        api_key_env: String,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        reasoning_effort: Option<String>,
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
    #[error(
        "the image exports nothing; export a patch as a profile, \
         `export {{ profile <name> \"patch:<patch>\" }}`"
    )]
    NoExports,
    #[error("agent `{agent}` uses unknown provider slot `{slot}`")]
    UnknownSlot { agent: String, slot: String },
    #[error("agent `{agent}` uses unknown instance `{instance}`")]
    UnknownInstance { agent: String, instance: String },
    #[error("instance `{instance}` instantiates unknown world `{world}`")]
    UnknownWorld { instance: String, world: String },
    #[error("module `{world}`: {source}")]
    Module {
        world: String,
        source: Box<ConfigError>,
    },
    #[error("instance `{instance}`: {message}")]
    ModuleInput { instance: String, message: String },
    #[error("world `{world}` has no instance; name one with `instance \"<name>\" \"{world}\"`")]
    UninstantiatedWorld { world: String },
    #[error(
        "patch `{patch}` uses instance `{instance}`, which belongs to patch `{owner}`; a patch's \
         instances are its own"
    )]
    ForeignInstance {
        patch: String,
        instance: String,
        owner: String,
    },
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
    #[error(transparent)]
    Trigger(#[from] TriggerError),
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::parse(&read(path)?, path)
    }

    /// Parses `text` as if read from `path`.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        parse::config(text, path)
    }

    /// Returns each patch's agents, named `<patch>/<node>`.
    pub fn agents(&self) -> impl Iterator<Item = &AgentSpec> {
        self.patches.values().flat_map(|patch| {
            patch.nodes.values().filter_map(|node| match node {
                PatchNode::Agent(agent) => Some(agent.as_ref()),
                _ => None,
            })
        })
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

    /// Returns the MCP server implementing `name`, an interface or a
    /// profile's address, `<instance>/<profile>`, spawned in the runner's
    /// root.
    pub fn implementation(&self, name: &str) -> Result<Option<Transport>, AddressError> {
        let transport = if name.contains('/') {
            let address = Address::parse_at(name, Depth::Profile)?;
            let profile = address.profile.as_deref().expect("a profile's address");
            self.instances.implementation(&address.instance, profile)
        } else {
            self.implementations.get(name)
        };
        let Some(transport) = transport else {
            return Ok(None);
        };
        let mut transport = transport.clone();
        if let Transport::Stdio { dir, .. } = &mut transport {
            self.root.clone_into(dir);
        }
        Ok(Some(transport))
    }

    /// Returns `base` with the runner's MCP servers registered.
    pub fn registry(&self, base: &Registry) -> Registry {
        let mut registry = base.clone();
        for (interface, transport) in &self.implementations {
            registry.register_remote(
                interface.clone(),
                Arc::new(McpServer::new(transport.clone()).with_browser(self.browser.clone())),
            );
        }
        registry
    }

    /// Returns how the runner configures each instance's profiles, shaped
    /// by the config schema `image` gives each profile's interface, with
    /// each instance's MCP servers.
    pub fn instance_config(
        &self,
        image: &Image,
    ) -> Result<IndexMap<String, InstanceConfig>, ConfigError> {
        self.instances.config(image, &self.root, &self.browser)
    }

    /// Binds the runner's triggers to the patches `runtime` linked, checking
    /// each hook takes text.
    /// Returns how the runner makes instances of each world, by world: the
    /// `local` factory makes directories under `$IV_STATE_DIR/instances`.
    pub fn factories(&self) -> IndexMap<String, FactoryBinding> {
        self.worlds
            .iter()
            .map(|(world, spec)| {
                let factory: Arc<dyn InstanceFactory> = match &spec.factory {
                    parse::FactorySpec::Local { seed } => Arc::new(LocalFactory {
                        seed: seed.as_ref().map(|seed| self.root.join(seed)),
                        dir: ivagent::mcp::oauth::state_dir().join("instances"),
                    }),
                    parse::FactorySpec::Remote(transport) => {
                        let mut transport = transport.clone();
                        if let Transport::Stdio { dir, .. } = &mut transport {
                            self.root.clone_into(dir);
                        }
                        let server = McpServer::new(transport).with_browser(self.browser.clone());
                        Arc::new(RemoteFactory {
                            remote: Arc::new(server),
                        })
                    }
                };
                (world.clone(), FactoryBinding::new(factory, spec.max))
            })
            .collect()
    }

    pub fn triggers(&self, runtime: &Runtime) -> Result<Vec<Trigger>, ConfigError> {
        Ok(runtime.triggers(&self.triggers)?)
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

/// Checks what `instance` passes as its world's module's inputs: an
/// instance for each one, of a world with the same profiles, that a node
/// using `instance` may use too.
fn check_inputs(config: &Config, name: &str, instance: &ImageInstance) -> Result<(), ConfigError> {
    let error = |message: String| ConfigError::ModuleInput {
        instance: name.to_owned(),
        message,
    };
    let Some(module) = config.modules.get(&instance.world) else {
        if instance.inputs.is_empty() {
            return Ok(());
        }
        return Err(error(format!(
            "it passes inputs, but `{}` is no module's world",
            instance.world
        )));
    };
    let expected: IndexMap<&String, &ImageInstance> = module
        .instances
        .iter()
        .filter(|(_, instance)| instance.owner == InstanceOwner::Input)
        .collect();
    for (input, expects) in &expected {
        let passed = instance.inputs.get(*input).ok_or_else(|| {
            error(format!(
                "module `{}` takes input `{input}`, an instance of its world `{}`; pass one with \
                 `input {input} \"<instance>\"`",
                instance.world, expects.world
            ))
        })?;
        let source = config
            .instances
            .get(passed)
            .ok_or_else(|| error(format!("input `{input}`: there's no instance `{passed}`")))?;
        if let InstanceOwner::Patch { patch } = &source.owner
            && instance.owner != source.owner
        {
            return Err(error(format!(
                "input `{input}`: instance `{passed}` belongs to patch `{patch}`, so only an \
                 instance declared in `{patch}` may pass it"
            )));
        }
        let shape = |world: &World| -> Vec<(String, String)> {
            world
                .iter()
                .map(|(profile, spec)| (profile.clone(), spec.interface.name.clone()))
                .collect()
        };
        let wants = module
            .worlds
            .get(&expects.world)
            .map(shape)
            .unwrap_or_default();
        // An unknown world is reported where the instance is checked.
        let Some(has) = config.worlds.get(&source.world).map(shape) else {
            continue;
        };
        if wants != has {
            let list = |shape: &[(String, String)]| {
                shape
                    .iter()
                    .map(|(profile, interface)| format!("{profile} \"{interface}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(error(format!(
                "input `{input}`: module `{}` wants profiles [{}], but `{passed}`'s world `{}` \
                 has [{}]",
                instance.world,
                list(&wants),
                source.world,
                list(&has)
            )));
        }
    }
    if let Some(input) = instance
        .inputs
        .keys()
        .find(|input| !expected.contains_key(input))
    {
        return Err(error(format!(
            "module `{}` takes no input `{input}`",
            instance.world
        )));
    }
    Ok(())
}

/// Validates `config` and builds its image. Each slot's requirements are
/// those it declares plus those its agents imply, e.g. structured output
/// for an agent with exits. Agents may call each other in cycles: an agent
/// is called by name when its tool runs.
pub fn build(config: &Config) -> Result<Image, ConfigError> {
    let mut modules = IndexMap::with_capacity(config.modules.len());
    for (world, module) in &config.modules {
        let image = build(module).map_err(|source| ConfigError::Module {
            world: world.clone(),
            source: Box::new(source),
        })?;
        modules.insert(world.clone(), image);
    }
    for (name, instance) in &config.instances {
        check_inputs(config, name, instance)?;
    }
    let mut tools = IndexMap::with_capacity(config.worlds.len());
    for (name, world) in &config.worlds {
        tools.insert(name.as_str(), world_tools(name, world)?);
    }
    for (name, instance) in &config.instances {
        if !config.worlds.contains_key(&instance.world) {
            return Err(ConfigError::UnknownWorld {
                instance: name.clone(),
                world: instance.world.clone(),
            });
        }
    }
    // A world no instance names can't be used.
    if let Some(world) = config.worlds.keys().find(|world| {
        !config
            .instances
            .values()
            .any(|instance| &instance.world == *world)
    }) {
        return Err(ConfigError::UninstantiatedWorld {
            world: world.clone(),
        });
    }
    // A patch's instances are its nodes' alone.
    for (patch, spec) in &config.patches {
        for node in spec.nodes.values() {
            let instance = match node {
                PatchNode::Call(args) => Some(&args.tool.instance),
                PatchNode::Script(args) => args.instance.as_ref(),
                PatchNode::Agent(agent) => agent.instance.as_ref(),
                _ => None,
            };
            if let Some(instance) = instance
                && let Some(ImageInstance {
                    owner: InstanceOwner::Patch { patch: owner },
                    ..
                }) = config.instances.get(instance)
                && owner != patch
            {
                return Err(ConfigError::ForeignInstance {
                    patch: patch.clone(),
                    instance: instance.clone(),
                    owner: owner.clone(),
                });
            }
        }
    }
    let mut slots = config.slots.clone();
    for spec in config.agents() {
        let has_tools = match &spec.instance {
            None => false,
            Some(instance) => {
                let world = config
                    .instances
                    .get(instance)
                    .ok_or_else(|| ConfigError::UnknownInstance {
                        agent: spec.name.clone(),
                        instance: instance.clone(),
                    })?
                    .world
                    .as_str();
                let names = &tools[world];
                if let Some(exit) = spec.exits.iter().find(|exit| names.contains(&exit.name)) {
                    return Err(ConfigError::ShadowedExit {
                        agent: spec.name.clone(),
                        world: world.to_owned(),
                        exit: exit.name.clone(),
                    });
                }
                !names.is_empty()
            }
        };
        let slot = slots
            .get_mut(&spec.provider)
            .ok_or_else(|| ConfigError::UnknownSlot {
                agent: spec.name.clone(),
                slot: spec.provider.clone(),
            })?;
        for requirement in spec.requirements(has_tools) {
            if !slot.requires.contains(&requirement) {
                slot.requires.push(requirement);
            }
        }
    }
    // Checked last, so a module's own errors come first.
    if config.exports.is_empty() {
        return Err(ConfigError::NoExports);
    }
    let used: HashSet<&str> = config
        .worlds
        .values()
        .flat_map(IndexMap::values)
        .map(|profile| profile.interface.name.as_str())
        .collect();
    Ok(Image {
        exports: config
            .exports
            .iter()
            .map(|(profile, spec)| {
                let patch = spec.interface.name.strip_prefix(PATCH_INTERFACE);
                let patch = patch.expect("exports are patches' interfaces");
                (profile.clone(), patch.to_owned())
            })
            .collect(),
        slots,
        interfaces: config
            .interfaces
            .iter()
            .filter(|(name, _)| used.contains(name.as_str()))
            .map(|(name, interface)| (name.clone(), Interface::clone(interface)))
            .collect(),
        worlds: config
            .worlds
            .iter()
            .map(|(name, world)| {
                let profiles = world
                    .iter()
                    .map(|(name, profile)| (name.clone(), ImageProfile::from(profile)))
                    .collect();
                (name.clone(), profiles)
            })
            .collect(),
        instances: config.instances.clone(),
        modules,
        patches: config
            .patches
            .iter()
            .map(|(name, patch)| (name.clone(), patch.spec(name)))
            .collect(),
    })
}

/// Returns the names of world `name`'s tools, checking that each profile
/// selects tools its interface has and that their names are distinct after
/// renaming.
fn world_tools(name: &str, world: &World) -> Result<HashSet<String>, ConfigError> {
    let mut names = HashSet::new();
    for profile in world.values() {
        for tool in profile.check()? {
            let tool = profile
                .rename
                .as_ref()
                .map_or_else(|| tool.name.clone(), |rename| rename.apply(&tool.name));
            if !names.insert(tool.clone()) {
                return Err(ConfigError::DuplicateTool {
                    world: name.to_owned(),
                    tool,
                });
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
    let instances = runner.instance_config(&image)?;
    let registry = runner.registry(registry);
    let factories = runner.factories();
    Ok(image.link(Deployment {
        registry: &registry,
        services,
        providers: &providers,
        instances: &instances,
        factories: &factories,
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
        ProviderKind::Apple {
            command,
            socket,
            max_tokens,
            temperature,
        } => Ok(Arc::new(Apple::new(
            name,
            AppleConfig {
                command: command.clone(),
                socket: socket.clone(),
                max_tokens: *max_tokens,
                temperature: *temperature,
            },
        ))),
        ProviderKind::Mistral {
            base_url,
            model,
            api_key_env,
            max_tokens,
            temperature,
            reasoning_effort,
        } => Ok(Arc::new(Mistral::new(
            name,
            MistralConfig {
                base_url: base_url.clone(),
                model: model.clone(),
                api_key: api_key(name, api_key_env)?,
                max_tokens: *max_tokens,
                temperature: *temperature,
                reasoning_effort: reasoning_effort.clone(),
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
        Caller, Capability, ExportAddress, Image, ImageError, LayerKind, LinkProblem, MemoryStore,
        Pattern, ProviderPath, Registry, SCRIPT, ScriptArgs, Selector, Services, World, tools,
    };
    use serde_json::{Value, json};

    use ivagent::mcp::oauth::OAuth;
    use ivagent::mcp::{Auth, Transport};
    use ivcore::{PatchSpec, Schema};

    use super::{Config, ConfigError, ProviderKind, RunnerConfig, assemble, build};

    /// Returns the agent of short-form patch `patch`.
    fn agent<'c>(config: &'c Config, patch: &str) -> &'c ivagent::AgentSpec {
        let name = format!("{patch}/{patch}");
        config
            .agents()
            .find(|agent| agent.name == name)
            .unwrap_or_else(|| panic!("no agent `{name}`"))
    }

    /// Returns the instance the agent of short-form patch `patch` uses.
    fn agent_instance(image: &ivagent::Image, patch: &str) -> Option<String> {
        ivagent::agent::embedded(&image.patches[patch])[0]
            .instance
            .clone()
    }

    // MARK: Linking

    #[test]
    fn test_assemble_names_the_mismatched_tool_and_parameter() {
        let config = Config::parse(
            r#"
provider local
interface runner {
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
world a {
    profile runner "runner" {
        binding {
            allow "ls"
        }
    }
}
instance a "a"

export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            middleware: Arc::new([]),
        };
        let mut registry = Registry::builtin();
        registry.register("runner", tools::command::provide);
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
            "instance `a`: profile `runner` doesn't satisfy interface `runner` (1 problem):\n  tool `run`, \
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
provider local
world a {
    profile tracker "issues"
}
instance a "a"

export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            middleware: Arc::new([]),
        };
        let error = assemble(&config, &runner, &services, &Registry::builtin()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        // The agent using the failed profile is skipped, not reported again.
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            [
                "instance `a`: profile `tracker`: no implementation of interface `issues` is registered"
            ]
        );
    }

    #[test]
    fn test_except_removes_tools_from_spec_and_binding() {
        let config = Config::parse(
            r#"
world w {
    profile reader "fs" {
        except "write_file" "edit_file" "delete_file"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.worlds["w"]["reader"], Path::new("."))
            .unwrap();
        let profile = linked.instantiate(&ProviderPath::default()).unwrap();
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
world w {
    profile deps "fs" {
        only "list_dir" "read_file" "search"
        as "deps_*"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.worlds["w"]["deps"], Path::new("."))
            .unwrap();
        let profile = linked.instantiate(&ProviderPath::default()).unwrap();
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
world w {
    profile workspace "fs"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let linked = Registry::builtin()
            .link_profile(&config.worlds["w"]["workspace"], Path::new("."))
            .unwrap();
        let instructions = linked
            .instantiate(&ProviderPath::default())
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
world w {
    profile cargo "command" {
        binding {
            allow "cargo check"
            allow "cargo test"
        }
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            config.worlds["w"]["cargo"].binding,
            json!({"allow": ["cargo check", "cargo test"]})
        );
        let linked = Registry::builtin()
            .link_profile(&config.worlds["w"]["cargo"], Path::new("."))
            .unwrap();
        let profile = linked.instantiate(&ProviderPath::default()).unwrap();
        assert_eq!(
            profile.tools[0].definition.description,
            "Runs a command without a shell and returns its exit status and output. Allowed \
             prefixes: `cargo check`, `cargo test`."
        );
    }

    // MARK: Parsing

    #[test]
    fn test_rename_with_two_stars_is_an_error() {
        let error = Config::parse(
            r#"
world a {
    profile deps "fs" {
        as "*_*"
    }
}
instance a "a"

export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 4: world `a` profile `deps`: rename `*_*` must be a name, or \
             a pattern with one `*`"
        );
    }

    #[test]
    fn test_world_lists_profiles_and_patches() {
        let config = Config::parse(
            r#"
world a {
    profile deps "fs" {
        only "read_file" "list_dir" "search"
        as "deps_*"
    }
    profile b "patch:b" { as "ask" }
}
instance a "a"

export {
    profile a "patch:a"
    profile b "patch:b"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    description "Asks b." {
        anthropic "Asks b, Claude."
    }
    hook start {
        param question "string"
        out "b"
    }
    agent b {
        provider "local"
        prompt "{{question}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(agent(&config, "a").instance.as_deref(), Some("a"));
        let world = &config.worlds["a"];
        assert_eq!(world.keys().collect::<Vec<_>>(), ["deps", "b"]);
        assert_eq!(world["deps"].rename, Some("deps_*".parse().unwrap()));
        let b = &world["b"];
        assert_eq!(b.interface.name, "patch:b");
        assert_eq!(b.rename, Some("ask".parse().unwrap()));
        let tool = &b.interface.tools[0];
        // Named after, and taking, the patch's hook.
        assert_eq!(tool.name, "start");
        assert_eq!(
            tool.parameters.schema,
            Schema::object([("question", Schema::string())])
        );
        assert_eq!(
            tool.description
                .resolve(&"anthropic".parse().unwrap())
                .map(ToString::to_string),
            Some("Asks b, Claude.".to_owned())
        );
    }

    #[test]
    fn test_world_rejects_an_unknown_patch() {
        let error = Config::parse(
            "world a {\n    profile nope \"patch:nope\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: world `a` profile `nope` uses unknown interface `patch:nope`"
        );
        let error =
            Config::parse("world a {\n    patch \"nope\"\n}\n", Path::new("iv.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 2: world `a`: a patch is a profile of its interface, `profile \
             nope \"patch:nope\"`"
        );
        let error = Config::parse(
            "world a {\n    profile w {\n        interface \"fs\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: world `a` profile `w`: the interface is the profile's \
             argument: `profile w \"fs\"`"
        );
    }

    #[test]
    fn test_retired_agent_syntax_explains_its_replacement() {
        let error = |text: &str| {
            Config::parse(text, Path::new("iv.kdl"))
                .unwrap_err()
                .to_string()
        };
        assert!(error("agent a {\n    provider \"main\"\n}\n").contains(
            "agents are patch nodes now: write `patch \"a\" { hook start { … }; agent a"
        ));
        assert!(error("world a {\n    agent \"b\"\n}\n").contains("`patch \"b\"`"));
        assert!(error("default_agent \"a\"\n").contains("the TUI opens the `chat` profile"));
        assert!(
            error("default_patch \"a\"\n").contains("`export { profile chat \"patch:<patch>\" }`")
        );
        assert!(
            error("patch p {\n    hook start\n    agent a \"b\"\n}\n")
                .contains("agents are written inline now")
        );
        assert!(
            error("patch p {\n    hook start {\n        out \"p\"\n    }\n    agent p {\n        provider \"main\"\n        description \"x\"\n    }\n}\n")
                .contains("belongs to the patch")
        );
    }

    #[test]
    fn test_top_level_profiles_point_to_worlds() {
        let error = Config::parse("profile time {\n}\n", Path::new("iv.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 1: profiles live in worlds now: move profile `time` into a \
             world, e.g. `world \"tools\" { profile \"time\" { … } }`"
        );
        let error =
            RunnerConfig::parse("profile time {\n}\n", Path::new("runner.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 1: profiles live in worlds: configure profile `time` in an \
             instance of its world, e.g. `instance \"tools\" { profile \"time\" { … } }`"
        );
    }

    #[test]
    fn test_selection_must_name_interface_tools() {
        let error = Config::parse(
            r#"
world w {
    profile reader "fs" {
        only "read_file" "cat"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: profile `reader` selects `cat`, which interface `fs` \
             doesn't define"
        );
    }

    #[test]
    fn test_binding_must_conform_to_interface_schema() {
        let error = Config::parse(
            r#"
world w {
    profile cargo "command"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: profile `cargo` has an invalid binding for interface \
             `command` at `$`: missing required property `allow`"
        );
    }

    #[test]
    fn test_text_must_render_for_the_selection() {
        let error = Config::parse(
            r#"
world w {
    profile one "fs" {
        only "read_file"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: profile `one`: instructions: input has no value at \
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
    fn test_tools_declare_what_they_return() {
        let config = Config::parse(
            r#"
interface clock {
    tool now {
        returns "object" {
            param now "string"
            param zone "string" optional=#true
        }
    }
    tool tick {
        returns "object" open=#true
    }
    tool raw {
        returns "any"
    }
    tool unsaid
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let returns = |tool: &str| {
            serde_json::Value::from(
                config.interfaces["clock"]
                    .tool(tool)
                    .unwrap()
                    .returns
                    .clone(),
            )
        };
        assert_eq!(
            returns("now"),
            json!({
                "type": "object",
                "properties": {"now": {"type": "string"}, "zone": {"type": "string"}},
                "required": ["now"],
                "additionalProperties": false,
            })
        );
        assert_eq!(returns("tick"), json!({"type": "object", "properties": {}}));
        assert_eq!(returns("raw"), json!({}));
        assert_eq!(returns("unsaid"), json!({}));
        assert_eq!(
            parse_error(
                r#"
interface clock {
    tool now {
        returns "string" open=#true
    }
}
"#
            ),
            "parsing `iv.kdl`: line 4: interface `clock` tool `now` returns: only an object may \
             be `open=`"
        );
    }

    // MARK: Patches

    const PATCH_HARNESS: &str = r#"
provider main
world code {
    profile time
}
instance code "code"
"#;

    fn patch_error(patch: &str) -> String {
        parse_error(&format!("{PATCH_HARNESS}{patch}"))
    }

    #[test]
    fn test_patch_interfaces_have_a_tool_per_hook() {
        let config = Config::parse(
            r#"
export {
    profile one "patch:one"
    profile two "patch:two"
}

patch one {
    hook go {
        param text "string"
        out "done"
    }
    terminal done
}
patch two {
    hook a {
        out "done"
    }
    hook b {
        out "done"
    }
    terminal done
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let one = &config.interfaces["patch:one"];
        assert_eq!(one.tools[0].name, "go");
        assert_eq!(
            one.tools[0].parameters.schema,
            Schema::object([("text", Schema::string())])
        );
        let two = &config.interfaces["patch:two"];
        assert_eq!(
            two.tools.iter().map(|tool| &tool.name).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn test_patch_nodes_route_their_outputs() {
        let config = Config::parse(
            &format!(
                r#"{PATCH_HARNESS}
export {{
    profile p "patch:p"
}}

patch p {{
    hook start {{
        out "clock" "ask"
    }}
    call clock "code/time/now" {{
        success "first"
        error "first"
    }}
    render ask {{
        field question "{{{{.}}}}"
        out "helper"
    }}
    agent helper {{
        provider "main"
        system "Help."
        prompt "{{{{question}}}}"
        reply "first"
    }}
    select first {{
        out "done"
    }}
    terminal done
}}
"#
            ),
            Path::new("iv.kdl"),
        )
        .unwrap();
        let spec = build(&config).unwrap().patches["p"].clone();
        let edges: Vec<String> = spec.edges.iter().map(ToString::to_string).collect();
        assert_eq!(
            edges,
            [
                "start.out -> clock",
                "start.out -> ask",
                "clock.success -> first",
                "clock.error -> first",
                "ask.out -> helper",
                "helper.reply -> first",
                "first.out -> done",
            ]
        );
        assert!(matches!(
            spec.nodes["helper"],
            ivcore::NodeSpec::Patch { .. }
        ));
    }

    #[test]
    fn test_patch_scripts_are_intrinsics() {
        let config = Config::parse(
            &format!(
                r##"{PATCH_HARNESS}
export {{
    profile p "patch:p"
}}

patch p {{
    hook start {{
        param zone "string"
        out "clock"
    }}
    script clock {{
        using "code"
        param zone "string"
        returns "object" {{
            param hour "integer"
        }}
        source #"""
            import {{ now }} from "iv:code/time";
            export default ({{ zone }}) => ({{ hour: new Date(now({{ zone }})).getHours() }});
            """#
        success "done"
        error "done"
    }}
    terminal done
}}
"##
            ),
            Path::new("iv.kdl"),
        )
        .unwrap();
        let spec = build(&config).unwrap().patches["p"].clone();
        let ivcore::NodeSpec::Intrinsic(intrinsic) = &spec.nodes["clock"] else {
            panic!("a script is an intrinsic");
        };
        assert_eq!(intrinsic.name, SCRIPT);
        let args: ScriptArgs = serde_json::from_value(intrinsic.args.clone()).unwrap();
        assert_eq!(args.instance.as_deref(), Some("code"));
        assert!(
            args.source
                .starts_with("import { now } from \"iv:code/time\";\n"),
            "{}",
            args.source
        );
        assert_eq!(args.input, Schema::object([("zone", Schema::string())]));
        assert_eq!(
            serde_json::to_value(&args.returns).unwrap(),
            json!({
                "type": "object",
                "properties": {"hour": {"type": "integer"}},
                "required": ["hour"],
                "additionalProperties": false,
            })
        );
    }

    #[test]
    fn test_patch_errors_name_the_node() {
        let cases = [
            (
                r#"patch p { hook start { out "x" } }"#,
                "line 7: patch `p` hook `start` output `out` goes to unknown node `x`",
            ),
            (
                r#"patch p { hook start { done "end" }; terminal end }"#,
                "line 7: patch `p` hook `start` has no output `done`; its outputs are `out`",
            ),
            (
                r#"patch p { hook a { out "b" }; hook b }"#,
                "line 7: patch `p` hook `a` output `out` goes to hook `b`; hooks have no \
                 incoming edges",
            ),
            (
                r#"patch p { hook a; call c "code/time/later" }"#,
                "line 7: patch `p` call `c`: profile `time` doesn't select a tool `later`",
            ),
            (
                r#"patch p { hook a; call c "nope/time/now" }"#,
                "line 7: patch `p` call `c` names unknown instance `nope`",
            ),
            (
                r#"patch p { hook a; agent b "nobody" }"#,
                "line 7: patch `p` agent `b`: agents are written inline now: give this node \
                 agent `nobody`'s definition, `agent b { provider …; prompt …; exit … }`, beside \
                 its routes",
            ),
            (
                r#"patch p { hook a; agent b { provider "main"; verdict "a" } }"#,
                "line 7: patch `p` agent `b` has no output `verdict`; its outputs are `reply`",
            ),
            (
                r#"patch p { hook a; script s { using "code" } }"#,
                "line 7: patch `p` script `s` needs its `source`, a module whose default export \
                 runs it",
            ),
            (
                r#"patch p { hook a; script s { using "nowhere"; source "" } }"#,
                "line 7: patch `p` script `s` names unknown instance `nowhere`",
            ),
            (
                r#"patch p { hook a; script s instance="code" { source "" } }"#,
                "line 7: patch `p` script `s`: a script names its instance with `using \
                 \"<instance>\"`, and imports a profile's tools from `iv:<instance>/<profile>`",
            ),
            (
                r#"patch p { hook a; script s { using "code/time"; source "" } }"#,
                "line 7: patch `p` script `s`: `code/time` is `<instance>/<profile>`, but this \
                 takes `<instance>`",
            ),
            (
                r#"patch p { hook a; call c "code/time" }"#,
                "line 7: patch `p` call `c`: `code/time` is `<instance>/<profile>`, but this \
                 takes `<instance>/<profile>/<tool>`",
            ),
            (
                r#"patch p { hook a; call c instance="code" profile="time" tool="now" }"#,
                "line 7: patch `p` call `c`: `call` names its tool by address, e.g. `call c \
                 \"code/workspace/read_file\"`",
            ),
            (
                r#"patch p { terminal t }"#,
                "line 7: patch `p` has no hooks",
            ),
            (
                r#"patch p { hook a; agent { provider "main" } }"#,
                "line 7: `agent` is missing its name",
            ),
            (
                r#"patch p { hook a; loop b }"#,
                "line 7: patch `p` has unknown node kind `loop` (expected hook, terminal, \
                 call, next, script, render, agent, wait or select)",
            ),
        ];
        for (patch, expected) in cases {
            assert_eq!(
                patch_error(patch),
                format!("parsing `iv.kdl`: {expected}"),
                "{patch}"
            );
        }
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
    fn test_enum_params_parse_and_check_as_a_subset() {
        let config = Config::parse(
            r#"
interface modes {
    tool set {
        param mode "enum" {
            value "fast"
            value "slow"
        }
        param levels "array" items="enum" optional=#true {
            value 1
            value 2
        }
        returns "enum" {
            value #true
        }
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let tool = &config.interfaces["modes"].tools[0];
        assert_eq!(
            Value::from(tool.parameters.schema.clone()),
            json!({
                "type": "object",
                "properties": {
                    "mode": {"enum": ["fast", "slow"]},
                    "levels": {"type": "array", "items": {"enum": [1, 2]}},
                },
                "required": ["mode"],
                "additionalProperties": false,
            })
        );
        assert_eq!(Value::from(tool.returns.clone()), json!({"enum": [true]}));
        // A server accepting the interface's values, or more, satisfies it.
        let accepts = |mode: Value| {
            Schema::try_from(json!({
                "type": "object",
                "properties": {"mode": mode, "levels": {"type": "array", "items": {"type": "integer"}}},
                "required": ["mode"],
            }))
            .unwrap()
            .accepts(&tool.parameters.schema)
        };
        assert!(accepts(json!({"enum": ["slow", "fast", "off"]})));
        assert!(accepts(json!({"type": "string"})));
        assert!(!accepts(json!({"enum": ["fast"]})));
    }

    #[test]
    fn test_enum_params_need_unique_values_and_only_enums_take_them() {
        let error = |param: &str| {
            Config::parse(
                &format!("interface i {{\n    tool t {{\n        {param}\n    }}\n}}\n"),
                Path::new("iv.kdl"),
            )
            .unwrap_err()
            .to_string()
        };
        assert_eq!(
            error(r#"param m "enum""#),
            "parsing `iv.kdl`: line 3: interface `i` tool `t` param `m`: an enum needs `value` \
             children, e.g. `value \"fast\"`"
        );
        assert_eq!(
            error(r#"param m "enum" { value "a"; value "a"; }"#),
            "parsing `iv.kdl`: line 3: interface `i` tool `t` param `m`: value \"a\" is listed \
             twice"
        );
        assert_eq!(
            error(r#"param m "string" { value "a"; }"#),
            "parsing `iv.kdl`: line 3: interface `i` tool `t` param `m`: only an enum (or an \
             array of them) takes `value`s"
        );
    }

    #[test]
    fn test_retired_profile_syntax_explains_its_replacement() {
        let error = Config::parse(
            "world w {\nprofile workspace {\n    kind \"fs\"\n}\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: world `w` profile `workspace`: `kind` is now `interface`, e.g. \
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
world w {
    profile tracker "issues" {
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
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            config.worlds["w"]["tracker"].binding,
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
export {
    profile researcher "patch:researcher"
}

patch researcher {
    hook start {
        param question "string"
        out "researcher"
    }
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
        report "report"
    }
    terminal report {
        param answer "string"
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
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        // The agent's internal patch, which the patch's node embeds.
        let node = runtime.exports.profiles()["researcher"]
            .node(&"researcher".into())
            .unwrap();
        let ivcore::NodeKind::Patch { patch, .. } = &node.kind else {
            panic!("an agent node embeds its patch");
        };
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
export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        system {
            anthropic "Hello, Claude."
        }
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            middleware: Arc::new([]),
        };
        let error = assemble(&config, &runner, &services, &Registry::builtin()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.problems.len(), 1, "{failure}");
        assert_eq!(
            failure.problems[0].to_string(),
            "patch `a`: node `facilitator` (`iv:facilitator`): `system` has no variant for \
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
world w {
    profile clock "clock" {
        as "clock_*"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let mut registry = Registry::builtin();
        registry.register("clock", tools::time::provide);
        let linked = registry
            .link_profile(&config.worlds["w"]["clock"], Path::new("."))
            .unwrap();
        let profile = linked
            .instantiate(&"openai:gpt:5".parse().unwrap())
            .unwrap();
        assert_eq!(
            profile.instructions.as_deref(),
            Some("Call `clock_now` whenever the time matters.")
        );
        assert_eq!(
            profile.tools[0].definition.description,
            "Returns the current time."
        );
        let fallback = linked.instantiate(&"anthropic".parse().unwrap()).unwrap();
        assert_eq!(
            fallback.tools[0].definition.description,
            "Returns the time."
        );
    }

    #[test]
    fn test_prompt_variants_must_infer_the_same_input() {
        let error = Config::parse(
            r#"
patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        prompt "{{message}}" {
            anthropic "{{message}} ({{context}})"
        }
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 9: patch `a` agent `a`: every `prompt` variant must infer the same \
             input, but `anthropic` infers {message, context, ..} and the fallback infers \
             {message, ..}"
        );
    }

    #[test]
    fn test_variant_keys_must_be_provider_paths() {
        let error = Config::parse(
            r#"
patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        system "Hi." {
            "anthropic::claude" "Hi, Claude."
        }
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 10: patch `a` agent `a`: `system` variant: `anthropic::claude` is not \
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
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert_eq!(
            runtime.exports.profiles().keys().collect::<Vec<_>>(),
            ["chat", "voice", "voice_stop"]
        );
        runner.triggers(&runtime).unwrap();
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
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        for (profile, patch) in runtime.exports.profiles() {
            let name = &build(&config).unwrap().exports[profile];
            let spec = config.patches[name].spec(name);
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
export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "local"
        system "Hi."
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            middleware: Arc::new([]),
        };
        let error = assemble(&config, &runner, &services, &Registry::default()).unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        assert_eq!(failure.problems.len(), 1, "{failure}");
        assert_eq!(
            failure.problems[0].to_string(),
            "patch `a`: node `render` (`iv:render`): no intrinsic named `iv:render` is registered"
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
        assert_eq!(file["format"], 9);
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
            "the image is format 1; this runner reads format 9"
        );
    }

    #[test]
    fn test_build_derives_slot_requirements() {
        let config = Config::parse(
            r#"
provider main {
    requires "tools"
}
world a {
    profile b "patch:b"
}
instance a "a"

export {
    profile a "patch:a"
    profile b "patch:b"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    hook start {
        param message "string"
        out "b"
    }
    agent b {
        provider "main"
        exit done {
            description "Finishes."
        }
        done "done"
    }
    terminal done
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
                "agent `a/a` has tools and requires `tools`",
                "agent `b/b` has tools and requires `tools`",
                "agent `b/b` has exits and requires `structured_output`",
            ]
        );
        assert_eq!(agent_instance(&image, "a").as_deref(), Some("a"));
        assert_eq!(agent_instance(&image, "b"), None);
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
provider main
provider spare
world a {
    profile tracker "issues"
}
instance a "a"

export {
    profile a "patch:a"
    profile b "patch:b"
    profile c "patch:c"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    hook start {
        param message "string"
        out "b"
    }
    agent b {
        provider "spare"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch c {
    hook start {
        param message "string"
        out "c"
    }
    agent c {
        provider "main"
        exit done {
            description "Finishes."
        }
        done "done"
    }
    terminal done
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
            middleware: Arc::new([]),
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
            "  provider slot `main` (thinkingmachines:inkling:2-mini):\n    agent `c/c` has exits \
             and requires `structured_output`; the provider doesn't declare it\n  provider slot \
             `spare`: the runner doesn't fill it\n  instance `a`: profile `tracker`: no implementation of \
             interface `issues` is registered"
        );
    }

    #[test]
    fn test_capabilities_take_arguments_properties_and_children() {
        let runner = RunnerConfig::parse(
            r#"
provider a {
    kind "openai"
    base_url "http://localhost:1234/v1"
    model "m"
    capabilities "tools" context_size=8192
}
provider b {
    kind "openai"
    base_url "http://localhost:1234/v1"
    model "m"
    capabilities {
        tools
        image
        context_size 32768
    }
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let declared = |name: &str| -> Vec<String> {
            runner.providers[name]
                .capabilities
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(declared("a"), ["tools", "context_size 8192"]);
        assert_eq!(declared("b"), ["tools", "image", "context_size 32768"]);

        for (capabilities, message) in [
            ("{ image 3 }", "provider `p`: `image` takes no value"),
            (
                "{ context_size }",
                "provider `p`: `context_size` needs a value, e.g. `context_size 32768`",
            ),
            (
                "context_size=0",
                "provider `p`: `context_size` must be a positive number of tokens, not `0`",
            ),
            (
                "{ vision }",
                "provider `p`: unknown capability `vision`; expected `tools`, \
              `structured_output`, `image` or `context_size <tokens>`",
            ),
            (
                "context_size=1 { context_size 2 }",
                "provider `p`: `context_size` is declared twice",
            ),
        ] {
            let error = RunnerConfig::parse(
                &format!(
                    "provider p {{\n    kind \"openai\"\n    base_url \"u\"\n    model \"m\"\n    \
                     capabilities {capabilities}\n}}\n"
                ),
                Path::new("runner.kdl"),
            )
            .unwrap_err();
            assert!(error.to_string().ends_with(message), "{error}");
        }
    }

    #[test]
    fn test_slots_request_a_context_size_and_providers_declare_one() {
        let config = Config::parse(
            "provider main {\n    capabilities \"image\" context_size_request=8192\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        let requires: Vec<Capability> = config.slots["main"]
            .requires
            .iter()
            .map(|requirement| requirement.capability)
            .collect();
        assert_eq!(requires, [Capability::Image, Capability::ContextSize(8192)]);

        let error = Config::parse(
            "provider main {\n    capabilities context_size=8192\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("with `context_size_request`"),
            "{error}"
        );
        let error = RunnerConfig::parse(
            "provider p {\n    kind \"openai\"\n    base_url \"u\"\n    model \"m\"\n    \
             capabilities context_size_request=8192\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("declares its window with `context_size`"),
            "{error}"
        );
    }

    #[test]
    fn test_link_checks_image_and_context_size() {
        let config = Config::parse(
            r#"
provider main {
    capabilities {
        image
        context_size_request 32768
    }
}
export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let runner = |capabilities: &str| {
            RunnerConfig::parse(
                &format!(
                    "provider main {{\n    kind \"openai\"\n    base_url \"u\"\n    model \"m\"\n    \
                     capabilities {capabilities}\n}}\n"
                ),
                Path::new("runner.kdl"),
            )
            .unwrap()
        };
        let error = assemble(
            &config,
            &runner("context_size=8192"),
            &services,
            &Registry::builtin(),
        )
        .unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            [
                "provider slot `main`:\n  the slot requires `image`; the provider doesn't declare it",
                "provider slot `main`:\n  the slot requires `context_size_request 32768`; the \
                 provider doesn't declare a `context_size` that large",
            ]
        );

        let runtime = assemble(
            &config,
            &runner(r#""image" context_size=65536"#),
            &services,
            &Registry::builtin(),
        )
        .unwrap();
        assert!(runtime.exports.capabilities()["a"].contains(&Capability::Image));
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
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert_eq!(runtime.image, build(&config).unwrap().hash());
        for patch in runtime.exports.profiles().values() {
            assert_eq!(patch.image(), Some(runtime.image));
        }
    }

    // MARK: Build validation

    #[test]
    fn test_build_rejects_an_unknown_slot() {
        let config = Config::parse(
            "patch a {\n    hook start {\n        out \"a\"\n    }\n    agent a {\n        provider \"main\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `a/a` uses unknown provider slot `main`"
        );
    }

    #[test]
    fn test_profile_interface_defaults_to_its_name() {
        let config = Config::parse(
            "world a {\n    profile time\n    profile nope\n}\n",
            Path::new("iv.kdl"),
        );
        assert_eq!(
            config.unwrap_err().to_string(),
            "parsing `iv.kdl`: line 3: world `a` profile `nope` uses unknown interface `nope`"
        );
    }

    #[test]
    fn test_build_rejects_tools_that_collide_after_renaming() {
        let config = Config::parse(
            r#"
provider main
world x {
    profile a "time" {
        as "clock_*"
    }
    profile b "time" {
        as "clock_*"
    }
}
instance x "x"

export {
    profile x "patch:x"
}

patch x {
    hook start {
        param message "string"
        out "x"
    }
    agent x {
        provider "main"
        using "x"
        reply "reply"
    }
    terminal reply {
        param text "string"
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
world x {
    profile time "time"
}
instance x "x"

export {
    profile x "patch:x"
}

patch x {
    hook start {
        param message "string"
        out "x"
    }
    agent x {
        provider "main"
        using "x"
        exit now {
            description "Ends."
        }
        now "now"
    }
    terminal now
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `x/x`: exit `now` shadows a tool in world `x`"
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
    fn test_triggers_bind_hooks_that_take_text() {
        let config = Config::parse(
            r#"
provider local
export {
    profile ask "patch:ask"
    profile pair "patch:pair"
}

patch ask {
    hook start {
        param message "string"
        out "ask"
    }
    agent ask {
        provider "local"
        system "Be brief."
        prompt "{{message}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch pair {
    hook start {
        param a "string"
        param b "string"
        out "pair"
    }
    agent pair {
        provider "local"
        system "Be brief."
        prompt "{{a}} {{b}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runner = |triggers: &str| {
            RunnerConfig::parse(
                &format!("provider local {{\n    kind \"apple\"\n}}\n{triggers}"),
                Path::new("runner.kdl"),
            )
        };
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let link = |triggers: &str| {
            let runner = runner(triggers)?;
            let runtime = assemble(&config, &runner, &services, &Registry::builtin())?;
            runner.triggers(&runtime)
        };
        let triggers = link(
            "trigger ask {\n    call \"./ask\"\n    command \"/ask\"\n    keys \"alt-a\"\n    \
             into \"send\"\n}\n",
        )
        .unwrap();
        let [ask] = triggers.as_slice() else {
            panic!("{triggers:?}")
        };
        assert_eq!(ask.command.as_deref(), Some("ask"));
        assert_eq!(ask.delivery, ivagent::Delivery::Send);
        assert_eq!(ask.target.input("hi"), json!({"message": "hi"}));
        assert!(ask.finish.is_none());
        // `finish` is another target, through its own hook.
        let triggers =
            link("trigger a {\n    call \"./ask\"\n    keys \"alt-a\"\n    finish \"./ask\"\n}\n")
                .unwrap();
        assert!(triggers[0].finish.is_some());
        let error =
            link("trigger a {\n    call \"./ask\"\n    keys \"alt-a\"\n    finish \"./nope\"\n}\n")
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("profile `nope`, which the image doesn't export"),
            "{error}"
        );

        let error =
            link("trigger p {\n    call \"./pair\"\n    command \"pair\"\n}\n").unwrap_err();
        assert!(
            error.to_string().contains("a trigger passes text"),
            "{error}"
        );
        let error = link(
            "trigger a {\n    call \"./ask\"\n    keys \"alt-a\"\n}\n\
             trigger b {\n    call \"./ask\"\n    keys \"alt-a\"\n}\n",
        )
        .unwrap_err();
        assert!(error.to_string().contains("both bind Alt+A"), "{error}");
        assert!(runner("trigger a {\n    call \"./ask\"\n    keys \"v\"\n}\n").is_err());
        assert!(runner("trigger a {\n    call \"./ask\"\n    into \"stdout\"\n}\n").is_err());
        let error = link("trigger a {\n    call \"./ask\"\n}\n").unwrap_err();
        assert!(error.to_string().contains("nothing can fire it"), "{error}");
    }

    #[test]
    fn test_apple_provider_defaults() {
        let runner = RunnerConfig::parse(
            "provider local {\n    kind \"apple\"\n    capabilities \"tools\" \
             \"structured_output\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        let ProviderKind::Apple {
            command,
            socket,
            max_tokens,
            temperature,
        } = &runner.providers["local"].kind
        else {
            panic!("{:?}", runner.providers["local"].kind);
        };
        assert_eq!(command, "fm");
        assert_eq!(*socket, None);
        assert_eq!((*max_tokens, *temperature), (None, None));
        assert!(
            RunnerConfig::parse(
                "provider local {\n    kind \"apple\"\n    model \"system\"\n}\n",
                Path::new("runner.kdl"),
            )
            .is_err()
        );
    }

    #[test]
    fn test_mistral_provider_defaults() {
        let runner = RunnerConfig::parse(
            "provider main {\n    kind \"mistral\"\n    model \"mistral-medium-latest\"\n    \
             reasoning_effort \"high\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        let ProviderKind::Mistral {
            base_url,
            model,
            api_key_env,
            max_tokens,
            temperature,
            reasoning_effort,
        } = &runner.providers["main"].kind
        else {
            panic!("{:?}", runner.providers["main"].kind);
        };
        assert_eq!(base_url, "https://api.mistral.ai/v1");
        assert_eq!(model, "mistral-medium-latest");
        assert_eq!(api_key_env, "MISTRAL_API_KEY");
        assert_eq!(*max_tokens, None);
        assert_eq!(*temperature, None);
        assert_eq!(reasoning_effort.as_deref(), Some("high"));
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

    #[test]
    fn test_runner_worlds_name_their_factories() {
        let runner = RunnerConfig::parse(
            "world box {\n    factory \"local\" {\n        seed \"seed\"\n    }\n    max 2\n}\n\
             world vm {\n    factory {\n        command \"make-vm\" \"--fast\"\n    }\n}\n",
            Path::new("deploy/runner.kdl"),
        )
        .unwrap();
        assert!(matches!(
            &runner.worlds["box"],
            crate::parse::RunnerWorld {
                factory: crate::parse::FactorySpec::Local { seed: Some(seed) },
                max: Some(2),
            } if seed == Path::new("seed")
        ));
        assert!(matches!(
            &runner.worlds["vm"].factory,
            crate::parse::FactorySpec::Remote(Transport::Stdio { command, .. }) if command == "make-vm"
        ));
        let factories = runner.factories();
        assert_eq!(
            factories["box"].factory.describe(),
            "local copies of deploy/seed"
        );
        let error = |text: &str| {
            RunnerConfig::parse(text, Path::new("runner.kdl"))
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            error("world box {\n    max 2\n}\n"),
            "parsing `runner.kdl`: line 1: world `box` needs a `factory` to make its instances"
        );
        assert_eq!(
            error("world box {\n    factory \"local\"\n    max 0\n}\n"),
            "parsing `runner.kdl`: line 3: world `box`: `max` is a positive integer"
        );
    }

    #[test]
    fn test_patches_own_their_instances() {
        let source = |user: &str| {
            format!(
                "world w {{\n}}\npatch a {{\n    instance own \"w\"\n    hook start {{\n        \
                 out \"run\"\n    }}\n    script run {{\n        using \"own\"\n        source \
                 \"export default () => 1;\"\n        success \"done\"\n        error \"done\"\n    \
                 }}\n    terminal done\n}}\npatch b {{\n    hook start {{\n        out \"run\"\n    \
                 }}\n    script run {{\n        using \"{user}\"\n        source \"export default () \
                 => 1;\"\n        success \"done\"\n        error \"done\"\n    }}\n    terminal \
                 done\n}}\n"
            )
        };
        let config = Config::parse(&source("none"), Path::new("iv.kdl"));
        assert!(config.is_err());
        let config = Config::parse(&source("own"), Path::new("iv.kdl")).unwrap();
        assert_eq!(
            config.instances["own"].owner,
            ivagent::InstanceOwner::Patch {
                patch: "a".to_owned()
            }
        );
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "patch `b` uses instance `own`, which belongs to patch `a`; a patch's instances are \
             its own"
        );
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
    fn test_runner_authorizes_mcp_servers_with_oauth() {
        let runner = RunnerConfig::parse(
            r#"
implement issues {
    mcp "https://mcp.example.com"
    auth "oauth"
}
implement wiki {
    mcp "https://wiki.example.com/mcp"
    auth "oauth" client_id="iv-wiki" client_secret_env="WIKI_SECRET" scope="read" redirect_port=8976
}
"#,
            Path::new("runner.kdl"),
        )
        .unwrap();
        let auth = |name: &str| match &runner.implementations[name] {
            Transport::Http { auth, .. } => auth.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(auth("issues"), Auth::OAuth(OAuth::default()));
        assert_eq!(
            auth("wiki"),
            Auth::OAuth(OAuth {
                client_id: Some("iv-wiki".to_owned()),
                client_secret_env: Some("WIKI_SECRET".to_owned()),
                scope: Some("read".to_owned()),
                redirect_port: Some(8976),
                store: None,
            })
        );
    }

    #[test]
    fn test_oauth_rejects_bearer_properties() {
        let error = RunnerConfig::parse(
            "implement issues {\n    mcp \"https://mcp.example.com\"\n    auth \"oauth\" env=\"X\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 3: implementation of `issues`: `auth \"oauth\"` doesn't \
             take `env=`"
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
provider main
world a {
    profile tracker "issues"
}
instance a "a"

export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert!(runtime.exports.profiles().contains_key("a"));
    }

    // MARK: Binding and configuration

    fn services() -> Services {
        Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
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
world w {
    profile net "hosts" {
        binding {
            label "net"
        }
    }
    profile cargo "command" {
        binding {
            allow "cargo check"
        }
    }
}
instance w "w"
export {
    profile a "patch:a"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "w"
        reply "reply"
    }
    terminal reply {
        param text "string"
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
            parse_error("world w {\nprofile cargo \"command\" {\n    config {\n    }\n}\n}\n"),
            "parsing `iv.kdl`: line 3: world `w` profile `cargo`: config is the runner's: give \
             it in runner.kdl as `instance \"<name>\" { profile \"cargo\" { … } }`, and bind `allow`, \
             `timeout_secs` here in `binding { }`"
        );
        assert_eq!(
            parse_error(
                "world w {\nprofile cargo \"command\" {\n    binding {\n        \
                 root \".\"\n    }\n}\n}\n"
            ),
            "parsing `iv.kdl`: line 4: world `w` profile `cargo`: `root` is config, which the \
             runner supplies: give it in runner.kdl as `instance \"<name>\" { profile \"cargo\" { root … \
             } }`"
        );
    }

    #[test]
    fn test_bare_profile_keys_say_where_they_belong() {
        assert_eq!(
            parse_error("world w {\nprofile cargo \"command\" {\n    allow \"ls\"\n}\n}\n"),
            "parsing `iv.kdl`: line 3: world `w` profile `cargo`: move `allow` into the \
             profile's `binding { }` block"
        );
        assert_eq!(
            parse_error("world w {\nprofile files \"fs\" {\n    root \".\"\n}\n}\n"),
            "parsing `iv.kdl`: line 3: world `w` profile `files`: `root` is config, which the \
             runner supplies: give it in runner.kdl as `instance \"<name>\" { profile \"files\" { root \
             … } }`"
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
        let config =
            runner("instance w {\n    profile net {\n        hosts \"example.com\"\n    }\n}\n")
                .instance_config(&image)
                .unwrap();
        assert_eq!(
            config["w"].profiles["net"],
            json!({"hosts": ["example.com"]})
        );
        assert_eq!(image.worlds["w"]["net"].binding, json!({"label": "net"}));
    }

    #[test]
    fn test_runner_cannot_configure_a_binding() {
        let image = build(&Config::parse(HARNESS, Path::new("iv.kdl")).unwrap()).unwrap();
        let error = runner("instance w {\n    profile cargo {\n        allow \"rm\"\n    }\n}\n")
            .instance_config(&image)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `runner.kdl`: line 10: instance `w` profile `cargo`: `allow` is bound by the \
             image (in iv.kdl's `binding { }`), so the runner can't configure it"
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
            &runner(
                "instance w {\n    profile cargo {\n        root 5\n    }\n    profile nope {\n        \
                 root \".\"\n    }\n}\n",
            ),
            &services(),
            &registry,
        )
        .unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(problems.len(), 3, "{problems:#?}");
        assert_eq!(
            problems[0],
            "the runner configures profile `nope` in instance `w`, whose world doesn't have it"
        );
        assert!(
            problems[1].starts_with(
                "instance `w`: profile `net` has invalid runner config for interface `hosts` at \
                 `$`: missing required property `hosts`"
            ),
            "{problems:#?}"
        );
        assert!(
            problems[2].starts_with(
                "instance `w`: profile `cargo` has invalid runner config for interface `command` \
                 at `$.root`"
            ),
            "{problems:#?}"
        );
    }

    #[test]
    fn test_implementation_receives_binding_and_config_as_one() {
        let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
        let image = build(&config).unwrap();
        let worlds =
            runner("instance w {\n    profile cargo {\n        root \"/work\"\n    }\n}\n")
                .instance_config(&image)
                .unwrap();
        let mut spec = config.worlds["w"]["cargo"].clone();
        spec.config = worlds["w"].profiles["cargo"].clone();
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
world shared {
    profile files "fs" {
        except "write_file" "edit_file" "delete_file"
    }
}
instance shared "shared"
world z {
    profile files "fs" {
        except "write_file" "edit_file" "delete_file"
    }
    profile z "patch:z"
}
instance z "z"

export {
    profile x "patch:x"
    profile y "patch:y"
    profile z "patch:z"
}

patch x {
    hook start {
        param message "string"
        out "x"
    }
    agent x {
        provider "main"
        using "shared"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch y {
    hook start {
        param message "string"
        out "y"
    }
    agent y {
        provider "main"
        using "shared"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch z {
    hook start {
        param message "string"
        out "z"
    }
    agent z {
        provider "main"
        using "z"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#;

    #[test]
    fn test_agents_name_a_world_or_hold_their_own() {
        let config = Config::parse(WORLDS, Path::new("iv.kdl")).unwrap();
        assert_eq!(config.worlds.keys().collect::<Vec<_>>(), ["shared", "z"]);
        let image = build(&config).unwrap();
        assert_eq!(agent_instance(&image, "x").as_deref(), Some("shared"));
        assert_eq!(agent_instance(&image, "y").as_deref(), Some("shared"));
        assert_eq!(agent_instance(&image, "z").as_deref(), Some("z"));
    }

    #[test]
    fn test_agents_cannot_hold_a_world() {
        let error = Config::parse(
            "provider main\npatch a {\n    hook start {\n        out \"a\"\n    }\n    agent a {\n        provider \"main\"\n        world tools \
             {\n        }\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 8: patch `a` agent `a`: an agent can't hold a world; define it \
             at the top level and name an instance of it, e.g. `world \"tools\" { … }`, `instance \
             \"tools\" \"tools\"`, and `using \"tools\"`"
        );
    }

    #[test]
    fn test_instances_of_one_world_are_named_apart() {
        let config = Config::parse(
            r#"
provider main
world tools {
}
instance a "tools"
input b "tools"
export {
    profile a "patch:a"
    profile b "patch:b"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    hook start {
        param message "string"
        out "b"
    }
    agent b {
        provider "main"
        using "b"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(agent(&config, "b").instance.as_deref(), Some("b"));
        let image = build(&config).unwrap();
        assert_eq!(image.instances["a"].owner, ivagent::InstanceOwner::Export);
        assert_eq!(image.instances["b"].owner, ivagent::InstanceOwner::Input);
        assert_eq!(image.instances["b"].world, "tools");
    }

    #[test]
    fn test_max_turns_defaults_to_unlimited() {
        let turns = |line: &str| {
            Config::parse(
                &format!(
                    "provider main\npatch a {{\n    hook start {{\n        out \"a\"\n    }}\n    agent a {{\n        provider \"main\"\n        \
                     {line}\n    }}\n}}\n"
                ),
                Path::new("iv.kdl"),
            )
            .map(|config| agent(&config, "a").max_turns)
        };
        assert_eq!(turns("").unwrap(), None);
        assert_eq!(turns("max_turns unlimited").unwrap(), None);
        assert_eq!(turns("max_turns 8").unwrap(), Some(8));
        assert_eq!(
            turns("max_turns 0").unwrap_err().to_string(),
            "parsing `iv.kdl`: line 8: patch `a` agent `a`: `max_turns` is a positive integer, or \
             `unlimited`"
        );
    }

    #[test]
    fn test_instances_name_known_worlds_and_scopes() {
        let error = Config::parse(
            "world w {\n}\ninstance i \"w\" scope=\"forever\"\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: instance `i`: `scope=` is gone; where an instance is \
             declared says when it's minted: in a patch, one per entry into it; at the top level, \
             one per instance of the image; as an `input`, whatever its instantiator passes"
        );
        let config = Config::parse(
            "provider main\ninstance i \"nope\"\npatch a {\n    hook start {\n        out \"a\"\n    }\n    agent a {\n        provider \
             \"main\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "instance `i` instantiates unknown world `nope`"
        );
        let config = Config::parse(
            "provider main\nworld w {\n}\npatch a {\n    hook start {\n        out \"a\"\n    }\n    agent a {\n        provider \"main\"\n    \
             }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "world `w` has no instance; name one with `instance \"<name>\" \"w\"`"
        );
    }

    #[test]
    fn test_worlds_must_be_named_once() {
        let error = Config::parse("world a {\n}\nworld a {\n}\n", Path::new("iv.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: world `a` is defined twice"
        );
        let error = Config::parse(
            "world a {\n}\ninstance a \"a\"\ninstance a \"a\"\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 4: instance `a` is defined twice"
        );
    }

    #[test]
    fn test_build_rejects_an_unknown_world() {
        let config = Config::parse(
            "provider main\npatch a {\n    hook start {\n        out \"a\"\n    }\n    agent a {\n        provider \"main\"\n        using \
             \"nope\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        assert_eq!(
            build(&config).unwrap_err().to_string(),
            "agent `a/a` uses unknown instance `nope`"
        );
    }

    #[test]
    fn test_patches_may_call_each_other_in_cycles() {
        let config = Config::parse(
            r#"
provider main
world a {
    profile b "patch:b" { as "b" }
}
world b {
    profile a "patch:a" { as "a" }
    profile b "patch:b" { as "b" }
}
instance a "a"
instance b "b"
export {
    profile a "patch:a"
    profile b "patch:b"
}

patch a {
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "a"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    hook start {
        param message "string"
        out "b"
    }
    agent b {
        provider "main"
        using "b"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap();
        let runtime = assemble(&config, &runner(""), &services(), &Registry::builtin()).unwrap();
        assert_eq!(
            runtime.exports.profiles().keys().collect::<Vec<_>>(),
            ["a", "b"]
        );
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
    fn test_worlds_configure_their_profiles_apart() {
        let runner = runner(
            "instance shared {\n    profile files {\n        root \"/shared\"\n    }\n}\ninstance z {\n    \
             profile files {\n        root \"/z\"\n    }\n}\n",
        );
        // `shared` links `files` once, for both of its agents.
        assert_eq!(roots(&runner).unwrap(), [json!("/shared"), json!("/z")]);
    }

    #[test]
    fn test_link_checks_world_config() {
        let error = roots(&runner(
            "instance nope {\n}\ninstance z {\n    profile other {\n    }\n}\n",
        ))
        .unwrap_err();
        let ConfigError::Link(failure) = error else {
            panic!("{error:?}");
        };
        let problems: Vec<String> = failure.problems.iter().map(ToString::to_string).collect();
        assert_eq!(
            problems,
            [
                "the runner configures instance `nope`, which the image doesn't have",
                "the runner configures profile `other` in instance `z`, whose world doesn't have it",
            ]
        );
    }

    // MARK: Middleware

    const INTERCEPTED: &str = r#"
provider local
world code {
    profile time
}
instance code "code"
export {
    profile assistant "patch:assistant"
    profile pass "patch:pass"
    profile narrow "patch:narrow"
}

patch assistant {
    hook start {
        param message "string"
        out "assistant"
    }
    agent assistant {
        provider "local"
        using "code"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch pass {
    hook start {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        out "next"
    }
    next next {
        success "success"
        error "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
patch narrow {
    hook start {
        param path "string"
        out "success"
    }
    terminal success {
        param path "string"
    }
}
"#;

    fn intercepted_runner(middleware: &str) -> RunnerConfig {
        RunnerConfig::parse(
            &format!(
                r#"
provider local {{
    kind "openai"
    capabilities "tools" "structured_output"
    base_url "http://localhost:1234/v1"
    model "m"
}}
{middleware}
"#
            ),
            Path::new("runner.kdl"),
        )
        .unwrap()
    }

    fn link_problems(iv: &str, runner: &RunnerConfig) -> Vec<String> {
        let config = Config::parse(iv, Path::new("iv.kdl")).unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: runner.middleware.clone().into(),
        };
        match assemble(&config, runner, &services, &Registry::builtin()) {
            Ok(_) => Vec::new(),
            Err(ConfigError::Link(failure)) => {
                failure.problems.iter().map(ToString::to_string).collect()
            }
            Err(error) => panic!("{error:?}"),
        }
    }

    // MARK: Exports

    /// Exports patch `outer` as profile `front`; `outer` reaches `inner`
    /// only through world `w`.
    const MODULE: &str = r#"
world w {
    profile inner "patch:inner"
}
instance w "w"
export {
    profile front "patch:outer"
}

patch outer {
    hook start {
        param text "string"
        out "inner"
    }
    call inner "w/inner/start" {
        success "done"
    }
    terminal done {
        returns "any"
    }
}
patch inner {
    hook start {
        param text "string"
        out "done"
    }
    terminal done {
        param text "string"
    }
}
"#;

    #[test]
    fn test_consumers_reach_only_exports() {
        let runner = intercepted_runner(
            "trigger t {\n    call \"./inner\"\n    command \"t\"\n}\n\
             middleware {\n    intercept invoke=\"./inner\"\n}\n",
        );
        assert_eq!(
            link_problems(MODULE, &runner),
            ["intercept `inner`: the image doesn't export it"]
        );
        let runner =
            intercepted_runner("trigger t {\n    call \"./inner\"\n    command \"t\"\n}\n");
        let config = Config::parse(MODULE, Path::new("iv.kdl")).unwrap();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin()).unwrap();
        assert_eq!(
            runtime.exports.profiles().keys().collect::<Vec<_>>(),
            ["front"]
        );
        assert_eq!(
            runner.triggers(&runtime).unwrap_err().to_string(),
            "trigger `t` calls profile `inner`, which the image doesn't export"
        );
    }

    #[test]
    fn test_exports_are_a_world_of_patches() {
        let module = |exports: &str| {
            MODULE.replace("export {\n    profile front \"patch:outer\"\n}\n", exports)
        };
        let build_error = |exports: &str| {
            build(&Config::parse(&module(exports), Path::new("iv.kdl")).unwrap())
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            build_error(""),
            "the image exports nothing; export a patch as a profile, \
             `export { profile <name> \"patch:<patch>\" }`"
        );
        let error = |exports: &str| parse_error(&module(exports));
        let cases = [
            (
                "export {\n    profile a \"patch:nope\"\n}\n",
                "unknown interface `patch:nope`",
            ),
            (
                "export {\n    profile a \"patch:outer\"\n    profile a \"patch:inner\"\n}\n",
                "line 8: world `export` profile `a` is defined twice",
            ),
            (
                "export {\n    profile a \"patch:outer\"\n}\nexport {\n    profile b \"patch:inner\"\n}\n",
                "line 9: list every export in one `export`",
            ),
            (
                "export {\n    patch \"outer\"\n}\n",
                "`export` is a world: export a patch as a profile, `profile outer \"patch:outer\"`",
            ),
            (
                "export {\n    profile t \"time\"\n}\n",
                "line 7: `export`: profile `t` is `time`, but only patches are exported for now",
            ),
            (
                "export {\n    profile a \"patch:outer\" {\n        as \"b\"\n    }\n}\n",
                "a profile takes only its name and interface",
            ),
            ("export \"outer\"\n", "`export` takes only children"),
        ];
        for (exports, expected) in cases {
            let e = error(exports);
            assert!(e.contains(expected), "{e}");
        }
        let runner = RunnerConfig::parse("export {\n}\n", Path::new("runner.kdl"))
            .unwrap_err()
            .to_string();
        assert!(runner.contains("`export` describes the harness: it belongs in iv.kdl"));
        let runner =
            RunnerConfig::parse("trigger t {\n    patch \"a\"\n}\n", Path::new("runner.kdl"))
                .unwrap_err()
                .to_string();
        assert!(runner.contains("line 2: trigger `t`"), "{runner}");
        assert!(
            runner.contains("`call \"./<profile>[/<tool>]\"`, in place of `patch`"),
            "{runner}"
        );
        let call = |address: &str| {
            RunnerConfig::parse(
                &format!("trigger t {{\n    call \"{address}\"\n    command \"t\"\n}}\n"),
                Path::new("runner.kdl"),
            )
            .map(|runner| runner.triggers["t"].call.clone())
            .map_err(|error| error.to_string())
        };
        assert_eq!(
            call("./voice/start").unwrap(),
            ExportAddress {
                profile: "voice".into(),
                tool: Some("start".into())
            }
        );
        assert_eq!(call("./voice").unwrap().tool, None);
        assert_eq!(call("./voice/start").unwrap().to_string(), "./voice/start");
        for bad in ["voice", "./a/b/c", "code/voice/start"] {
            let e = call(bad).unwrap_err();
            assert!(
                e.contains("isn't an address in the incoming world, `./<profile>[/<tool>]`"),
                "{e}"
            );
        }
        assert!(call("./a/").unwrap_err().contains("empty segment"));
    }

    #[test]
    fn test_runner_parses_intercepts_in_order() {
        let runner = intercepted_runner(
            r#"
middleware {
    intercept "code/*/read_file" world="code" interface="fs" invoke="./approve"
    intercept caller="agent" invoke="./truncate"
    intercept invoke="./pass"
    intercept "*/factory/request" caller="factory" invoke="./approve"
}
"#,
        );
        let patches: Vec<_> = runner
            .middleware
            .iter()
            .map(|layer| match &layer.kind {
                LayerKind::Patch { profile, .. } => profile.as_str(),
                LayerKind::Custom(_) => "custom",
                LayerKind::Background { .. } => "background",
            })
            .collect();
        assert_eq!(patches, ["approve", "truncate", "pass", "approve"]);
        assert_eq!(
            runner.middleware[0].only,
            Selector {
                tools: Pattern {
                    instance: Some("code".into()),
                    profile: None,
                    tool: Some("read_file".into()),
                },
                world: Some("code".into()),
                interface: Some("fs".into()),
                ..Selector::default()
            }
        );
        assert_eq!(runner.middleware[1].only.caller, Some(Caller::Agent));
        assert_eq!(runner.middleware[2].only, Selector::default());
        assert_eq!(runner.middleware[3].only.caller, Some(Caller::Factory));
    }

    #[test]
    fn test_runner_parses_background() {
        let runner = intercepted_runner(
            r#"
middleware {
    background interface="command" yield_secs=10
    background "*/*/search" yield_secs=0.5
}
"#,
        );
        let yields: Vec<_> = runner
            .middleware
            .iter()
            .map(|layer| match layer.kind {
                LayerKind::Background { yield_after } => yield_after,
                _ => panic!("expected background layers"),
            })
            .collect();
        assert_eq!(
            yields,
            [
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(500)
            ]
        );
        assert_eq!(
            runner.middleware[0].only.interface.as_deref(),
            Some("command")
        );
        let error = RunnerConfig::parse(
            "middleware {\n    background caller=\"agent\" yield_secs=1\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("caller"), "{error}");
    }

    #[test]
    fn test_runner_rejects_bad_intercepts() {
        let error = |middleware: &str| {
            RunnerConfig::parse(middleware, Path::new("runner.kdl"))
                .unwrap_err()
                .to_string()
        };
        assert!(
            error("middleware {\n    trace\n}\n").contains("unknown child `trace`"),
            "bad child"
        );
        assert!(
            error("middleware {\n    intercept world=\"w\"\n}\n")
                .contains("needs `invoke=\"./<profile>[/<hook>]\"`"),
            "no invoke"
        );
        let e = error("middleware {\n    intercept invoke=\"approve\"\n}\n");
        assert!(e.contains("isn't an address in the incoming world"), "{e}");
        let runner = RunnerConfig::parse(
            "middleware {\n    intercept invoke=\"./approve/check\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        assert!(matches!(
            &runner.middleware[0].kind,
            LayerKind::Patch { profile, hook: Some(hook) } if profile == "approve" && hook == "check"
        ));
        assert!(
            error("middleware {\n    intercept caller=\"robot\" invoke=\"./p\"\n}\n")
                .contains("not `robot`"),
            "bad caller"
        );
    }

    #[test]
    fn test_intercept_links_with_a_patch() {
        let runner = intercepted_runner("middleware {\n    intercept invoke=\"./pass\"\n}\n");
        assert_eq!(link_problems(INTERCEPTED, &runner), Vec::<String>::new());
    }

    #[test]
    fn test_intercept_requires_its_patch_shape() {
        let runner = intercepted_runner(
            "middleware {\n    intercept invoke=\"./narrow\"\n    intercept invoke=\"./nobody\"\n}\n",
        );
        assert_eq!(
            link_problems(INTERCEPTED, &runner),
            [
                "intercept `narrow`: hook `start` can't take an intercepted call `{tool, \
                 world, instance, instance_id, profile, interface, arguments}` (at `$`: missing required property `path`)",
                "intercept `narrow`: its terminals must be `success` and `error`; it has `success`",
                "intercept `nobody`: the image doesn't export it",
            ]
        );
    }
}
