//! Images: a harness as data, built from `iv.kdl` and linked by a runner.
//!
//! An [`Image`] holds what the harness is: interfaces, worlds of profiles,
//! and patches, whose agents are nodes. Everything external is an import it
//! names: provider slots, profile implementations by interface, and
//! intrinsics. [`Image::link`] resolves the imports against a
//! [`Deployment`], which configures each world's profiles, collecting every
//! failure.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use indexmap::IndexMap;
use ivcore::{HarnessHandle, ImageHash, InstanceId, LinkError, NodeSpec, PatchSpec, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Services;
use crate::agent::embedded;
use crate::attach::Remote;
use crate::call::{ERROR, SUCCESS};
use crate::export::{ExportInstance, ExportWorld};
use crate::interface::{Interface, Linked, ProfileError, ProfileSpec, Rename, Selection};
use crate::link::{LinkContext, LinkedWorld, ProviderBinding, Registry};
use crate::middleware::{Layer, LayerKind, Site, Stack, fit, intercept_input};
use crate::mint::{FactoryBinding, MintSpec, Minting, ModuleSpec, Resolve};
use crate::text::ProviderPath;
use crate::tools::patch::Agents;

/// The image format this build writes and reads.
pub const FORMAT: u32 = 9;

// MARK: Provider slots

/// Something a provider can do that an agent may require.
///
/// A runner declares its provider's; a slot requires some, and linking
/// checks that the slot's provider declares each. Every kind of provider can
/// send what each capability needs; whether the model behind it handles it
/// is the runner's to declare.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Accepts tool definitions and returns tool calls.
    Tools,
    /// Constrains a reply to JSON a schema accepts, as an agent's
    /// conclusion is.
    StructuredOutput,
    /// Accepts images in user messages.
    Image,
    /// A context window of this many tokens: the size a provider declares,
    /// or the least a slot requires.
    ContextSize(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityError {
    #[error(
        "unknown capability `{0}`; expected `tools`, `structured_output`, `image` or \
         `context_size <tokens>`"
    )]
    Unknown(String),
    #[error(
        "`tool_choice` is retired: exits conclude with structured output; declare `structured_output`"
    )]
    Retired,
    #[error("`{0}` takes no value")]
    Unvalued(String),
    #[error("`{0}` needs a value, e.g. `{0} 32768`")]
    Valued(String),
    #[error("`context_size` must be a positive number of tokens, not `{0}`")]
    Size(String),
}

impl Capability {
    /// Parses a capability from its name and, for one that takes it, a
    /// value: `image`, or `context_size 32768`.
    pub fn parse(name: &str, value: Option<i128>) -> Result<Self, CapabilityError> {
        let flag = |capability| match value {
            None => Ok(capability),
            Some(_) => Err(CapabilityError::Unvalued(name.to_owned())),
        };
        match name {
            "tools" => flag(Self::Tools),
            "structured_output" => flag(Self::StructuredOutput),
            "image" => flag(Self::Image),
            "context_size" => {
                let value = value.ok_or_else(|| CapabilityError::Valued(name.to_owned()))?;
                match u32::try_from(value) {
                    Ok(size) if size > 0 => Ok(Self::ContextSize(size)),
                    _ => Err(CapabilityError::Size(value.to_string())),
                }
            }
            "tool_choice" => Err(CapabilityError::Retired),
            other => Err(CapabilityError::Unknown(other.to_owned())),
        }
    }

    /// Whether a provider that declares `declared` meets this as a
    /// requirement: it declares the capability, or, for a context size, a
    /// window at least as large.
    pub fn met_by<'a>(self, declared: impl IntoIterator<Item = &'a Capability>) -> bool {
        declared.into_iter().any(|have| match (self, *have) {
            (Self::ContextSize(need), Self::ContextSize(size)) => size >= need,
            (need, have) => need == have,
        })
    }
}

impl FromStr for Capability {
    type Err = CapabilityError;

    /// Parses a capability without a value.
    fn from_str(source: &str) -> Result<Self, Self::Err> {
        Self::parse(source, None)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tools => f.write_str("tools"),
            Self::StructuredOutput => f.write_str("structured_output"),
            Self::Image => f.write_str("image"),
            Self::ContextSize(size) => write!(f, "context_size {size}"),
        }
    }
}

/// A provider requirement slot, which the runner fills with a provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub requires: Vec<Requirement>,
}

/// A capability a slot's provider must declare, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub capability: Capability,
    pub reason: Reason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// The slot declares it with `requires`.
    Declared,
    /// The agent has tools.
    Tools { agent: String },
    /// The agent has exits, which it must be made to call.
    Exits { agent: String },
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capability = self.capability;
        match &self.reason {
            Reason::Declared => match capability {
                Capability::ContextSize(size) => {
                    write!(f, "the slot requires `context_size_request {size}`")
                }
                _ => write!(f, "the slot requires `{capability}`"),
            },
            Reason::Tools { agent } => {
                write!(f, "agent `{agent}` has tools and requires `{capability}`")
            }
            Reason::Exits { agent } => {
                write!(f, "agent `{agent}` has exits and requires `{capability}`")
            }
        }
    }
}

// MARK: Images

/// A harness as data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// The image's own world, unnamed, which its consumers (the TUI,
    /// `ivcli`, the runner's triggers and middleware) instantiate: each
    /// profile's patch, by profile name. Consumers reach only these.
    pub exports: IndexMap<String, String>,
    pub slots: IndexMap<String, Slot>,
    /// The interfaces the profiles use, `patch:<name>` ones included.
    pub interfaces: IndexMap<String, Interface>,
    /// World definitions: profiles, by world and then by name. A world is
    /// a type; patches and their agents use its instances.
    pub worlds: IndexMap<String, IndexMap<String, ImageProfile>>,
    /// Instances of the worlds, by name. Agents and scripts (`using`) and
    /// calls (an address) name an instance; those naming the same one share
    /// its substrate.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub instances: IndexMap<String, ImageInstance>,
    /// Patches the harness writes, by name. Their nodes call tools of
    /// instances and run agents, whose internal patches they embed.
    pub patches: IndexMap<String, PatchSpec>,
    /// Imported modules, by the world each one's exported world is here:
    /// an instance of that world is an instance of the module.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub modules: IndexMap<String, Image>,
}

/// An instance of a world: the world it instantiates, and who owns it,
/// which says when it's minted and how long it lives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageInstance {
    pub world: String,
    #[serde(default, skip_serializing_if = "InstanceOwner::is_export")]
    pub owner: InstanceOwner,
    /// For an instance of a module's world: the instance passed as each of
    /// the module's inputs, by input.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, String>,
}

/// Who owns an instance: where it's declared.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstanceOwner {
    /// Declared at the top level: minted once per instance of the image's
    /// exported world, on first use, and disposed with it.
    #[default]
    Export,
    /// Declared in a patch: minted per entry into the patch, on first use,
    /// and disposed when the entry ends. Only the patch's own nodes use it.
    Patch { patch: String },
    /// Declared with `input`: whoever instantiates the image passes it.
    Input,
}

impl InstanceOwner {
    fn is_export(&self) -> bool {
        *self == Self::Export
    }
}

/// A profile in an image: its interface, by name, what it selects, its
/// binding, and how its world renames its tools. Its configuration is the
/// runner's, supplied at link.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageProfile {
    pub interface: String,
    #[serde(default)]
    pub selection: Selection,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub binding: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename: Option<Rename>,
}

impl From<&ProfileSpec> for ImageProfile {
    fn from(spec: &ProfileSpec) -> Self {
        Self {
            interface: spec.interface.name.clone(),
            selection: spec.selection.clone(),
            binding: spec.binding.clone(),
            rename: spec.rename.clone(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    #[error("reading the image: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the image is format {found}; this runner reads format {FORMAT}")]
    Format { found: u64 },
    #[error("the image's content hashes to {actual}, not its declared {declared}")]
    Hash {
        declared: ImageHash,
        actual: ImageHash,
    },
}

impl Image {
    /// Returns the SHA-256 of the image's content as compact JSON.
    pub fn hash(&self) -> ImageHash {
        hash(&serde_json::to_value(self).expect("images serialize to JSON"))
    }

    /// Returns the image as it's written: pretty JSON holding the format,
    /// the hash, and the content.
    pub fn to_json(&self) -> String {
        let content = serde_json::to_value(self).expect("images serialize to JSON");
        let file = json!({"format": FORMAT, "hash": hash(&content), "image": content});
        serde_json::to_string_pretty(&file).expect("JSON values serialize")
    }

    /// Reads an image written by [`Image::to_json`], checking its format
    /// before its shape and its hash against its content.
    pub fn from_json(text: &str) -> Result<Self, ImageError> {
        #[derive(Deserialize)]
        struct File {
            format: u64,
            hash: Value,
            image: Value,
        }
        let file: File = serde_json::from_str(text)?;
        if file.format != u64::from(FORMAT) {
            return Err(ImageError::Format { found: file.format });
        }
        let declared: ImageHash = serde_json::from_value(file.hash)?;
        let actual = hash(&file.image);
        if declared != actual {
            return Err(ImageError::Hash { declared, actual });
        }
        Ok(serde_json::from_value(file.image)?)
    }
}

fn hash(content: &Value) -> ImageHash {
    let bytes = serde_json::to_vec(content).expect("JSON values serialize");
    ImageHash::from_digest(Sha256::digest(&bytes).into())
}

// MARK: Linking

/// What a runner links an image against.
#[derive(Clone, Copy)]
pub struct Deployment<'a> {
    pub registry: &'a Registry,
    pub services: &'a Services,
    /// Providers by the slot each fills.
    pub providers: &'a IndexMap<String, ProviderBinding>,
    /// How the runner configures each instance's profiles, by instance.
    pub instances: &'a IndexMap<String, InstanceConfig>,
    /// How the runner makes instances of each world, by world; a world
    /// without one is minted on the host.
    pub factories: &'a IndexMap<String, FactoryBinding>,
    /// The directory relative paths in profile config resolve against.
    pub root: &'a Path,
}

/// How a runner configures one instance's profiles. A profile without
/// config is configured with an empty object.
#[derive(Clone, Default)]
pub struct InstanceConfig {
    /// Configuration by profile.
    pub profiles: IndexMap<String, Value>,
    /// Remotes implementing profiles, by profile, in place of the factory or
    /// remote for each one's interface.
    pub implementations: IndexMap<String, Arc<dyn Remote>>,
}

impl fmt::Debug for InstanceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstanceConfig")
            .field("profiles", &self.profiles)
            .field(
                "implementations",
                &self
                    .implementations
                    .iter()
                    .map(|(profile, remote)| (profile, remote.describe()))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// A linked image: its exported world, which consumers instantiate.
#[derive(Debug)]
pub struct Runtime {
    pub image: ImageHash,
    /// The image's world: each exported profile's patch. Unexported
    /// patches link too, but only patches reach them.
    pub exports: Arc<ExportWorld>,
}

impl Runtime {
    /// Mints an instance of the image's exported world, whose calls
    /// `harness` runs.
    pub fn instantiate(&self, harness: &HarnessHandle) -> Arc<ExportInstance> {
        self.exports.instantiate(harness)
    }
}

/// Why an image can't run on a runner.
#[derive(Debug)]
pub struct LinkFailure {
    pub image: ImageHash,
    pub problems: Vec<LinkProblem>,
}

impl std::error::Error for LinkFailure {}

impl fmt::Display for LinkFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.problems.len();
        let plural = if count == 1 { "" } else { "s" };
        write!(
            f,
            "image {} failed to link ({count} problem{plural})",
            self.image.abbrev()
        )?;
        for problem in &self.problems {
            write!(f, "\n  {}", problem.to_string().replace('\n', "\n  "))?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LinkProblem {
    #[error("provider slot `{slot}`: the runner doesn't fill it")]
    Unfilled { slot: String },
    #[error("provider slot `{slot}`{}:\n  {requirement}; {}", path_suffix(.path), missing(&.requirement.capability))]
    Capability {
        slot: String,
        path: ProviderPath,
        requirement: Requirement,
    },
    #[error("world `{world}`: profile `{profile}`: interface `{interface}` isn't in the image")]
    MissingInterface {
        world: String,
        profile: String,
        interface: String,
    },
    #[error("instance `{instance}` instantiates world `{world}`, which the image doesn't have")]
    MissingWorld { instance: String, world: String },
    #[error("the runner configures instance `{instance}`, which the image doesn't have")]
    UnknownInstance { instance: String },
    #[error("the runner gives world `{world}` a factory, but the image has no such world")]
    UnknownFactory { world: String },
    #[error("module `{world}`: {}", .failure.problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Module {
        world: String,
        failure: Box<LinkFailure>,
    },
    #[error(
        "the runner configures profile `{profile}` in instance `{instance}`, whose world doesn't \
         have it"
    )]
    UnknownProfile { instance: String, profile: String },
    #[error("instance `{instance}`: {source}")]
    Profile {
        instance: String,
        source: ProfileError,
    },
    #[error("patch `{patch}`: {source}")]
    Patch { patch: String, source: LinkError },
    #[error("intercept `{patch}`: {message}")]
    Middleware { patch: String, message: String },
}

fn missing(capability: &Capability) -> &'static str {
    match capability {
        Capability::ContextSize(_) => "the provider doesn't declare a `context_size` that large",
        _ => "the provider doesn't declare it",
    }
}

fn path_suffix(path: &ProviderPath) -> String {
    if path.is_empty() {
        String::new()
    } else {
        format!(" ({path})")
    }
}

impl Image {
    /// Links the image: binds each slot to the deployment's provider and
    /// checks its capabilities, configures each instance's profiles and
    /// links them to the implementation for their interface, then links each
    /// patch. Patches call each other by name, through the `patch:<name>`
    /// interfaces, so they link in any order and may call each other in
    /// cycles. Every problem is collected; a patch with an agent whose slot
    /// or instance failed is skipped.
    pub fn link(&self, deployment: Deployment<'_>) -> Result<Runtime, LinkFailure> {
        let image = self.hash();
        let mut problems = Vec::new();

        let mut failed_slots = HashSet::new();
        for (slot, spec) in &self.slots {
            let Some(binding) = deployment.providers.get(slot) else {
                problems.push(LinkProblem::Unfilled { slot: slot.clone() });
                failed_slots.insert(slot.as_str());
                continue;
            };
            for requirement in &spec.requires {
                if !requirement.capability.met_by(&binding.capabilities) {
                    problems.push(LinkProblem::Capability {
                        slot: slot.clone(),
                        path: binding.path.clone(),
                        requirement: requirement.clone(),
                    });
                    failed_slots.insert(slot.as_str());
                }
            }
        }

        problems.extend(self.unknown_config(deployment.instances));
        problems.extend(
            deployment
                .factories
                .keys()
                .filter(|world| {
                    !self.worlds.contains_key(*world) && self.module_of(world).is_none()
                })
                .map(|world| LinkProblem::UnknownFactory {
                    world: world.clone(),
                }),
        );
        let interfaces: IndexMap<&str, Arc<Interface>> = self
            .interfaces
            .iter()
            .map(|(name, interface)| (name.as_str(), Arc::new(interface.clone())))
            .collect();
        let agents = Arc::new(
            Agents::new(
                self.patches
                    .iter()
                    .map(|(name, patch)| (name.clone(), hooks(patch)))
                    .collect(),
            )
            .exporting(self.exports.clone()),
        );
        problems.extend(self.check_middleware(&deployment.services.middleware));
        // Intercepts name exported profiles; the stack calls their patches.
        let layers: Vec<Layer> = deployment
            .services
            .middleware
            .iter()
            .map(|layer| match &layer.kind {
                LayerKind::Patch { profile, hook } => Layer {
                    only: layer.only.clone(),
                    kind: LayerKind::Patch {
                        profile: self.exports.get(profile).unwrap_or(profile).clone(),
                        hook: hook.clone().or_else(|| self.only_hook(profile)),
                    },
                },
                _ => layer.clone(),
            })
            .collect();
        let stack = Stack::new(&layers, &agents);
        // Each module links once, with the runner's config for it, named
        // `<world>/…`; the importer's middleware wraps only its boundary.
        let mut modules = IndexMap::new();
        for (world, module) in &self.modules {
            let prefixed =
                |name: &String| name.strip_prefix(&format!("{world}/")).map(str::to_owned);
            let instances = deployment
                .instances
                .iter()
                .filter_map(|(name, config)| Some((prefixed(name)?, config.clone())))
                .collect();
            let factories = deployment
                .factories
                .iter()
                .filter_map(|(name, factory)| Some((prefixed(name)?, factory.clone())))
                .collect();
            let services = Services {
                middleware: Arc::new([]),
                ..deployment.services.clone()
            };
            let linked = module.link(Deployment {
                registry: deployment.registry,
                services: &services,
                providers: deployment.providers,
                instances: &instances,
                factories: &factories,
                root: deployment.root,
            });
            match linked {
                Ok(runtime) => {
                    modules.insert(world.clone(), runtime.exports);
                }
                Err(failure) => problems.push(LinkProblem::Module {
                    world: world.clone(),
                    failure: Box::new(failure),
                }),
            }
        }
        let mut instances = IndexMap::new();
        let mut mint_specs = IndexMap::new();
        let mut failed_instances = HashSet::new();
        for (instance, image_instance) in &self.instances {
            let world = &image_instance.world;
            let Some(world_profiles) = self.worlds.get(world) else {
                problems.push(LinkProblem::MissingWorld {
                    instance: instance.clone(),
                    world: world.clone(),
                });
                failed_instances.insert(instance.as_str());
                continue;
            };
            let config = deployment.instances.get(instance);
            let mut profiles = IndexMap::new();
            let mut host = IndexMap::new();
            if self.modules.contains_key(world) {
                let Some(module) = modules.get(world) else {
                    failed_instances.insert(instance.as_str());
                    continue;
                };
                for (profile, image_profile) in world_profiles {
                    let linked = match interfaces.get(image_profile.interface.as_str()) {
                        None => Err(LinkProblem::MissingInterface {
                            world: world.clone(),
                            profile: profile.clone(),
                            interface: image_profile.interface.clone(),
                        }),
                        Some(interface) => link_module_profile(
                            instance,
                            profile,
                            image_profile,
                            interface,
                            module,
                            &deployment,
                            &agents,
                        )
                        .map_err(|source| LinkProblem::Profile {
                            instance: instance.clone(),
                            source,
                        }),
                    };
                    match linked {
                        Ok(mut linked) => {
                            linked.wrap(&stack, world, instance);
                            profiles.insert(profile.clone(), linked);
                        }
                        Err(problem) => {
                            problems.push(problem);
                            failed_instances.insert(instance.as_str());
                        }
                    }
                }
                instances.insert(instance.clone(), LinkedWorld { profiles });
                mint_specs.insert(
                    instance.clone(),
                    MintSpec {
                        world: world.clone(),
                        owner: image_instance.owner.clone(),
                        factory: None,
                        profiles: LinkedWorld::default(),
                        module: Some(ModuleSpec {
                            world: module.clone(),
                            inputs: image_instance.inputs.clone(),
                        }),
                    },
                );
                continue;
            }
            for (profile, image_profile) in world_profiles {
                let linked = match interfaces.get(image_profile.interface.as_str()) {
                    None => Err(LinkProblem::MissingInterface {
                        world: world.clone(),
                        profile: profile.clone(),
                        interface: image_profile.interface.clone(),
                    }),
                    Some(interface) => link_profile(
                        profile,
                        image_profile,
                        interface,
                        config,
                        &deployment,
                        &agents,
                    )
                    .map_err(|source| LinkProblem::Profile {
                        instance: instance.clone(),
                        source,
                    }),
                };
                match linked {
                    Ok(mut linked) => {
                        host.insert(profile.clone(), linked.clone());
                        // Each tool calls the instance its caller's frame
                        // holds, inside the middleware around it.
                        linked.resolve_with(|tool, caller, implementation| {
                            Arc::new(Resolve {
                                instance: instance.clone(),
                                profile: profile.clone(),
                                tool: tool.to_owned(),
                                caller,
                                host: implementation,
                                agents: agents.clone(),
                            })
                        });
                        linked.wrap(&stack, world, instance);
                        profiles.insert(profile.clone(), linked);
                    }
                    Err(problem) => {
                        problems.push(problem);
                        failed_instances.insert(instance.as_str());
                    }
                }
            }
            instances.insert(instance.clone(), LinkedWorld { profiles });
            mint_specs.insert(
                instance.clone(),
                MintSpec {
                    world: world.clone(),
                    owner: image_instance.owner.clone(),
                    factory: deployment.factories.get(world).cloned(),
                    profiles: LinkedWorld { profiles: host },
                    module: None,
                },
            );
        }

        let ctx = LinkContext {
            services: deployment.services,
            providers: deployment.providers,
            instances: &instances,
            agents: &agents,
            image: Some(image),
        };
        let mut patches = IndexMap::with_capacity(self.patches.len());
        for (name, spec) in &self.patches {
            let failed = embedded(spec).iter().any(|agent| {
                failed_slots.contains(agent.slot.as_str())
                    || agent
                        .instance
                        .as_deref()
                        .is_some_and(|instance| failed_instances.contains(instance))
            });
            if failed {
                continue;
            }
            match deployment.registry.link_patch(spec, &ctx) {
                Ok(patch) => {
                    patches.insert(name.clone(), patch);
                }
                Err(source) => problems.push(LinkProblem::Patch {
                    patch: name.clone(),
                    source,
                }),
            }
        }
        if !problems.is_empty() {
            return Err(LinkFailure { image, problems });
        }
        agents.fill(patches.clone());
        agents.fill_instances(instances.clone());
        agents.fill_minting(Arc::new(Minting {
            instances: mint_specs,
            registry: deployment.registry.clone(),
            services: deployment.services.clone(),
            root: deployment.root.to_owned(),
            agents: Arc::downgrade(&agents),
            layers: layers.clone(),
        }));
        let capabilities = self
            .exports
            .iter()
            .map(|(profile, patch)| (profile, &self.patches[patch]))
            .map(|(name, spec)| {
                let mut slots = embedded(spec).into_iter().map(|agent| {
                    deployment.providers[agent.slot.as_str()]
                        .capabilities
                        .clone()
                });
                let first = slots.next().unwrap_or_default();
                let common = slots.fold(first, |common, declared| {
                    common.intersection(&declared).cloned().collect()
                });
                (name.clone(), common)
            })
            .collect();
        let patches = self
            .exports
            .iter()
            .map(|(profile, patch)| (profile.clone(), patches[patch].clone()))
            .collect();
        Ok(Runtime {
            image,
            exports: Arc::new(ExportWorld::new(patches, capabilities, agents)),
        })
    }

    /// Returns a problem for each intercept naming a profile the image
    /// doesn't export,
    /// whose `start` hook can't take an intercepted call, or that doesn't
    /// have exactly the terminals `success` and `error`.
    fn check_middleware(&self, layers: &[Layer]) -> Vec<LinkProblem> {
        let mut problems = Vec::new();
        for layer in layers {
            let LayerKind::Patch {
                profile: name,
                hook,
            } = &layer.kind
            else {
                continue;
            };
            let mut problem = |message: String| {
                problems.push(LinkProblem::Middleware {
                    patch: name.clone(),
                    message,
                });
            };
            let Some(patch) = self.exported(name) else {
                problem("the image doesn't export it".to_owned());
                continue;
            };
            let sample = Site {
                world: String::new(),
                instance: String::new(),
                profile: String::new(),
                interface: String::new(),
                tool: String::new(),
                minted: None,
            };
            let hook = match (hook, self.only_hook(name)) {
                (Some(hook), _) => hook.clone(),
                (None, Some(hook)) => hook,
                (None, None) => {
                    problem(
                        "its patch has several hooks: name the one that takes the call, \
                         `./<profile>/<hook>`"
                            .to_owned(),
                    );
                    continue;
                }
            };
            match patch.nodes.get(hook.as_str()) {
                Some(NodeSpec::Hook { schema }) => {
                    let input = intercept_input(&sample, Some(InstanceId::generate()), json!({}));
                    if let Err(error) = schema.validate(&fit(schema, input)) {
                        problem(format!(
                            "hook `{hook}` can't take an intercepted call `{{tool, world, \
                             instance, instance_id, profile, interface, arguments}}` ({error})"
                        ));
                    }
                }
                _ => problem(format!("it has no hook `{hook}`")),
            }
            let terminals: Vec<&str> = patch
                .nodes
                .iter()
                .filter(|(_, node)| matches!(node, NodeSpec::Terminal { .. }))
                .map(|(id, _)| id.as_str())
                .collect();
            if terminals.len() != 2 || ![SUCCESS, ERROR].iter().all(|t| terminals.contains(t)) {
                problem(format!(
                    "its terminals must be `{SUCCESS}` and `{ERROR}`; it has {}",
                    terminals
                        .iter()
                        .map(|t| format!("`{t}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        problems
    }

    /// Returns the patch of exported profile `profile`.
    fn exported(&self, profile: &str) -> Option<&PatchSpec> {
        self.patches.get(self.exports.get(profile)?)
    }

    /// Returns exported profile `profile`'s patch's hook, if it has one.
    fn only_hook(&self, profile: &str) -> Option<String> {
        let hooks = hooks(self.exported(profile)?);
        match hooks.len() {
            1 => hooks.into_keys().next(),
            _ => None,
        }
    }

    /// The module whose names `name` is qualified with: `<world>/…`.
    fn module_of(&self, name: &str) -> Option<&str> {
        let (world, _) = name.split_once('/')?;
        self.modules
            .get_key_value(world)
            .map(|(world, _)| world.as_str())
    }

    /// Returns a problem for each instance the runner configures that the
    /// image doesn't have, and each profile it configures in an instance
    /// whose world doesn't have it.
    fn unknown_config(&self, config: &IndexMap<String, InstanceConfig>) -> Vec<LinkProblem> {
        let mut problems = Vec::new();
        for (instance, instance_config) in config {
            if self.module_of(instance).is_some() {
                continue;
            }
            let Some(image_instance) = self.instances.get(instance) else {
                problems.push(LinkProblem::UnknownInstance {
                    instance: instance.clone(),
                });
                continue;
            };
            // A missing world is reported where the instance links.
            let Some(profiles) = self.worlds.get(&image_instance.world) else {
                continue;
            };
            for profile in instance_config
                .profiles
                .keys()
                .chain(instance_config.implementations.keys())
            {
                if !profiles.contains_key(profile) {
                    problems.push(LinkProblem::UnknownProfile {
                        instance: instance.clone(),
                        profile: profile.clone(),
                    });
                }
            }
        }
        problems
    }
}

/// Links profile `profile` of `instance`, an instance of a module's world:
/// each of its tools calls the hook it's named after, of the exported
/// patch, in the module instance the calling frame holds.
fn link_module_profile(
    instance: &str,
    profile: &str,
    image_profile: &ImageProfile,
    interface: &Arc<Interface>,
    module: &Arc<ExportWorld>,
    deployment: &Deployment<'_>,
    agents: &Arc<Agents>,
) -> Result<Linked, ProfileError> {
    let spec = ProfileSpec {
        name: profile.to_owned(),
        interface: interface.clone(),
        selection: image_profile.selection.clone(),
        binding: image_profile.binding.clone(),
        config: json!({}),
        rename: image_profile.rename.clone(),
    };
    let factory = crate::mint::ModuleFactory {
        instance: instance.to_owned(),
        profile: profile.to_owned(),
        module: module.clone(),
        agents: agents.clone(),
    };
    Linked::link(&factory, &spec, deployment.root)
}

/// Configures `profile` with its instance's `config` and links it to the
/// instance's remote for it, if any, or else the registry's implementation
/// of its interface.
fn link_profile(
    profile: &str,
    image_profile: &ImageProfile,
    interface: &Arc<Interface>,
    config: Option<&InstanceConfig>,
    deployment: &Deployment<'_>,
    agents: &Arc<Agents>,
) -> Result<Linked, ProfileError> {
    let spec = ProfileSpec {
        name: profile.to_owned(),
        interface: interface.clone(),
        selection: image_profile.selection.clone(),
        binding: image_profile.binding.clone(),
        config: config
            .and_then(|config| config.profiles.get(profile))
            .cloned()
            .unwrap_or_else(|| json!({})),
        rename: image_profile.rename.clone(),
    };
    match config.and_then(|config| config.implementations.get(profile)) {
        Some(remote) => Linked::remote(remote.clone(), &spec),
        None => deployment.registry.link_world_profile(
            &spec,
            deployment.root,
            agents,
            deployment.services,
        ),
    }
}

/// Returns the schema of each of `patch`'s hooks, through which its
/// interface calls it.
pub(crate) fn hooks(patch: &PatchSpec) -> IndexMap<String, Schema> {
    patch
        .nodes
        .iter()
        .filter_map(|(id, node)| match node {
            NodeSpec::Hook { schema } => Some((id.to_string(), schema.clone())),
            _ => None,
        })
        .collect()
}
