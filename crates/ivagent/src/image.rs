//! Images: a harness as data, built from `iv.kdl` and linked by a runner.
//!
//! An [`Image`] holds what the harness is: interfaces, profiles, and agents'
//! patches. Everything external is an import it names: provider slots,
//! profile implementations by interface, and intrinsics. [`Image::link`]
//! resolves the imports against a [`Deployment`], collecting every failure.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivcore::{ImageHash, LinkError, Patch, PatchSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Services;
use crate::agent::{AgentSpec, WorldEntry};
use crate::interface::{Interface, Linked, ProfileError, ProfileSpec, Selection};
use crate::link::{LinkContext, ProviderBinding, Registry};
use crate::text::ProviderPath;

/// The image format this build writes and reads.
pub const FORMAT: u32 = 2;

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
/// linking orders agents after the agents they call and skips those whose
/// imports already failed rather than repeat the failure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageAgent {
    pub slot: String,
    pub profiles: Vec<String>,
    pub agents: Vec<String>,
    pub patch: PatchSpec,
}

impl From<&AgentSpec> for ImageAgent {
    fn from(spec: &AgentSpec) -> Self {
        let mut profiles = IndexSet::new();
        let mut agents = IndexSet::new();
        for entry in &spec.world {
            match entry {
                WorldEntry::Profile { profile, .. } => profiles.insert(profile.clone()),
                WorldEntry::Agent { agent, .. } => agents.insert(agent.clone()),
            };
        }
        Self {
            slot: spec.provider.clone(),
            profiles: profiles.into_iter().collect(),
            agents: agents.into_iter().collect(),
            patch: spec.patch(),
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
    /// Configuration by the profile it's for. A profile without an entry is
    /// configured with an empty object.
    pub config: &'a IndexMap<String, Value>,
    /// The directory relative paths in profile config resolve against.
    pub root: &'a Path,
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
    #[error(transparent)]
    Profile(ProfileError),
    #[error("agent `{agent}`: {source}")]
    Agent { agent: String, source: LinkError },
    #[error("agents call each other in a cycle: {0}")]
    Cycle(String),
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
    /// checks its capabilities, configures each profile and links it to the
    /// factory for its interface, then links each agent after the agents it
    /// calls. Every problem is collected; an agent whose imports failed is
    /// skipped.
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

        let interfaces: IndexMap<&str, Arc<Interface>> = self
            .interfaces
            .iter()
            .map(|(name, interface)| (name.as_str(), Arc::new(interface.clone())))
            .collect();
        for profile in deployment.config.keys() {
            if !self.profiles.contains_key(profile) {
                problems.push(LinkProblem::UnknownProfile {
                    profile: profile.clone(),
                });
            }
        }
        let mut profiles = IndexMap::new();
        for (name, profile) in &self.profiles {
            let Some(interface) = interfaces.get(profile.interface.as_str()) else {
                problems.push(LinkProblem::MissingInterface {
                    profile: name.clone(),
                    interface: profile.interface.clone(),
                });
                continue;
            };
            let spec = ProfileSpec {
                name: name.clone(),
                interface: interface.clone(),
                selection: profile.selection.clone(),
                binding: profile.binding.clone(),
                config: deployment
                    .config
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            };
            match deployment.registry.link_profile(&spec, deployment.root) {
                Ok(linked) => {
                    profiles.insert(name.clone(), linked);
                }
                Err(error) => problems.push(LinkProblem::Profile(error)),
            }
        }

        let mut linker = AgentLinker {
            image: self,
            hash: image,
            deployment,
            failed_slots,
            profiles,
            linked: IndexMap::new(),
            settled: HashSet::new(),
            visiting: IndexSet::new(),
            problems,
        };
        for name in self.agents.keys() {
            linker.agent(name);
        }
        if !linker.problems.is_empty() {
            return Err(LinkFailure {
                image,
                problems: linker.problems,
            });
        }
        let mut linked = linker.linked;
        let agents = self
            .agents
            .keys()
            .map(|name| {
                let patch = linked
                    .shift_remove(name)
                    .expect("every agent links when there are no problems");
                (name.clone(), patch)
            })
            .collect();
        Ok(Runtime {
            image,
            agents,
            default_agent: self.default_agent.clone(),
        })
    }
}

/// Links agents in dependency order.
struct AgentLinker<'a> {
    image: &'a Image,
    hash: ImageHash,
    deployment: Deployment<'a>,
    failed_slots: HashSet<&'a str>,
    profiles: IndexMap<String, Linked>,
    linked: IndexMap<String, Arc<Patch>>,
    /// Agents already linked or failed.
    settled: HashSet<&'a str>,
    visiting: IndexSet<&'a str>,
    problems: Vec<LinkProblem>,
}

impl<'a> AgentLinker<'a> {
    /// Links agent `name` unless it was already tried, returning whether it
    /// is linked.
    fn agent(&mut self, name: &'a str) -> bool {
        if self.settled.contains(name) {
            return self.linked.contains_key(name);
        }
        if !self.visiting.insert(name) {
            let mut chain: Vec<&str> = self.visiting.iter().copied().collect();
            chain.push(name);
            self.problems.push(LinkProblem::Cycle(chain.join(" -> ")));
            return false;
        }
        let linked = self.link(name);
        self.visiting.shift_remove(name);
        self.settled.insert(name);
        linked
    }

    fn link(&mut self, name: &'a str) -> bool {
        let Some(agent) = self.image.agents.get(name) else {
            // The callee's caller reports it, as an unknown agent.
            return false;
        };
        let mut ready = !self.failed_slots.contains(agent.slot.as_str());
        ready &= agent.profiles.iter().all(|profile| {
            self.profiles.contains_key(profile) || !self.image.profiles.contains_key(profile)
        });
        for callee in &agent.agents {
            ready &= self.agent(callee) || !self.image.agents.contains_key(callee);
        }
        if !ready {
            return false;
        }
        let ctx = LinkContext {
            services: self.deployment.services,
            providers: self.deployment.providers,
            profiles: &self.profiles,
            agents: &self.linked,
            image: Some(self.hash),
        };
        match self.deployment.registry.link_patch(&agent.patch, &ctx) {
            Ok(patch) => {
                self.linked.insert(name.to_owned(), patch);
                true
            }
            Err(source) => {
                self.problems.push(LinkProblem::Agent {
                    agent: name.to_owned(),
                    source,
                });
                false
            }
        }
    }
}
