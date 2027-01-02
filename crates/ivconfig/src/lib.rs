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
//!
//! `runner.kdl` may declare patches too, for its own triggers and middleware
//! to call, with the worlds and instances those use. They build into an image
//! of their own ([`RunnerConfig::image`]), linked beside the harness's.

use std::collections::HashSet;
use std::ops::Index;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivagent::interface::ProfileError;
use ivagent::mcp::oauth::Browser;
use ivagent::mcp::{McpServer, Transport};
use ivagent::server::Hosted;
use ivagent::{
    Address, AddressError, AgentSpec, CALL, CallArgs, Capability, Deployment, Depth,
    FactoryBinding, Image, ImageAttachment, ImageInput, ImageInstance, ImageProfile, ImageWorld,
    Implementer, InstanceConfig, InstanceOwner, Interface, LEND, LendArgs, LinkFailure, NEXT,
    NextArgs, OBJECT, ObjectArgs, PATCH_INTERFACE, PatchBinding, ProfileSpec, ProviderBinding,
    ProviderPath, Registry, RemoteFactory, Rename, RunnerImage, Runtime, SCRIPT, START, ScriptArgs,
    Services, Slot, Text, Trigger, TriggerError, TriggerSpec,
};
use ivcore::{Edge, IntrinsicRef, NodeSpec, PatchSpec, Schema};
use ivllm::{
    Anthropic, AnthropicConfig, Apple, AppleConfig, Bedrock, BedrockConfig, Mistral, MistralConfig,
    OpenAiCompatible, OpenAiConfig, Provider, SendReasoning,
};
use url::Url;

mod bind;
mod import;
mod parse;

use bind::Names;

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
    /// The instances it's passed, by slot.
    pub inputs: IndexMap<String, ImageInput>,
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
    Next(NextArgs),
    /// Calls a tool of an instance for whoever it's lent to. Only a runner's
    /// `lend` makes one.
    Lend(LendArgs),
    Wait,
    Select,
}

impl PatchConfig {
    fn agents(&self) -> impl Iterator<Item = &AgentSpec> {
        self.nodes.values().filter_map(|node| match node {
            PatchNode::Agent(agent) => Some(agent.as_ref()),
            _ => None,
        })
    }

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
                    PatchNode::Next(args) => intrinsic(
                        NEXT,
                        serde_json::to_value(args).expect("next's arguments serialize"),
                    ),
                    PatchNode::Lend(args) => intrinsic(
                        LEND,
                        serde_json::to_value(args).expect("lend's arguments serialize"),
                    ),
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

/// A world: its profiles, and what it attaches and is attached to.
#[derive(Clone, Debug, Default)]
pub struct World {
    /// What it takes, if it's only attached: the world whose instances fit
    /// each input.
    pub inputs: IndexMap<String, String>,
    /// Its profiles by name, those of the worlds it attaches included.
    pub profiles: IndexMap<String, ProfileSpec>,
    /// What each profile passes its patch: an instance, by slot.
    pub bindings: IndexMap<String, IndexMap<String, String>>,
    /// The profiles that come from what it attaches: which of its
    /// `attachments`, and the profile's name there.
    pub attached: IndexMap<String, (usize, String)>,
    pub attachments: Vec<Attachment>,
}

/// A world attached to another, `instance { with <world> <input> }`.
#[derive(Clone, Debug)]
pub struct Attachment {
    pub image: ImageAttachment,
    /// Renames the profiles it adds.
    pub rename: Option<Rename>,
}

impl Attachment {
    /// Returns the world, or the profile of it, that's attached.
    fn address(&self) -> String {
        match &self.image.role {
            Some(role) => format!("{}/{role}", self.image.world),
            None => self.image.world.clone(),
        }
    }
}

impl World {
    /// Returns the names of the image's instances that `profile` passes its
    /// patch.
    fn passes(&self, profile: &str) -> impl Iterator<Item = &String> {
        self.bindings
            .get(profile)
            .into_iter()
            .flat_map(IndexMap::values)
            .filter(|passed| !self.inputs.contains_key(*passed))
    }
}

impl Index<&str> for World {
    type Output = ProfileSpec;

    fn index(&self, profile: &str) -> &ProfileSpec {
        &self.profiles[profile]
    }
}

/// Where the harness runs: `runner.kdl`, parsed.
#[derive(Clone, Debug)]
pub struct RunnerConfig {
    pub database_url: Option<String>,
    /// Where the harness is hosted, if its users log in.
    pub hosted: Option<Hosted>,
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
    /// What's lent to the harnesses a frontend connects to, in the order
    /// listed.
    pub lends: Vec<Lend>,
    /// Layers between the image's declared tools and their implementations,
    /// in the order listed.
    pub middleware: Vec<ivagent::Layer>,
    /// Configuration by instance and profile; see
    /// [`RunnerConfig::instance_config`].
    pub(crate) instances: parse::RunnerInstances,
    /// What makes its instances, by name; see [`RunnerConfig::factories`].
    pub(crate) factories: IndexMap<String, parse::RunnerFactory>,
    /// The patches it declares, and what they use; see
    /// [`RunnerConfig::image`].
    pub(crate) own: Option<Config>,
    pub(crate) own_instances: parse::RunnerInstances,
    /// The interfaces the frontend defines.
    pub(crate) frontend: IndexMap<String, Arc<Interface>>,
}

/// A runner's `lend` node: one of its own instances, for the input of that name
/// of a harness's image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lend {
    pub instance: String,
    /// The address of the harness, or else the one that runs in the same
    /// process.
    pub to: Option<Url>,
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
    #[error("instance `{instance}` instantiates unknown world `{world}`")]
    UnknownWorld { instance: String, world: String },
    #[error("module `{world}`: {source}")]
    Module {
        world: String,
        source: Box<ConfigError>,
    },
    #[error("{owner}: {message}")]
    Input { owner: String, message: String },
    #[error(
        "world `{world}` has no instance, and nothing takes one; name one with `instance \
         \"<name>\" \"{world}\"`"
    )]
    UninstantiatedWorld { world: String },
    #[error(
        "nothing attaches world `{world}`; do with `world <name> {{ instance {{ with {world} <input> }} }}`"
    )]
    UnattachedWorld { world: String },
    #[error(
        "world `{world}`: `with {with}` is passed instance `{instance}`, which would be made \
         with one too, passed it in turn"
    )]
    CircularAttachment {
        world: String,
        with: String,
        instance: String,
    },
    #[error("world `{world}` has two tools named `{tool}`")]
    DuplicateTool { world: String, tool: String },
    #[error("agent `{agent}`: exit `{exit}` shadows a tool in world `{world}`")]
    ShadowedExit {
        agent: String,
        world: String,
        exit: String,
    },
    #[error(
        "agent `{agent}`: its `{text}` names `{tool}`, which it may not have, as `{optional}` is \
         optional; say how to use it in the interface's instructions, which come and go with it"
    )]
    OptionalTool {
        agent: String,
        /// Which of its texts.
        text: &'static str,
        tool: String,
        /// The input, or the profile of it.
        optional: String,
    },
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error("provider `{provider}` reads its API key from `{var}`, which is not set")]
    MissingKey { provider: String, var: String },
    #[error(transparent)]
    Link(#[from] LinkFailure),
    #[error(transparent)]
    Trigger(#[from] TriggerError),
    #[error(
        "trigger `{trigger}`: its patch stands in for `{interface}`, which returns {wants}, but \
         its `{terminal}` carries {returns}"
    )]
    Unfit {
        trigger: String,
        interface: String,
        wants: String,
        terminal: String,
        returns: String,
    },
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::load_for(path, "")
    }

    /// Loads a harness that may use the interfaces `frontend` defines, in
    /// KDL, as `ivtui::INTERFACES` does. Its image holds those it uses, and
    /// links only where something implements them.
    pub fn load_for(path: &Path, frontend: &str) -> Result<Self, ConfigError> {
        Self::parse_for(&read(path)?, path, frontend)
    }

    /// Parses `text` as if read from `path`.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        Self::parse_for(text, path, "")
    }

    /// Parses `text` as [`Config::parse`] does, for a `frontend`, as
    /// [`Config::load_for`] does.
    pub fn parse_for(text: &str, path: &Path, frontend: &str) -> Result<Self, ConfigError> {
        parse::config(text, path, frontend)
    }

    /// Returns each patch's agents, named `<patch>/<node>`.
    pub fn agents(&self) -> impl Iterator<Item = &AgentSpec> {
        self.patches.values().flat_map(PatchConfig::agents)
    }
}

impl RunnerConfig {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        Self::load_for(path, "")
    }

    /// Loads a runner whose patches may use the interfaces `frontend`
    /// defines, in KDL, as `ivtui::INTERFACES` does.
    pub fn load_for(path: &Path, frontend: &str) -> Result<Self, ConfigError> {
        Self::parse_for(&read(path)?, path, frontend)
    }

    /// Parses `text` as if read from `path`. The `root` resolves against
    /// the file's directory, and is that directory when unset.
    pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
        Self::parse_for(text, path, "")
    }

    /// Parses `text` as [`RunnerConfig::parse`] does, for a `frontend`, as
    /// [`RunnerConfig::load_for`] does.
    pub fn parse_for(text: &str, path: &Path, frontend: &str) -> Result<Self, ConfigError> {
        let mut runner = parse::runner(text, path, frontend)?;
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

    /// Returns how the runner configures the instances it declares, whose
    /// [`RunnerConfig::image`] is `image`.
    pub fn own_instance_config(
        &self,
        image: &Image,
    ) -> Result<IndexMap<String, InstanceConfig>, ConfigError> {
        self.own_instances.config(image, &self.root, &self.browser)
    }

    /// Builds the patches the runner declares, if any: an image exporting
    /// each by its name.
    pub fn image(&self) -> Result<Option<Image>, ConfigError> {
        self.own.as_ref().map(build).transpose()
    }

    /// Links `image`, and the runner's own patches, against the runner, with
    /// `factories`, its [`RunnerConfig::factories`].
    pub fn link(
        &self,
        image: &Image,
        services: &Services,
        registry: &Registry,
        factories: &IndexMap<String, FactoryBinding>,
    ) -> Result<Runtime, ConfigError> {
        let own = match self.image()? {
            Some(image) => {
                let instances = self.own_instance_config(&image)?;
                Some((image, instances))
            }
            None => None,
        };
        Ok(image.link(Deployment {
            registry: &self.registry(registry),
            services,
            providers: &self.providers()?,
            instances: &self.instance_config(image)?,
            factories,
            runner: own
                .as_ref()
                .map(|(image, instances)| RunnerImage { image, instances }),
            root: &self.root,
        })?)
    }

    /// Returns the runner's factories, by name, each an MCP server.
    pub fn factories(&self) -> IndexMap<String, FactoryBinding> {
        self.factories
            .iter()
            .map(|(name, spec)| {
                let mut transport = spec.server.clone();
                if let Transport::Stdio { dir, .. } = &mut transport {
                    self.root.clone_into(dir);
                }
                let server = McpServer::new(transport).with_browser(self.browser.clone());
                let factory = Arc::new(RemoteFactory::new(Arc::new(server)));
                let binding = FactoryBinding::new(factory, spec.max, spec.makes.clone());
                (name.clone(), binding)
            })
            .collect()
    }

    /// Binds the runner's triggers to the patches `runtime` linked, checking
    /// each hook takes text.
    pub fn triggers(&self, runtime: &Runtime) -> Result<Vec<Trigger>, ConfigError> {
        let triggers = runtime.triggers(&self.triggers)?;
        for trigger in &triggers {
            let Some(interface) = trigger
                .delivery
                .interface()
                .and_then(|name| self.frontend.get(name))
            else {
                continue;
            };
            let target = &trigger.target;
            let result = runtime
                .world(target.side)
                .and_then(|world| world.profiles().get(&target.profile)?.terminals().next());
            let wants = &interface.tools[0].returns;
            if let Some((terminal, schema)) = result
                && !wants.accepts(schema)
            {
                return Err(ConfigError::Unfit {
                    trigger: trigger.name.clone(),
                    interface: interface.name.clone(),
                    wants: wants.brief().to_string(),
                    terminal: terminal.to_string(),
                    returns: schema.brief().to_string(),
                });
            }
        }
        Ok(triggers)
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

/// Checks what `owner`, which `patch` declares, if one does, passes as the
/// inputs of `world`: for each but the one it `fills` itself, an instance that
/// fits it.
fn check_inputs(
    names: &Names<'_>,
    owner: &str,
    patch: Option<&str>,
    world: &str,
    fills: Option<&str>,
    inputs: &IndexMap<String, String>,
) -> Result<(), ConfigError> {
    let error = |message: String| ConfigError::Input {
        owner: owner.to_owned(),
        message,
    };
    let kind = match names.modules.contains_key(world) {
        true => "module",
        false => "world",
    };
    let expected = names.inputs(world);
    for (input, takes) in &expected {
        let expects = takes.world;
        if fills == Some(*input) {
            if inputs.contains_key(*input) {
                return Err(error(format!(
                    "`{input}` is what {kind} `{world}` is attached to, so it's passed already"
                )));
            }
            continue;
        }
        if takes.optional && !inputs.contains_key(*input) {
            continue;
        }
        let passed = inputs.get(*input).ok_or_else(|| {
            error(format!(
                "{kind} `{world}` takes input `{input}`, an instance of its world `{expects}`; \
                 pass one with `passing {input} \"<instance>\"`"
            ))
        })?;
        let slot = patch.and_then(|patch| names.slots.get(patch)?.get(passed));
        let source = match (slot, names.instances.get(passed)) {
            (Some(input), _) => &input.world,
            (None, Some(source)) => {
                if let InstanceOwner::Patch { patch: owner } = &source.owner
                    && patch != Some(owner)
                {
                    return Err(error(format!(
                        "input `{input}`: instance `{passed}` belongs to patch `{owner}`, so only \
                         an instance declared in `{owner}` may pass it"
                    )));
                }
                &source.world
            }
            (None, None) => {
                return Err(error(format!(
                    "input `{input}`: there's no instance `{passed}`"
                )));
            }
        };
        names
            .always(patch, passed, *takes)
            .map_err(|problem| error(format!("input `{input}`: {problem}")))?;
        let Some(wants) = names.types(world).get(expects) else {
            continue;
        };
        let fit = match (slot, names.worlds.get(source)) {
            // What a patch is passed has only what its type promises.
            (Some(_), Some(world)) => bind::fits(world, wants),
            _ => names.instance_fits(source, wants),
        };
        fit.map_err(|problem| {
            error(format!(
                "input `{input}`: `{passed}`, a `{source}`, doesn't fit {kind} `{world}`'s \
                 `{expects}`: {problem}"
            ))
        })?;
    }
    if let Some(input) = inputs
        .keys()
        .find(|input| !expected.contains_key(input.as_str()))
    {
        return Err(error(format!("{kind} `{world}` takes no input `{input}`")));
    }
    Ok(())
}

/// Checks that no instance passes itself as an input, through others.
fn check_input_cycles(instances: &IndexMap<String, ImageInstance>) -> Result<(), ConfigError> {
    for name in instances.keys() {
        let mut seen = HashSet::new();
        let mut next: Vec<&String> = instances[name].inputs.values().collect();
        while let Some(passed) = next.pop() {
            if passed == name {
                return Err(ConfigError::Input {
                    owner: format!("instance `{name}`"),
                    message: "it's passed to itself, through its inputs".to_owned(),
                });
            }
            if seen.insert(passed) {
                next.extend(instances.get(passed).iter().flat_map(|i| i.inputs.values()));
            }
        }
    }
    Ok(())
}

/// Checks that nothing attached to a world is passed an instance that would
/// be made with it in turn: one of the same world, or one whose profiles or
/// attachments are passed such an instance. A lifecycle would wait for
/// itself, and a module would keep the instance it's attached to alive.
fn check_attachments(names: &Names<'_>) -> Result<(), ConfigError> {
    for (name, world) in names.worlds {
        for attachment in &world.attachments {
            let ImageAttachment {
                world: attached,
                role,
                inputs,
                ..
            } = &attachment.image;
            if role.is_none() && !names.modules.contains_key(attached) {
                continue;
            }
            let bound = role
                .iter()
                .flat_map(|role| names.worlds[attached].passes(role));
            for instance in inputs.values().chain(bound) {
                let mut seen = HashSet::new();
                let mut next = vec![instance];
                while let Some(passed) = next.pop() {
                    let Some(ImageInstance { world, inputs, .. }) = names.instances.get(passed)
                    else {
                        continue;
                    };
                    if world == name {
                        return Err(ConfigError::CircularAttachment {
                            world: name.clone(),
                            with: attachment.address(),
                            instance: instance.clone(),
                        });
                    }
                    if !seen.insert(world) {
                        continue;
                    }
                    next.extend(inputs.values());
                    let mut worlds = vec![world];
                    while let Some(world) = worlds.pop().and_then(|w| names.worlds.get(w)) {
                        next.extend(world.bindings.keys().flat_map(|name| world.passes(name)));
                        for attachment in &world.attachments {
                            next.extend(attachment.image.inputs.values());
                            worlds.push(&attachment.image.world);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Returns a world as data, `names` telling which profiles its patches
/// leave open.
fn image_world(names: &Names<'_>, world: &World) -> ImageWorld {
    ImageWorld {
        inputs: world.inputs.clone(),
        profiles: world
            .profiles
            .iter()
            .map(|(name, spec)| {
                let by = match world.attached.get(name) {
                    Some((index, profile)) => Implementer::Attached {
                        index: *index,
                        profile: profile.clone(),
                    },
                    None => patch_binding(names, world, name)
                        .map_or(Implementer::Runner, Implementer::Patch),
                };
                (name.clone(), ImageProfile::new(spec, by))
            })
            .collect(),
        attachments: world
            .attachments
            .iter()
            .map(|attachment| attachment.image.clone())
            .collect(),
    }
}

/// Returns the patch that implements `profile` of `world`, and what it's
/// passed, if one of this image does.
fn patch_binding(names: &Names<'_>, world: &World, profile: &str) -> Option<PatchBinding> {
    let interface = &world.profiles[profile].interface.name;
    Some(PatchBinding {
        patch: interface.strip_prefix(PATCH_INTERFACE)?.to_owned(),
        inputs: world.bindings.get(profile).cloned().unwrap_or_default(),
        open: names
            .open(world, profile)
            .into_iter()
            .map(str::to_owned)
            .collect(),
    })
}

/// Returns the interfaces every harness has (`std.kdl`), by name.
pub fn prelude() -> Result<IndexMap<String, Arc<Interface>>, ConfigError> {
    parse::prelude()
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
    let slots_by_patch: IndexMap<String, IndexMap<String, ImageInput>> = config
        .patches
        .iter()
        .map(|(name, patch)| (name.clone(), patch.inputs.clone()))
        .collect();
    let names = Names {
        worlds: &config.worlds,
        modules: &config.modules,
        instances: &config.instances,
        slots: &slots_by_patch,
    };
    for (name, instance) in &config.instances {
        let patch = match &instance.owner {
            InstanceOwner::Patch { patch } => Some(patch.as_str()),
            _ => None,
        };
        check_inputs(
            &names,
            &format!("instance `{name}`"),
            patch,
            &instance.world,
            None,
            &instance.inputs,
        )?;
    }
    for (name, world) in &config.worlds {
        for attachment in &world.attachments {
            let ImageAttachment {
                world,
                fills,
                inputs,
                ..
            } = &attachment.image;
            check_inputs(
                &names,
                &format!("world `{name}`: `with {}`", attachment.address()),
                None,
                world,
                Some(fills),
                inputs,
            )?;
        }
    }
    check_input_cycles(&config.instances)?;
    check_attachments(&names)?;
    // Models see an attached world's tools only where they're merged into
    // another's, renamed.
    let seen = config
        .worlds
        .iter()
        .filter(|(name, _)| !names.is_attached(name));
    for (name, world) in seen {
        world_tools(name, world)?;
    }
    for (name, instance) in &config.instances {
        if !config.worlds.contains_key(&instance.world) {
            return Err(ConfigError::UnknownWorld {
                instance: name.clone(),
                world: instance.world.clone(),
            });
        }
    }
    // A world nothing mints, and that types no slot, can't be used.
    if let Some(world) = config
        .worlds
        .keys()
        .find(|world| !names.is_minted(world) && !names.is_type(world))
    {
        let world = world.clone();
        return Err(match names.is_attached(&world) {
            true => ConfigError::UnattachedWorld { world },
            false => ConfigError::UninstantiatedWorld { world },
        });
    }
    let mut slots = config.slots.clone();
    let agents = config
        .patches
        .iter()
        .flat_map(|(patch, spec)| spec.agents().map(move |agent| (patch, agent)));
    for (patch, spec) in agents {
        let has_tools = match &spec.instance {
            None => false,
            Some(instance) => {
                // Parsing checked that the patch has the instance.
                let (world, optional) = match slots_by_patch[patch].get(instance) {
                    Some(input) => (input.world.as_str(), input.optional),
                    None => (config.instances[instance].world.as_str(), false),
                };
                check_named(spec, instance, optional, &config.worlds[world])?;
                let names = world_tools(world, &config.worlds[world])?;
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
    if config.exports.profiles.is_empty() {
        return Err(ConfigError::NoExports);
    }
    let used: HashSet<&str> = config
        .worlds
        .values()
        .chain([&config.exports])
        .flat_map(|world| world.profiles.values())
        .map(|profile| profile.interface.name.as_str())
        .collect();
    Ok(Image {
        exports: config
            .exports
            .profiles
            .keys()
            .map(|profile| {
                let binding = patch_binding(&names, &config.exports, profile);
                let binding = binding.expect("exports are patches' interfaces");
                (profile.clone(), binding)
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
            .map(|(name, world)| (name.clone(), image_world(&names, world)))
            .collect(),
        instances: config.instances.clone(),
        inputs: slots_by_patch
            .iter()
            .filter(|(_, slots)| !slots.is_empty())
            .map(|(patch, slots)| (patch.clone(), slots.clone()))
            .collect(),
        modules,
        patches: config
            .patches
            .iter()
            .map(|(name, patch)| (name.clone(), patch.spec(name)))
            .collect(),
    })
}

/// Returns what models call `tool` of `profile`.
fn seen_as(profile: &ProfileSpec, tool: &str) -> String {
    match &profile.rename {
        Some(rename) => rename.apply(tool),
        None => tool.to_owned(),
    }
}

/// Checks that `agent`'s own text names no tool, in backticks, of `instance`, of
/// `world`, that may not be there: one of an `optional` instance, or of an
/// optional profile.
fn check_named(
    agent: &AgentSpec,
    instance: &str,
    optional: bool,
    world: &World,
) -> Result<(), ConfigError> {
    let system = agent.system.values().cloned();
    let prompt = agent.prompt.values().map(ToString::to_string);
    let texts: Vec<(&str, String)> = system
        .map(|text| ("system", text))
        .chain(prompt.map(|text| ("prompt", text)))
        .collect();
    let missing = world
        .profiles
        .iter()
        .filter(|(_, p)| optional || p.optional);
    for (name, profile) in missing {
        for tool in profile.tools() {
            let tool = seen_as(profile, &tool.name);
            let named = format!("`{tool}`");
            if let Some((text, _)) = texts.iter().find(|(_, text)| text.contains(&named)) {
                return Err(ConfigError::OptionalTool {
                    agent: agent.name.clone(),
                    text,
                    tool,
                    optional: match optional {
                        true => instance.to_owned(),
                        false => format!("{instance}/{name}"),
                    },
                });
            }
        }
    }
    Ok(())
}

/// Returns the names of world `name`'s tools, checking that they're distinct
/// after renaming.
fn world_tools(name: &str, world: &World) -> Result<HashSet<String>, ConfigError> {
    let mut names = HashSet::new();
    for profile in world.profiles.values() {
        for tool in profile.tools() {
            let tool = seen_as(profile, &tool.name);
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
    runner.link(&build(config)?, services, registry, &runner.factories())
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
        Caller, Capability, Image, ImageError, LayerKind, LinkProblem, Makes, MemoryStore,
        PatchAddress, Pattern, ProviderPath, Registry, Runtime, SCRIPT, ScriptArgs, Selector,
        Services, Trigger, tools,
    };
    use serde_json::{Value, json};

    use ivagent::mcp::oauth::OAuth;
    use ivagent::mcp::{Auth, Transport};
    use ivcore::{PatchSpec, Schema};

    use super::{Config, ConfigError, Lend, ProviderKind, RunnerConfig, assemble, build};

    /// The repo's own harness, which uses the TUI's interfaces.
    fn repo_config() -> Config {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../iv.kdl");
        Config::load_for(&path, ivtui::INTERFACES).unwrap()
    }

    /// The repo's own runner, which does too.
    fn repo_runner() -> RunnerConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runner.kdl");
        RunnerConfig::load_for(&path, ivtui::INTERFACES).unwrap()
    }

    /// The built-ins, and what the TUI implements.
    fn repo_registry() -> Registry {
        let mut registry = Registry::builtin();
        ivtui::register(&mut registry);
        registry
    }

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
    profile a "patch:a" { passing a "a" }
}

patch a {
    input a "a"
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
    fn test_serve_says_where_the_harness_is_hosted() {
        let parse = |text: &str| RunnerConfig::parse(text, Path::new("runner.kdl"));
        assert_eq!(parse("").unwrap().hosted, None);
        let text = r#"serve "https://iv.example.com" {
            login issuer="https://login.example.com/pool"
        }"#;
        let hosted = parse(text).unwrap().hosted.unwrap();
        assert_eq!(hosted.url().as_str(), "https://iv.example.com/");
        assert_eq!(hosted.issuer(), "https://login.example.com/pool");
        for (text, reason) in [
            (r#"serve "https://iv.example.com""#, "needs a `login"),
            (
                r#"serve "https://iv.example.com" { login }"#,
                "`login` takes",
            ),
            (
                r#"serve "http://iv.example.com" { login issuer="https://a.com" }"#,
                "has to be `https`",
            ),
            (
                r#"serve "https://iv.example.com" { login issuer="https://a.com"; open }"#,
                "has no `open`",
            ),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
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
    profile a "patch:a" { passing a "a" }
}

patch a {
    input a "a"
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

    /// Reading and writing are granted apart: a profile has its whole
    /// interface.
    #[test]
    fn test_read_fs_offers_no_way_to_write() {
        let config = Config::parse(
            "world w {\n    profile reader \"ReadFs\"\n    profile writer \"WriteFs\"\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap();
        let offered = |profile: &str| {
            let linked = Registry::builtin()
                .link_profile(&config.worlds["w"][profile], Path::new("."))
                .unwrap();
            let profile = linked.instantiate(&ProviderPath::default()).unwrap();
            let instructions = profile.instructions.clone().unwrap();
            let names: Vec<String> = profile
                .tools
                .iter()
                .map(|tool| tool.definition.name.clone())
                .collect();
            (names, instructions)
        };
        let (names, instructions) = offered("reader");
        assert_eq!(names, ["list_dir", "read_file", "search"]);
        assert!(!instructions.contains("write_file"), "{instructions}");
        let (names, _) = offered("writer");
        assert_eq!(names, ["write_file", "edit_file", "delete_file"]);
    }

    #[test]
    fn test_rename_updates_tool_references_in_text() {
        let config = Config::parse(
            r#"
world w {
    profile deps "ReadFs" {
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
    fn test_tools_contribute_their_instructions() {
        let config = Config::parse(
            r#"
world w {
    profile workspace "WriteFs"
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
        assert_eq!(
            instructions,
            "`write_file` creates or overwrites a file. `edit_file` replaces exact text in a \
             file; read the file before editing it. `delete_file` removes a file."
        );
    }

    #[test]
    fn test_command_text_lists_allowed_prefixes() {
        let config = Config::parse(
            r#"
world w {
    profile cargo "Command" {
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
    profile deps "ReadFs" {
        as "*_*"
    }
}
instance a "a"

export {
    profile a "patch:a" { passing a "a" }
}

patch a {
    input a "a"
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
    profile deps "ReadFs" {
        as "deps_*"
    }
    profile b "patch:b" { as "ask" }
}
instance a "a"

export {
    profile a "patch:a" { passing a "a" }
    profile b "patch:b"
}

patch a {
    input a "a"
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
        assert_eq!(world.profiles.keys().collect::<Vec<_>>(), ["deps", "b"]);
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
            "world a {\n    profile w {\n        interface \"ReadFs\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: world `a` profile `w`: the interface is the profile's \
             argument: `profile w \"ReadFs\"`"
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
    fn test_binding_must_conform_to_interface_schema() {
        let error = Config::parse(
            r#"
world w {
    profile cargo "Command"
}
"#,
            Path::new("iv.kdl"),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 3: profile `cargo` has an invalid binding for interface \
             `Command` at `$`: missing required property `allow`"
        );
    }

    #[test]
    fn test_selecting_tools_is_retired() {
        for key in ["only", "except"] {
            let text = format!(
                "world w {{\n    profile f \"ReadFs\" {{\n        {key} \"search\"\n    }}\n}}\n"
            );
            let error = Config::parse(&text, Path::new("iv.kdl"))
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with(&format!(
                    "parsing `iv.kdl`: line 3: world `w` profile `f`: `{key}` is retired"
                )),
                "{error}"
            );
            assert!(error.contains("`WriteFs`"), "{error}");
        }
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
    profile p "patch:p" {{ passing code "code" }}
}}

patch p {{
    input code "code"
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
    profile p "patch:p" {{ passing code "code" }}
}}

patch p {{
    input code "code"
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
                r#"patch p { input code "code"; hook a; call c "code/time/later" }"#,
                "line 7: patch `p` call `c`: profile `time` has no tool `later`",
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
                r#"patch p { input code "code"; hook a; script s { using "code" } }"#,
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
        let error = Config::parse("interface ReadFs {\n}\n", Path::new("iv.kdl")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: line 1: interface `ReadFs` is already defined by the prelude \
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
             `interface \"ReadFs\"`"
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
        let config = repo_config();
        let runner = repo_runner();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &repo_registry()).unwrap();
        assert_eq!(
            runtime.exports.profiles().keys().collect::<Vec<_>>(),
            ["chat"]
        );
        runner.triggers(&runtime).unwrap();
    }

    // MARK: Patches as data

    #[test]
    fn test_assembled_patches_are_their_specs() {
        let config = repo_config();
        let runner = repo_runner();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &repo_registry()).unwrap();
        for (profile, patch) in runtime.exports.profiles() {
            let name = &build(&config).unwrap().exports[profile].patch;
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
        let image = build(&repo_config()).unwrap();
        let text = image.to_json();
        let read = Image::from_json(&text).unwrap();
        assert_eq!(read, image);
        assert_eq!(read.hash(), image.hash());
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(file["format"], 13);
        assert_eq!(file["hash"], image.hash().to_string());
    }

    #[test]
    fn test_edited_image_fails_its_hash() {
        let image = build(&repo_config()).unwrap();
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
            "the image is format 1; this runner reads format 13"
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
    profile a "patch:a" { passing a "a" }
    profile b "patch:b"
}

patch a {
    input a "a"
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
    profile a "patch:a" { passing a "a" }
    profile b "patch:b"
    profile c "patch:c"
}

patch a {
    input a "a"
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
        let config = repo_config();
        let runner = repo_runner();
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: Arc::new([]),
        };
        let runtime = assemble(&config, &runner, &services, &repo_registry()).unwrap();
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
            "parsing `iv.kdl`: line 3: world `a` profile `nope` uses unknown interface `Nope`"
        );
    }

    /// An intercept on a name that's gone would cover nothing, in silence.
    #[test]
    fn test_renamed_interfaces_are_refused() {
        for profile in [
            "profile files \"fs\"",
            "profile fs",
            "profile files \"Filesystem\"",
        ] {
            let text = format!("world a {{\n    {profile}\n}}\n");
            let error = Config::parse(&text, Path::new("iv.kdl")).unwrap_err();
            assert!(
                error
                    .to_string()
                    .ends_with("; it's `ReadFs` and `WriteFs` now"),
                "{error}"
            );
        }
        for text in [
            "middleware {\n    intercept interface=\"shell\" invoke=\"./approve\"\n}\n",
            "middleware {\n    background interface=\"shell\" yield_secs=10\n}\n",
            "implement shell {\n    command \"sh-server\"\n}\n",
        ] {
            let error = RunnerConfig::parse(text, Path::new("runner.kdl")).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("interface `shell` is `Shell` now"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_build_rejects_tools_that_collide_after_renaming() {
        let config = Config::parse(
            r#"
provider main
world x {
    profile a "Time" {
        as "clock_*"
    }
    profile b "Time" {
        as "clock_*"
    }
}
instance x "x"

export {
    profile x "patch:x" { passing x "x" }
}

patch x {
    input x "x"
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
    profile time "Time"
}
instance x "x"

export {
    profile x "patch:x" { passing x "x" }
}

patch x {
    input x "x"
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
                .contains("calls `./nope`, but the image doesn't export that profile"),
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

    /// A frontend's interfaces, one of which a trigger's patch stands in for.
    const FRONTEND: &str = r#"
interface Mic {
    tool listen {
        returns "string"
    }
}
interface Refine {
    tool refine {
        param text "string"
        returns "object" {
            param text "string"
        }
    }
}
"#;

    /// A runner's patch taking an instance of the frontend's interface, and
    /// one with an agent.
    const OWN: &str = r#"
provider small {
    kind "apple"
    capabilities "tools" "structured_output"
}
world Dictation {
    profile mic "Mic"
}
instance dictation "Dictation" {
    implement mic {
        command "listen"
    }
}
patch voice {
    input dictation "Dictation"
    hook start {
        out "empty"
    }
    render empty {
        out "listen"
    }
    call listen "dictation/mic/listen" {
        success "success"
        error "error"
    }
    terminal success {
        returns "string"
    }
    terminal error {
        param error "string"
    }
}
patch refine {
    hook start {
        param text "string"
        out "refine"
    }
    agent refine {
        provider "small"
        prompt "{{text}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#;

    /// Links the harness that exports `ask` on the runner `text`, and binds
    /// its triggers.
    fn run_own(text: &str) -> Result<(Runtime, Vec<Trigger>), ConfigError> {
        let config = Config::parse(
            "export {\n    profile ask \"patch:ask\"\n}\npatch ask {\n    hook start {\n        \
             param text \"string\"\n        out \"done\"\n    }\n    terminal done {\n        \
             param text \"string\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )?;
        let runner = RunnerConfig::parse_for(text, Path::new("runner.kdl"), FRONTEND)?;
        let services = Services {
            store: Arc::new(MemoryStore::default()),
            events: tokio::sync::broadcast::channel(1).0,
            middleware: runner.middleware.clone().into(),
        };
        let runtime = assemble(&config, &runner, &services, &Registry::builtin())?;
        let triggers = runner.triggers(&runtime)?;
        Ok((runtime, triggers))
    }

    #[test]
    fn test_triggers_call_the_runners_patches() {
        let (runtime, triggers) = run_own(&format!(
            "{OWN}trigger refine {{\n    call \"patch:refine\"\n    command \"refine\"\n    into \
             \"replace\"\n}}\ntrigger ask {{\n    call \"./ask\"\n    command \"ask\"\n}}\n"
        ))
        .unwrap();
        let sides: Vec<_> = triggers.iter().map(|t| t.target.side).collect();
        assert_eq!(sides, [ivagent::Side::Runner, ivagent::Side::Image]);
        // Apart from the image's.
        let names = |world: &ivagent::ExportWorld| world.profiles().keys().cloned().collect();
        let (image, own): (Vec<_>, Vec<_>) = (
            names(&runtime.exports),
            names(runtime.exports.runner().unwrap()),
        );
        assert_eq!(
            (image, own),
            (vec!["ask".into()], vec!["voice".into(), "refine".into()])
        );
        assert!(run_own("").unwrap().0.exports.runner().is_none());
    }

    #[test]
    fn test_a_trigger_that_replaces_stands_in_for_refine() {
        let error = run_own(&format!(
            "{OWN}trigger voice {{\n    call \"patch:voice\"\n    command \"v\"\n    into \
             \"replace\"\n}}\n"
        ));
        // It takes no text, which is said first.
        let error = error.unwrap_err().to_string();
        assert!(error.contains("a trigger passes text"), "{error}");
        let text = format!(
            "{OWN}trigger voice {{\n    call \"patch:voice\"\n    command \"v\"\n    into \
             \"replace\"\n}}\n"
        )
        .replacen(
            "hook start {",
            "hook start {\n        param text \"string\"",
            1,
        );
        let error = run_own(&text).unwrap_err().to_string();
        assert!(
            error.contains(
                "trigger `voice`: its patch stands in for `Refine`, which returns {text}, but its \
                 `success` carries string"
            ),
            "{error}"
        );
    }

    #[test]
    fn test_runner_patches_say_what_is_missing() {
        for (from, to, message) in [
            (
                "instance dictation \"Dictation\"",
                "instance other \"Dictation\"",
                "patch `voice` is passed the runner's instance `dictation`, and there's none: \
                 declare `instance dictation \"Dictation\"`",
            ),
            (
                "provider \"small\"",
                "provider \"large\"",
                "agent `refine/refine` uses unknown provider slot `large`",
            ),
            (
                "\"structured_output\"\n",
                "\"structured_output\"\n}\ninterface Mic {\n    tool x\n",
                "interface `Mic` is already defined by the frontend",
            ),
            (
                "implement mic",
                "implement nope",
                "the runner's patches: the runner configures profile `nope` in instance \
                 `dictation`",
            ),
        ] {
            assert!(OWN.contains(from), "{from}");
            let error = run_own(&OWN.replacen(from, to, 1)).unwrap_err().to_string();
            assert!(error.contains(message), "{message}: {error}");
        }
        let error = |text: &str| run_own(text).unwrap_err().to_string();
        let unused = error("world Dictation {\n    profile mic \"Mic\"\n}\n");
        assert!(
            unused.contains(
                "line 1: `world` here is for the runner's own patches, and it declares none"
            ),
            "{unused}"
        );
    }

    #[test]
    fn test_runner_is_a_reserved_name() {
        for text in [
            "world w {\n    profile time\n}\ninstance runner \"w\"\n",
            "world w {\n    profile time\n}\ninput runner \"w\"\n",
            "import runner \"./lib.kdl\"\n",
            "patch p {\n    instance runner \"w\"\n}\n",
        ] {
            let error = Config::parse(text, Path::new("iv.kdl")).unwrap_err();
            assert!(error.to_string().contains("`runner` is taken"), "{error}");
        }
    }

    #[test]
    fn test_an_image_chooses_no_factory() {
        let error = Config::parse(
            "patch p {\n    next on {\n        factory \"vms\"\n    }\n}\n",
            Path::new("iv.kdl"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("line 3: factories are the runner's, so only a patch in runner.kdl"),
            "{error}"
        );
        let error = Config::parse(&choosing_script("vms"), Path::new("iv.kdl"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("factories are the runner's, so only a patch in runner.kdl"),
            "{error}"
        );
    }

    /// A patch whose script imports `factory` from `iv:factories`.
    fn choosing_script(factory: &str) -> String {
        format!(
            "patch p {{\n    hook start {{\n        out \"run\"\n    }}\n    script run {{\n        \
             source \"import {{ {factory} }} from 'iv:factories'; export default () => 1;\"\n        \
             success \"done\"\n        error \"failed\"\n    }}\n    terminal done {{\n        \
             returns \"any\"\n    }}\n    terminal failed {{\n        param error \"string\"\n    \
             }}\n}}\n"
        )
    }

    #[test]
    fn test_a_runners_script_imports_factories_it_has() {
        let factories = "factory vms {\n    command \"x\"\n    makes \"a\"\n}\n\
                         factory here {\n    command \"y\"\n    makes \"b\"\n}\n";
        let parse = |factories: &str, name: &str| {
            let text = format!("{factories}{}", choosing_script(name));
            RunnerConfig::parse(&text, Path::new("runner.kdl"))
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        parse(factories, "vms, here as local").unwrap();
        let error = parse(factories, "vms, vmz").unwrap_err();
        assert!(
            error.contains(
                "line 14: patch `p` imports `vmz` from `iv:factories`, but the runner has `vms`, \
                 `here`"
            ),
            "{error}"
        );
        let error = parse("", "vms").unwrap_err();
        assert!(error.contains("the runner has no factories"), "{error}");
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
    fn test_runner_factories_say_what_they_make() {
        let runner = RunnerConfig::parse(
            r#"
factory here {
    command "ivsrv" "tools"
    max 2
    makes "own"
    makes world="box"
    makes "*"
}
factory vms {
    command "make-vm" "--fast"
    env KEY="value"
}
middleware {
    intercept "*/factory/request" caller="factory" invoke="./place"
}
"#,
            Path::new("deploy/runner.kdl"),
        )
        .unwrap();
        let here = &runner.factories["here"];
        assert_eq!(here.max, Some(2));
        assert_eq!(
            here.makes,
            [
                Makes::Instance("own".into()),
                Makes::World("box".into()),
                Makes::Everything
            ]
        );
        assert!(matches!(
            &runner.factories["vms"].server,
            Transport::Stdio { command, args, env, .. }
                if command == "make-vm" && args == &["--fast"] && env["KEY"] == "value"
        ));
        let factories = runner.factories();
        let describe = |name: &str| factories[name].factory.describe();
        assert_eq!(describe("here"), "mcp `ivsrv`");
    }

    #[test]
    fn test_runner_lends_its_own_instances() {
        let desk = "world Desk { profile files \"ReadFs\" }\ninstance desk \"Desk\"\n";
        let parse = |lends: &str| RunnerConfig::parse(&(desk.to_owned() + lends), Path::new("t"));
        let runner = parse("lend desk\nlend desk to=\"https://iv.example.com\"").unwrap();
        let lent = |to: Option<&str>| Lend {
            instance: "desk".to_owned(),
            to: to.map(|to| to.parse().unwrap()),
        };
        assert_eq!(
            runner.lends,
            [lent(None), lent(Some("https://iv.example.com/"))]
        );
        let image = runner.image().unwrap().unwrap();
        // One patch makes the calls, wherever they're from.
        assert!(image.patches.contains_key("lend:desk"));
        assert_eq!(image.patches.len(), 1);

        for (lends, message) in [
            (
                "lend couch",
                "`lend couch` lends one of this file's own instances, and there's no `instance \
                 couch \"<World>\"`",
            ),
            ("lend desk\nlend desk", "`desk` is already lent there"),
            (
                "lend desk to=\"laptop\"",
                "`lend to=` is a harness's address",
            ),
            ("lend", "write `lend <instance> to=\"<url>\"`"),
            (
                "patch p {\n hook start { out a }\n \"iv:lend\" a { success b }\n terminal b\n}",
                "lend an instance with `lend <instance>`",
            ),
        ] {
            let error = parse(lends).unwrap_err().to_string();
            assert!(error.contains(message), "{lends}: {error}");
        }
    }

    #[test]
    fn test_runner_refuses_factories_that_say_too_little_or_much() {
        for (text, message) in [
            (
                "world box {\n    factory \"local\"\n}\n",
                "line 1: a factory has a name now, and says what it makes: in place of `world \
                 \"box\"`, write `factory <name> { command …; makes world=\"box\" }`",
            ),
            (
                "factory here {\n    makes \"a\"\n    max 0\n}\n",
                "line 3: factory `here`: `max` is a positive integer",
            ),
            (
                "factory here {\n    command \"x\"\n}\n",
                "factory `here` makes nothing: give it a `makes \"<instance>\"`, `makes \
                 world=\"<World>\"` or `makes \"*\"`, or choose it with an `intercept caller=\"factory\"`",
            ),
            (
                "factory here \"local\" {\n    seed \"x\"\n    makes \"a\"\n}\n",
                "line 1: factory `here`: \"local\" is a command now: `command \"ivsrv\" \
                 \"tools\" \"--copy\" \"<seed>\"`",
            ),
            (
                "factory vms {\n    makes \"a\"\n}\n",
                "line 1: factory `vms` needs exactly one of `command` or `mcp`",
            ),
            (
                "factory vms {\n    seed \"x\"\n    makes \"a\"\n}\n",
                "line 2: factory `vms` doesn't take `seed`",
            ),
            (
                "factory vms {\n    command \"x\"\n    makes \"a\" world=\"b\"\n}\n",
                "line 3: factory `vms`: `makes` takes an instance's name, `world=`, or `\"*\"`",
            ),
            (
                "factory a { command \"c\"; makes \"x\"; }\nfactory a { command \"c\"; makes \"y\"; }\n",
                "line 2: factory `a` is defined twice",
            ),
        ] {
            let error = RunnerConfig::parse(text, Path::new("runner.kdl")).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("parsing `runner.kdl`: {message}"),
                "{text}"
            );
        }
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
        assert_eq!(
            parse_error(&source("own")),
            "parsing `iv.kdl`: line 21: patch `b` script `run` uses instance `own`, which belongs \
             to patch `a`; a patch's instances are its own"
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
    profile a "patch:a" { passing a "a" }
}

patch a {
    input a "a"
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
    profile cargo "Command" {
        binding {
            allow "cargo check"
        }
    }
}
instance w "w"
export {
    profile a "patch:a" { passing w "w" }
}

patch a {
    input w "w"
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
            parse_error("world w {\nprofile cargo \"Command\" {\n    config {\n    }\n}\n}\n"),
            "parsing `iv.kdl`: line 3: world `w` profile `cargo`: config is the runner's: give \
             it in runner.kdl as `instance \"<name>\" { profile \"cargo\" { … } }`, and bind `allow`, \
             `timeout_secs` here in `binding { }`"
        );
        assert_eq!(
            parse_error(
                "world w {\nprofile cargo \"Command\" {\n    binding {\n        \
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
            parse_error("world w {\nprofile cargo \"Command\" {\n    allow \"ls\"\n}\n}\n"),
            "parsing `iv.kdl`: line 3: world `w` profile `cargo`: move `allow` into the \
             profile's `binding { }` block"
        );
        assert_eq!(
            parse_error("world w {\nprofile files \"ReadFs\" {\n    root \".\"\n}\n}\n"),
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
        assert_eq!(
            image.worlds["w"].profiles["net"].binding,
            json!({"label": "net"})
        );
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
                "instance `w`: profile `cargo` has invalid runner config for interface `Command` \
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
            "Command",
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
    profile files "ReadFs"
}
instance shared "shared"
world z {
    profile files "ReadFs"
    profile z "patch:z" { passing z "z" }
}
instance z "z"

export {
    profile x "patch:x" { passing shared "shared" }
    profile y "patch:y" { passing shared "shared" }
    profile z "patch:z" { passing z "z" }
}

patch x {
    input shared "shared"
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
    input shared "shared"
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
    input z "z"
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
    profile a "patch:a" { passing tools "a" }
    profile b "patch:b" { passing tools "b" }
}

patch a {
    input tools "tools"
    hook start {
        param message "string"
        out "a"
    }
    agent a {
        provider "main"
        using "tools"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch b {
    input tools "tools"
    hook start {
        param message "string"
        out "b"
    }
    agent b {
        provider "main"
        using "tools"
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
        assert_eq!(agent(&config, "b").instance.as_deref(), Some("tools"));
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
            "world `w` has no instance, and nothing takes one; name one with `instance \
             \"<name>\" \"w\"`"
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
    fn test_agents_use_known_instances() {
        assert_eq!(
            parse_error(
                "provider main\npatch a {\n    hook start {\n        out \"a\"\n    }\n    agent a \
                 {\n        provider \"main\"\n        using \"nope\"\n    }\n}\n"
            ),
            "parsing `iv.kdl`: line 8: patch `a` agent `a` names unknown instance `nope`"
        );
    }

    #[test]
    fn test_patches_may_call_each_other_in_cycles() {
        let config = Config::parse(
            r#"
provider main
world a {
    profile b "patch:b" { passing b "b"; as "b" }
}
world b {
    profile a "patch:a" { passing a "a"; as "a" }
    profile b "patch:b" { passing b "b"; as "b" }
}
instance a "a"
instance b "b"
export {
    profile a "patch:a" { passing a "a" }
    profile b "patch:b" { passing b "b" }
}

patch a {
    input a "a"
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
    input b "b"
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
        registry.register(
            "ReadFs",
            move |request: &ivagent::interface::Request<'_>| {
                capture.lock().unwrap().push(request.config["root"].clone());
                tools::fs::provide(request)
            },
        );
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
    profile assistant "patch:assistant" { passing code "code" }
    profile pass "patch:pass"
    profile narrow "patch:narrow"
}

patch assistant {
    input code "code"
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
    profile front "patch:outer" { passing w "w" }
}

patch outer {
    input w "w"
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
            ["intercept `./inner`: the image doesn't export it"]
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
            "trigger `t` calls `./inner`, but the image doesn't export that profile"
        );
    }

    // MARK: Passing instances

    /// Worlds and patches that pass instances every way there is.
    const PASSING: &str = r#"
world shelled {
    profile shell
}
world full {
    profile shell
    profile clock "Time"
}
world timed {
    profile clock "Time"
}
instance box "full"
instance clock "timed"
export {
    profile run "patch:run" { passing sh "box" }
}
patch run {
    input sh "shelled"
    hook start {
        param command "string"
        out "bash"
    }
    call bash "sh/shell/bash" {
        success "done"
        error "done"
    }
    terminal done
}
"#;

    /// Returns why `PASSING` with each `(old, new)` replaced doesn't build.
    fn passing_error(replacements: &[(&str, &str)]) -> String {
        let source = replacements
            .iter()
            .fold(PASSING.to_owned(), |source, (old, new)| {
                assert!(source.contains(old), "{old}");
                source.replace(old, new)
            });
        match Config::parse(&source, Path::new("iv.kdl")).and_then(|config| build(&config)) {
            Ok(_) => panic!("it builds: {source}"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn test_a_type_needs_no_instance() {
        let config = Config::parse(PASSING, Path::new("iv.kdl")).unwrap();
        let image = build(&config).unwrap();
        assert_eq!(image.inputs["run"]["sh"].world, "shelled");
        assert_eq!(image.exports["run"].inputs["sh"], "box");
    }

    #[test]
    fn test_patches_see_only_what_theyre_passed() {
        let ambient = "line 23: patch `run` call `bash` uses instance `box`, which patch `run` \
                       isn't passed; take it with `input box \"full\"` in the patch, and pass \
                       it where the patch is a profile, `\"patch:run\" { passing box \"box\" }`";
        let input = "    input sh \"shelled\"\n";
        let call = ("\"sh/shell/bash\"", "\"box/shell/bash\"");
        let cases = [
            (vec![call], ambient),
            (
                vec![(input, ""), (" { passing sh \"box\" }", "")],
                "line 22: patch `run` call `bash` names unknown instance `sh`",
            ),
            // What's passed has a clock, but `shelled` doesn't promise one.
            (
                vec![("\"sh/shell/bash\"", "\"sh/clock/now\"")],
                "line 23: patch `run` call `bash`: ",
            ),
            (
                vec![(
                    "    call bash \"sh/shell/bash\" {\n",
                    "    script bash {\n        using \"sh\"\n        source #\"\"\"\n            \
                     import { bash } from \"iv:box/shell\";\n            export default () => \
                     bash({ command: \"\" });\n            \"\"\"#\n",
                )],
                "line 25: patch `run` script `bash` uses instance `box`",
            ),
        ];
        for (replacements, expected) in cases {
            let error = passing_error(&replacements);
            assert!(
                error.contains(expected),
                "{replacements:?}\n{error}\n{expected}"
            );
        }
    }

    #[test]
    fn test_what_a_profile_passes_must_fit() {
        let binding = "{ passing sh \"box\" }";
        let cases = [
            (
                (binding, "{ passing sh \"clock\" }"),
                "line 15: `export` profile `run`: `passing sh \"clock\"`: `clock`, a `timed`, doesn't fit \
                 patch `run`'s `shelled`: it has no profile `shell` (`Shell`)",
            ),
            (
                (binding, "{ passing sh \"nope\" }"),
                "line 15: `export` profile `run`: `passing sh \"nope\"`: there's no instance `nope`",
            ),
            (
                (binding, "{ passing x \"box\" }"),
                "line 15: `export` profile `run`: `passing x \"box\"`: patch `run` takes `sh`",
            ),
            (
                (binding, "{ passing sh }"),
                "line 15: world `export` profile `run`: write `passing sh \"<instance>\"`",
            ),
            (
                (binding, ""),
                "line 15: `export` profile `run`: patch `run` takes an instance of `shelled` as \
                 `sh`, but nothing passes one; pass one with `{ passing sh \"<instance>\" }`",
            ),
            (
                (
                    "    input sh \"shelled\"\n",
                    "    input sh \"shelled\"\n    input ws \"shelled\"\n",
                ),
                "line 15: `export` profile `run`: patch `run` takes an instance of `shelled` as \
                 `ws`, but nothing passes one",
            ),
            (
                (
                    "world full {\n    profile shell\n",
                    "world full {\n    profile shell \"Time\" { as \"other_*\" }\n",
                ),
                "it's profile",
            ),
            (
                ("input sh \"shelled\"", "input sh \"nope\""),
                "patch `run`: `sh` is an instance of `nope`, which isn't a world",
            ),
        ];
        for (replacement, expected) in cases {
            let error = passing_error(&[replacement]);
            let expected = expected.replace("it's profile", "its profile `shell` is `Time`");
            assert!(
                error.contains(&expected),
                "{replacement:?}\n{error}\n{expected}"
            );
        }
    }

    #[test]
    fn test_a_type_holds_whats_passed_to_its_tools_and_binding() {
        let world =
            |profile: &str| format!("world full {{\n    {profile}\n    profile clock \"Time\"\n");
        let full = "world full {\n    profile shell\n    profile clock \"Time\"\n";
        let shelled = "world shelled {\n    profile shell\n}\n";
        let shell = "\"sh/shell/bash\"";
        let label = "world shelled {\n    profile shell \"Command\" {\n        binding { allow \"cat\" }\n    }\n}\n";
        let cases = [
            // A renamed tool fits: a patch names tools as the type does.
            (
                world("profile shell { as \"sh_*\" }"),
                shelled.to_owned(),
                None,
            ),
            (
                world("profile shell \"Command\" { binding { allow \"ls\" }; as \"sh_*\" }"),
                label.to_owned(),
                Some("its profile `shell` is bound to "),
            ),
        ];
        for (passed, declared, expected) in cases {
            let source = PASSING.replace(full, &passed).replace(shelled, &declared);
            let source = match expected {
                Some(_) => source.replace(shell, "\"sh/shell/run\""),
                None => source,
            };
            let built =
                Config::parse(&source, Path::new("iv.kdl")).and_then(|config| build(&config));
            match (built, expected) {
                (Ok(_), None) => {}
                (Err(error), Some(expected)) if error.to_string().contains(expected) => {}
                (built, expected) => {
                    panic!(
                        "{expected:?} {:?}\n{source}",
                        built.map(|image| image.hash())
                    )
                }
            }
        }
    }

    // MARK: Optional inputs

    const LENT: &str = r#"
provider main
world desk {
    profile files "ReadFs"
    profile shell optional=#true
}
input desk "desk" optional=#true
export {
    profile chat "patch:chat" { passing desk "desk" }
}
patch chat {
    input desk "desk" optional=#true
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        system "Help."
        using "desk"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#;

    #[test]
    fn test_optional_inputs_and_profiles_are_in_the_image() {
        let image = build(&Config::parse(LENT, Path::new("iv.kdl")).unwrap()).unwrap();
        assert!(image.instances["desk"].optional);
        assert!(image.inputs["chat"]["desk"].optional);
        assert!(image.worlds["desk"].profiles["shell"].optional);
        assert!(!image.worlds["desk"].profiles["files"].optional);
        assert_eq!(Image::from_json(&image.to_json()).unwrap(), image);
    }

    #[test]
    fn test_what_needs_an_optional_instance_is_refused() {
        let strict = "world strict {\n    profile files \"ReadFs\"\n    profile shell\n}\nexport {";
        let cases = [
            // The input, to a patch that needs one.
            (
                vec![(
                    "    input desk \"desk\" optional=#true\n",
                    "    input desk \"desk\"\n",
                )],
                "`passing desk \"desk\"`: `desk` is optional, so it may not be there; take it with \
                 `input … \"desk\" optional=#true`",
            ),
            // The profile, to a patch that needs it.
            (
                vec![
                    ("export {", strict),
                    (
                        "    input desk \"desk\" opt",
                        "    input desk \"strict\" opt",
                    ),
                ],
                "its profile `shell` is optional, so it may not be there",
            ),
            // Its tools, in an agent's own text.
            (
                vec![("\"Help.\"", "\"Use `bash`.\"")],
                "agent `chat/agent`: its `system` names `bash`, which it may not have, as `desk` is \
                 optional",
            ),
            (
                vec![
                    ("\"Help.\"", "\"Use `bash`.\""),
                    (
                        "input desk \"desk\" optional=#true\nexport",
                        "input desk \"desk\"\nexport",
                    ),
                    (
                        "    input desk \"desk\" optional=#true\n",
                        "    input desk \"desk\"\n",
                    ),
                ],
                "as `desk/shell` is optional",
            ),
            // What can't be.
            (
                vec![(
                    "input desk \"desk\" optional=#true\nexport",
                    "instance desk \"desk\" optional=#true\nexport",
                )],
                "`instance` has unknown property `optional=`",
            ),
            (
                vec![("\"patch:chat\" {", "\"patch:chat\" optional=#true {")],
                "`export`: profile `chat` is always there, so it isn't `optional`",
            ),
            (
                vec![("optional=#true\nexport", "optional=\"yes\"\nexport")],
                "`optional` is `#true` or `#false`",
            ),
        ];
        for (edits, expected) in cases {
            let source = edits.iter().fold(LENT.to_owned(), |source, (from, to)| {
                assert!(source.contains(from), "{from}");
                source.replacen(from, to, 1)
            });
            let built = Config::parse(&source, Path::new("iv.kdl")).and_then(|c| build(&c));
            let error = built.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    // MARK: Attaching worlds

    /// A world with an extension, `git`, and a lifecycle, `setup/hooks`.
    const ATTACHING: &str = r#"
world shelled {
    profile shell
}
world git {
    input sh "shelled"
    profile vcs "patch:vcs" { passing sh "sh" }
}
world setup {
    input sh "shelled"
    profile hooks "patch:prep" { passing sh "sh" }
}
world sandbox {
    profile shell
    instance {
        with git sh
        with "setup/hooks" sh
    }
}
instance box "sandbox"
export {
    profile status "patch:status" { passing box "box" }
}
patch vcs {
    input sh "shelled"
    hook status { out "status_command" }
    hook diff { out "diff_command" }
    render status_command {
        field command "git status"
        out "bash"
    }
    render diff_command {
        field command "git diff"
        out "bash"
    }
    call bash "sh/shell/bash" {
        success "done"
        error "done"
    }
    terminal done
}
patch prep {
    input sh "shelled"
    hook ready { out "ok" }
    hook dispose {
        param instance "string"
        out "ok"
    }
    terminal ok
}
patch status {
    input box "sandbox"
    hook start { out "status" }
    call status "box/vcs/status" {
        success "done"
        error "done"
    }
    terminal done
}
"#;

    #[test]
    fn test_an_extensions_profiles_are_merged() {
        let config = Config::parse(ATTACHING, Path::new("iv.kdl")).unwrap();
        let sandbox = &config.worlds["sandbox"];
        assert_eq!(
            sandbox.profiles.keys().collect::<Vec<_>>(),
            ["shell", "vcs"]
        );
        assert_eq!(sandbox["vcs"].rename, Some("vcs_*".parse().unwrap()));
        let image = build(&config).unwrap();
        assert_eq!(
            image.worlds["sandbox"].profiles["vcs"].by,
            ivagent::Implementer::Attached {
                index: 0,
                profile: "vcs".to_owned()
            }
        );
        assert_eq!(
            image.worlds["sandbox"].attachments[1].role.as_deref(),
            Some("hooks")
        );
        assert_eq!(image.worlds["sandbox"].attachments[0].fills, "sh");
        assert_eq!(image.worlds["git"].inputs["sh"], "shelled");

        let renamed = ATTACHING
            .replace("with git sh", "with git sh as=\"git_*\"")
            .replace("box/vcs/", "box/git_vcs/");
        let config = Config::parse(&renamed, Path::new("iv.kdl")).unwrap();
        build(&config).unwrap();
        assert_eq!(
            config.worlds["sandbox"]["git_vcs"].rename,
            Some("git_vcs_*".parse().unwrap())
        );
    }

    #[test]
    fn test_attachments_are_checked() {
        let with = "        with git sh\n";
        let cases = [
            (
                (with, "        with nope sh\n"),
                "line 16: world `sandbox`: `with nope`: there's no world `nope`",
            ),
            (
                (with, "        with shelled sh\n"),
                "`shelled` takes no instance to attach to; declare one in it, `input sh \
                 \"<world>\"`",
            ),
            (
                (with, "        with git sh\n        with git sh\n"),
                "it adds profile `vcs`, but `with git` adds one too; rename its \
                 profiles, e.g. `as=\"git_*\"`",
            ),
            (
                (
                    "    instance {\n",
                    "    profile vcs \"Time\"\n    instance {\n",
                ),
                "it adds profile `vcs`, but `sandbox` has its own",
            ),
            (
                (
                    "world sandbox {\n    profile shell\n",
                    "world sandbox {\n    profile shell \"Time\"\n",
                ),
                "`sandbox` doesn't fit its input `sh`, a `shelled`: its profile `shell` is `Time`, not \
                 `Shell`",
            ),
            (
                ("with \"setup/hooks\"", "with \"git/vcs\""),
                "profile `vcs` fills no role; a `Lifecycle` has hooks `ready` and `dispose`, but \
                 it has no hook `ready`",
            ),
            (
                ("with \"setup/hooks\"", "with \"setup/nope\""),
                "`setup` has no profile `nope`",
            ),
            (
                (
                    "    hook ready { out \"ok\" }",
                    "    hook ready {\n        param count \"integer\"\n        out \"ok\"\n    }",
                ),
                "its hook `ready` can't take `{instance}`",
            ),
            (
                ("    profile vcs ", "    profile shell\n    profile vcs "),
                "world `git` profile `shell`: a world with an `input` is attached to an \
                 instance it doesn't make, so its profiles are patches, not `Shell`",
            ),
            (
                (
                    "instance box \"sandbox\"",
                    "instance box \"sandbox\"\ninstance g \"git\"",
                ),
                "instance `g`: `git` has inputs, so it's minted only where it's attached: \
                 `world <name> { instance { with git <input> } }`",
            ),
            (
                (
                    "    profile vcs ",
                    "    instance { with git sh; }\n    profile vcs ",
                ),
                "a world can't attach itself: `git` attaches `git`",
            ),
            (
                (
                    "input sh \"shelled\"\n    profile vcs",
                    "input sh \"sandbox\"\n    profile vcs",
                ),
                "its input `sh` is a `sandbox`, which attaches it; name a world with only the \
                 profiles it needs",
            ),
            (
                (
                    "input sh \"shelled\"\n    profile vcs",
                    "input sh \"shelled\"\n    input ws \"shelled\"\n    profile vcs",
                ),
                "world `sandbox`: `with git`: world `git` takes input `ws`, an instance of its world \
                 `shelled`; pass one with `passing ws \"<instance>\"`",
            ),
            (
                (
                    "instance box \"sandbox\"",
                    "instance box \"sandbox\"\ninstance sh \"sandbox\"",
                ),
                "world `git`: `sh` names both an input and a top-level instance; rename one",
            ),
            (
                (with, "        with git sh { passing x \"box\"; }\n"),
                "world `git` takes no input `x`",
            ),
            (
                (with, "        with git sh { passing sh \"box\"; }\n"),
                "`sh` is what world `git` is attached to, so it's passed already",
            ),
            (
                (with, "        with git ws\n"),
                "`with git`: `git` has no input `ws`; it has `sh`",
            ),
            (
                (with, "        with git\n"),
                "`with git` names the input this world's instance fills: `with git <input>`",
            ),
            (
                (with, "        with\n"),
                "write `with <world> <input>`, or `with \"<world>/<profile>\" <input>`",
            ),
            (
                (with, "        profile git\n"),
                "`instance` has unknown child node `profile` (expected `with`)",
            ),
            (
                (
                    "    profile shell\n    instance {",
                    "    profile shell\n    instance { with git sh; }\n    instance {",
                ),
                "world `sandbox`: list every `with` in one `instance`",
            ),
            (
                ("export {\n", "export {\n    input sh \"shelled\"\n"),
                "`export`: an image takes its `input`s at the top level of the file",
            ),
            (
                (
                    "    profile hooks \"patch:prep\" { passing sh \"sh\" }\n",
                    "    profile hooks \"patch:prep\" { passing sh \"box\" }\n",
                ),
                "world `sandbox`: `with setup/hooks` is passed instance `box`, which would be made \
                 with one too, passed it in turn",
            ),
            (
                ("    instance {\n", "    instance git {\n"),
                "a world lists what's made with each of its instances in `instance { with \
                 <world> <input> }`",
            ),
        ];
        for ((old, new), expected) in cases {
            assert!(ATTACHING.contains(old), "{old}");
            let source = ATTACHING.replace(old, new);
            let error = Config::parse(&source, Path::new("iv.kdl"))
                .and_then(|config| build(&config))
                .map(|image| image.hash())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{new}\n{error}\n{expected}");
        }
        let unattached = ATTACHING
            .replace(with, "")
            .replace("box/vcs/status", "box/shell/bash");
        let error = build(&Config::parse(&unattached, Path::new("iv.kdl")).unwrap());
        assert_eq!(
            error.unwrap_err().to_string(),
            "nothing attaches world `git`; do with `world <name> { instance { with git <input> } }`"
        );
    }

    #[test]
    fn test_calls_pass_instances_only_where_left_open() {
        let source = |bound: &str, call: &str, passing: &str| {
            format!(
                r#"
world shelled {{
    profile shell
}}
world timed {{
    profile clock "Time"
}}
world tools {{
    profile vcs "patch:vcs"{bound}
}}
instance tools "tools"
instance box "shelled"
instance clock "timed"
export {{
    profile report "patch:report" {{ passing sh "box" }}
}}
patch vcs {{
    input sh "shelled"
    hook start {{ out "done" }}
    terminal done
}}
patch report {{
    input sh "shelled"
    hook start {{ out "status" }}
    {call} {{
        {passing}
        success "done"
        error "done"
    }}
    terminal done
}}
"#
            )
        };
        let result = |bound: &str, call: &str, passing: &str| {
            Config::parse(&source(bound, call, passing), Path::new("iv.kdl"))
                .and_then(|config| build(&config))
                .map_err(|error| error.to_string())
        };
        let image = result("", "call status \"tools/vcs/start\"", "passing sh \"sh\"").unwrap();
        let profiles = &image.worlds["tools"].profiles;
        assert!(
            matches!(&profiles["vcs"].by, ivagent::Implementer::Patch(binding) if binding.open == ["sh"])
        );
        let cases = [
            (
                " { passing sh \"box\" }",
                "call status \"tools/vcs/start\"",
                "passing sh \"sh\"",
                "patch `report` call `status` uses instance `tools`, which patch `report` isn't \
                 passed",
            ),
            (
                "",
                "call status \"tools/vcs/start\"",
                "passing sh \"clock\"",
                "`passing sh \"clock\"`: it doesn't fit `tools/vcs`'s `shelled`: it has no profile \
                 `shell`",
            ),
            (
                "",
                "call status \"tools/vcs/start\"",
                "passing sh \"sh\"; passing ws \"sh\"",
                "`passing ws \"sh\"`: `tools/vcs` doesn't leave a `ws` open for a call to pass",
            ),
            (
                "",
                "call status \"sh/shell/bash\"",
                "passing sh \"sh\"",
                "`sh/shell` doesn't leave a `sh` open for a call to pass",
            ),
            (
                "",
                "call status \"sh/shell/bash\"",
                "",
                "world `tools` profile `vcs`: patch `vcs` takes an instance of `shelled` as `sh`, \
                 but nothing passes one",
            ),
        ];
        for (bound, call, passing, expected) in cases {
            let error = result(bound, call, passing).unwrap_err();
            assert!(
                error.contains(expected),
                "{call} {passing}\n{error}\n{expected}"
            );
        }
    }

    #[test]
    fn test_an_extension_module_says_what_its_attached_to() {
        let module = "world shelled {\n    profile shell\n}\n\
                      export {\n    profile vcs \"patch:vcs\"\n}\n\
                      patch vcs {\n    input ws \"shelled\"\n    hook start { out \"done\" }\n    \
                      terminal done\n}\n";
        let error = Config::parse(module, Path::new("git.kdl")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("nothing passes one; pass one with `{ passing ws \"<instance>\" }`"),
            "{error}"
        );
        let module = module
            .replace("export {", "input sh \"shelled\"\nexport {")
            .replace("\"patch:vcs\"\n", "\"patch:vcs\" { passing ws \"sh\"; }\n");
        let image = build(&Config::parse(&module, Path::new("git.kdl")).unwrap()).unwrap();
        assert_eq!(image.instances["sh"].owner, ivagent::InstanceOwner::Input);
        assert_eq!(image.exports["vcs"].inputs["ws"], "sh");
    }

    #[test]
    fn test_exports_are_a_world_of_patches() {
        let module = |exports: &str| {
            MODULE.replace(
                "export {\n    profile front \"patch:outer\" { passing w \"w\" }\n}\n",
                exports,
            )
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
                "export {\n    profile t \"Time\"\n}\n",
                "line 7: `export`: profile `t` is `Time`, but only patches are exported for now",
            ),
            (
                "export {\n    profile a \"patch:outer\" {\n        as \"b\"\n    }\n}\n",
                "`export`: a profile takes only its name, its interface, and the instances its patch \
                 is passed",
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
            runner.contains("for one the image exports, in place of `patch`"),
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
            PatchAddress {
                hook: Some("start".into()),
                ..PatchAddress::export("voice")
            }
        );
        assert_eq!(call("./voice").unwrap(), PatchAddress::export("voice"));
        assert_eq!(call("patch:voice").unwrap(), PatchAddress::runner("voice"));
        assert_eq!(
            call("patch:voice/start").unwrap().to_string(),
            "patch:voice/start"
        );
        assert_eq!(call("./voice/start").unwrap().to_string(), "./voice/start");
        for bad in ["voice", "./a/b/c", "patch:a/b/c", "code/voice/start"] {
            let e = call(bad).unwrap_err();
            assert!(
                e.contains("isn't a patch's address: `patch:<name>[/<hook>]`"),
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
    intercept "code/*/read_file" world="code" interface="ReadFs" invoke="./approve"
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
                LayerKind::Patch(address) => address.name.as_str(),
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
                interface: Some("ReadFs".into()),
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
    background interface="Command" yield_secs=10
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
            Some("Command")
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
                .contains("needs `invoke=`, the patch whose hook"),
            "no invoke"
        );
        let e = error("middleware {\n    intercept invoke=\"approve\"\n}\n");
        assert!(e.contains("isn't a patch's address"), "{e}");
        let runner = RunnerConfig::parse(
            "middleware {\n    intercept invoke=\"./approve/check\"\n}\n",
            Path::new("runner.kdl"),
        )
        .unwrap();
        assert!(matches!(
            &runner.middleware[0].kind,
            LayerKind::Patch(address) if address.to_string() == "./approve/check"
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
                "intercept `./narrow`: hook `start` can't take an intercepted call `{tool, \
                 world, instance, instance_id, profile, interface, arguments}` (at `$`: missing required property `path`)",
                "intercept `./narrow`: its terminals must be `success` and `error`; it has `success`",
                "intercept `./nobody`: the image doesn't export it",
            ]
        );
    }
}
