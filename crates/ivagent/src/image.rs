//! Images: a harness as data, built from `iv.kdl` and linked by a runner.
//!
//! An [`Image`] holds what the harness is: interfaces, profiles, the worlds
//! that use them, and agents' patches. Everything external is an import it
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
use ivcore::{ImageHash, LinkError, NodeSpec, Patch, PatchSpec, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Services;
use crate::agent::{AgentSpec, START, WorldEntry};
use crate::attach::Remote;
use crate::interface::{Interface, Linked, ProfileError, ProfileSpec, Selection};
use crate::link::{LinkContext, LinkedWorld, ProviderBinding, Registry};
use crate::text::ProviderPath;
use crate::tools::patch::Agents;

/// The image format this build writes and reads.
pub const FORMAT: u32 = 3;

// MARK: Provider slots

/// Something a provider can do that an agent may require.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Accepts tool definitions and returns tool calls.
    Tools,
    /// Constrains a reply to JSON a schema accepts, as an agent's
    /// conclusion is.
    StructuredOutput,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityError {
    #[error("unknown capability `{0}`; expected `tools` or `structured_output`")]
    Unknown(String),
    #[error(
        "`tool_choice` is retired: exits conclude with structured output; declare `structured_output`"
    )]
    Retired,
}

impl FromStr for Capability {
    type Err = CapabilityError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        match source {
            "tools" => Ok(Self::Tools),
            "structured_output" => Ok(Self::StructuredOutput),
            "tool_choice" => Err(CapabilityError::Retired),
            other => Err(CapabilityError::Unknown(other.to_owned())),
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tools => "tools",
            Self::StructuredOutput => "structured_output",
        })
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
            Reason::Declared => write!(f, "the slot requires `{capability}`"),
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
    pub default_agent: String,
    pub slots: IndexMap<String, Slot>,
    /// The interfaces the profiles use.
    pub interfaces: IndexMap<String, Interface>,
    pub profiles: IndexMap<String, ImageProfile>,
    /// What agents can use, by name: profiles and agents. Agents that name
    /// the same world share it.
    pub worlds: IndexMap<String, Vec<WorldEntry>>,
    pub agents: IndexMap<String, ImageAgent>,
}

/// A profile in an image: its interface, by name, what it selects, and its
/// binding. Its configuration is the runner's, supplied at link.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageProfile {
    pub interface: String,
    #[serde(default)]
    pub selection: Selection,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub binding: Value,
}

/// An agent in an image: its patch, plus the imports the patch uses, so
/// linking skips an agent whose imports already failed rather than repeat
/// the failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageAgent {
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world: Option<String>,
    pub patch: PatchSpec,
}

impl From<&AgentSpec> for ImageAgent {
    fn from(spec: &AgentSpec) -> Self {
        Self {
            slot: spec.provider.clone(),
            world: spec.world.clone(),
            patch: spec.patch(),
        }
    }
}

impl ImageAgent {
    /// Returns the schema of the hook the agent is entered through.
    fn hook(&self) -> Schema {
        match self.patch.nodes.get(START) {
            Some(NodeSpec::Hook { schema }) => schema.clone(),
            _ => Schema::default(),
        }
    }
}

impl From<&ProfileSpec> for ImageProfile {
    fn from(spec: &ProfileSpec) -> Self {
        Self {
            interface: spec.interface.name.clone(),
            selection: spec.selection.clone(),
            binding: spec.binding.clone(),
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
    /// How the runner configures profiles, in every world and in each.
    pub config: &'a ProfileConfig,
    /// The directory relative paths in profile config resolve against.
    pub root: &'a Path,
}

/// How a runner configures an image's profiles. A world's profile is
/// configured with its world's object over the profile's, key by key, and
/// with an empty object when neither has one.
#[derive(Clone, Debug, Default)]
pub struct ProfileConfig {
    /// Configuration by profile, in every world that uses it.
    pub profiles: IndexMap<String, Value>,
    /// Configuration and implementations by world.
    pub worlds: IndexMap<String, WorldConfig>,
}

/// How a runner configures one world's profiles.
#[derive(Clone, Default)]
pub struct WorldConfig {
    /// Configuration by profile, over the profile's own.
    pub profiles: IndexMap<String, Value>,
    /// Remotes implementing profiles, by profile, in place of the factory or
    /// remote for each one's interface.
    pub implementations: IndexMap<String, Arc<dyn Remote>>,
}

impl fmt::Debug for WorldConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorldConfig")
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

impl ProfileConfig {
    /// Returns the configuration of `profile` in `world`.
    fn get(&self, world: &str, profile: &str) -> Value {
        let mut config = match self.profiles.get(profile) {
            Some(Value::Object(object)) => object.clone(),
            _ => serde_json::Map::new(),
        };
        if let Some(Value::Object(object)) = self
            .worlds
            .get(world)
            .and_then(|world| world.profiles.get(profile))
        {
            config.extend(object.clone());
        }
        Value::Object(config)
    }
}

/// A linked image: its agents, built into patches.
#[derive(Debug)]
pub struct Runtime {
    pub image: ImageHash,
    /// In the image's order.
    pub agents: IndexMap<String, Arc<Patch>>,
    pub default_agent: String,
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
    #[error("provider slot `{slot}`{}:\n  {requirement}; the provider doesn't declare it", path_suffix(.path))]
    Capability {
        slot: String,
        path: ProviderPath,
        requirement: Requirement,
    },
    #[error("profile `{profile}`: interface `{interface}` isn't in the image")]
    MissingInterface { profile: String, interface: String },
    #[error("the runner configures profile `{profile}`, which the image doesn't have")]
    UnknownProfile { profile: String },
    #[error("the runner configures world `{world}`, which the image doesn't have")]
    UnknownWorld { world: String },
    #[error("the runner configures profile `{profile}` in world `{world}`, which doesn't use it")]
    UnusedProfile { world: String, profile: String },
    #[error("world `{world}`: {source}")]
    Profile { world: String, source: ProfileError },
    #[error("agent `{agent}`: {source}")]
    Agent { agent: String, source: LinkError },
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
    /// checks its capabilities, configures each world's profiles and links
    /// them to the implementation for their interface, then links each
    /// agent. Agents call each other by name, so they link in any order and
    /// may call each other in cycles. Every problem is collected; an agent
    /// whose slot or world failed is skipped.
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
                if !binding.capabilities.contains(&requirement.capability) {
                    problems.push(LinkProblem::Capability {
                        slot: slot.clone(),
                        path: binding.path.clone(),
                        requirement: requirement.clone(),
                    });
                    failed_slots.insert(slot.as_str());
                }
            }
        }

        problems.extend(self.unknown_config(deployment.config));
        let interfaces: IndexMap<&str, Arc<Interface>> = self
            .interfaces
            .iter()
            .map(|(name, interface)| (name.as_str(), Arc::new(interface.clone())))
            .collect();
        let mut worlds = IndexMap::new();
        let mut failed_worlds = HashSet::new();
        for (world, entries) in &self.worlds {
            let mut profiles = IndexMap::new();
            for profile in profiles_of(entries) {
                if profiles.contains_key(profile) {
                    continue;
                }
                let image_profile = &self.profiles[profile];
                let linked = match interfaces.get(image_profile.interface.as_str()) {
                    None => Err(LinkProblem::MissingInterface {
                        profile: profile.to_owned(),
                        interface: image_profile.interface.clone(),
                    }),
                    Some(interface) => self
                        .link_profile(world, profile, interface, &deployment)
                        .map_err(|source| LinkProblem::Profile {
                            world: world.clone(),
                            source,
                        }),
                };
                match linked {
                    Ok(linked) => {
                        profiles.insert(profile.to_owned(), linked);
                    }
                    Err(problem) => {
                        problems.push(problem);
                        failed_worlds.insert(world.as_str());
                    }
                }
            }
            worlds.insert(
                world.clone(),
                LinkedWorld {
                    entries: entries.clone(),
                    profiles,
                },
            );
        }

        let agents = Arc::new(Agents::new(
            self.agents
                .iter()
                .map(|(name, agent)| (name.clone(), agent.hook()))
                .collect(),
        ));
        let ctx = LinkContext {
            services: deployment.services,
            providers: deployment.providers,
            worlds: &worlds,
            agents: &agents,
            image: Some(image),
        };
        let mut linked = IndexMap::with_capacity(self.agents.len());
        for (name, agent) in &self.agents {
            if failed_slots.contains(agent.slot.as_str())
                || agent
                    .world
                    .as_deref()
                    .is_some_and(|world| failed_worlds.contains(world))
            {
                continue;
            }
            match deployment.registry.link_patch(&agent.patch, &ctx) {
                Ok(patch) => {
                    linked.insert(name.clone(), patch);
                }
                Err(source) => problems.push(LinkProblem::Agent {
                    agent: name.clone(),
                    source,
                }),
            }
        }
        if !problems.is_empty() {
            return Err(LinkFailure { image, problems });
        }
        agents.fill(linked.clone());
        Ok(Runtime {
            image,
            agents: linked,
            default_agent: self.default_agent.clone(),
        })
    }

    /// Returns a problem for each profile or world the runner configures
    /// that the image doesn't have, and each profile it configures in a
    /// world that doesn't use it.
    fn unknown_config(&self, config: &ProfileConfig) -> Vec<LinkProblem> {
        let mut problems = Vec::new();
        for profile in config.profiles.keys() {
            if !self.profiles.contains_key(profile) {
                problems.push(LinkProblem::UnknownProfile {
                    profile: profile.clone(),
                });
            }
        }
        for (world, world_config) in &config.worlds {
            let Some(entries) = self.worlds.get(world) else {
                problems.push(LinkProblem::UnknownWorld {
                    world: world.clone(),
                });
                continue;
            };
            let used: HashSet<&str> = profiles_of(entries).collect();
            for profile in world_config
                .profiles
                .keys()
                .chain(world_config.implementations.keys())
            {
                if !used.contains(profile.as_str()) {
                    problems.push(LinkProblem::UnusedProfile {
                        world: world.clone(),
                        profile: profile.clone(),
                    });
                }
            }
        }
        problems
    }

    /// Configures `profile` for `world` and links it to the world's remote
    /// for it, if any, or else the registry's implementation of its
    /// interface.
    fn link_profile(
        &self,
        world: &str,
        profile: &str,
        interface: &Arc<Interface>,
        deployment: &Deployment<'_>,
    ) -> Result<Linked, ProfileError> {
        let image_profile = &self.profiles[profile];
        let spec = ProfileSpec {
            name: profile.to_owned(),
            interface: interface.clone(),
            selection: image_profile.selection.clone(),
            binding: image_profile.binding.clone(),
            config: deployment.config.get(world, profile),
        };
        let remote = deployment
            .config
            .worlds
            .get(world)
            .and_then(|config| config.implementations.get(profile));
        match remote {
            Some(remote) => Linked::remote(remote.clone(), &spec),
            None => deployment.registry.link_profile(&spec, deployment.root),
        }
    }
}

/// Returns the profiles a world's entries use, in order, with repeats.
fn profiles_of(entries: &[WorldEntry]) -> impl Iterator<Item = &str> {
    entries.iter().filter_map(|entry| match entry {
        WorldEntry::Profile { profile, .. } => Some(profile.as_str()),
        WorldEntry::Agent { .. } => None,
    })
}
