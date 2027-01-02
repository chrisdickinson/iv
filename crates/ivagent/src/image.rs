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
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use ivcore::{
    HarnessHandle, ImageHash, InstanceId, LinkError, NodeSpec, PatchSpec, Principal, Schema,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Services;
use crate::address::{PatchAddress, RUNNER_PREFIX, Side};
use crate::agent::{PATCH_INTERFACE, embedded};
use crate::attach::Remote;
use crate::call::{ERROR, SUCCESS};
use crate::export::{ExportError, ExportInstance, ExportWorld};
use crate::interface::{Interface, Linked, ProfileError, ProfileSpec, Rename};
use crate::link::{LinkContext, LinkedWorld, ProviderBinding, Registry};
use crate::middleware::{Layer, LayerKind, NEXT, NextArgs, Site, Stack, fit, intercept_input};
use crate::mint::{
    AttachSpec, Backing, Factories, FactoryBinding, Keeper, Makes, Mint, MintProfile, MintSpec,
    Minting, Placement, Resolve, SlotTool,
};
use crate::text::ProviderPath;
use crate::tools::patch::{Agents, Calls, Shared};
use crate::world::ToolImpl;

/// The image format this build writes and reads.
pub const FORMAT: u32 = 13;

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

/// A harness as data. The default is an empty one, for a runner that has only
/// its own patches.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// The image's own world, unnamed, which its consumers (the TUI,
    /// `ivcli`, the runner's triggers and middleware) instantiate: each
    /// profile's patch, by profile name. Consumers reach only these.
    pub exports: IndexMap<String, PatchBinding>,
    pub slots: IndexMap<String, Slot>,
    /// The interfaces the profiles use, those it exports and `patch:<name>`
    /// ones included.
    pub interfaces: IndexMap<String, Interface>,
    /// World definitions, by name. A world is a type: of its instances, and
    /// of the slots that take one.
    pub worlds: IndexMap<String, ImageWorld>,
    /// Instances of the worlds, by name. A patch uses those it declares and
    /// those it's passed; whatever is passed the same one shares its
    /// substrate.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub instances: IndexMap<String, ImageInstance>,
    /// Patches the harness writes, by name. Their nodes call tools of
    /// instances and run agents, whose internal patches they embed.
    pub patches: IndexMap<String, PatchSpec>,
    /// The instances each patch is passed, by patch and then by slot.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, IndexMap<String, ImageInput>>,
    /// Imported modules, by the world each one's exported world is here:
    /// an instance of that world is an instance of the module.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub modules: IndexMap<String, Image>,
}

/// An instance a patch is passed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// The world whose instances fit.
    pub world: String,
    /// Whether it may be passed none: then agents using it have no tools of
    /// it, and calls to it fail.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// A world: its profiles, and what it's attached to and attaches.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageWorld {
    /// The instances its profiles are passed, by name: the world whose
    /// instances fit. A world that takes any is minted only as an
    /// attachment. A module's are its image's.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, String>,
    /// Its profiles by name, those its attachments add included.
    pub profiles: IndexMap<String, ImageProfile>,
    /// What's minted with each of its instances, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ImageAttachment>,
}

/// A world attached to another: each instance of the other mints one of
/// it, and is one of its inputs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub world: String,
    /// The input that what it's attached to fills.
    pub fills: String,
    /// The profile filling a role (the lifecycle), rather than all of them
    /// joining the world's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The instance passed as each of its other inputs, by input.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, String>,
}

/// A patch, and the instances a profile of its interface passes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchBinding {
    pub patch: String,
    /// The instance passed as each of the patch's slots, by slot: one the
    /// image declares, or an input of the profile's world.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub inputs: IndexMap<String, String>,
    /// The slots left for each call to pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<String>,
}

impl From<&str> for PatchBinding {
    fn from(patch: &str) -> Self {
        Self {
            patch: patch.to_owned(),
            ..Self::default()
        }
    }
}

/// An instance of a world: the world it instantiates, and who owns it,
/// which says when it's minted and how long it lives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageInstance {
    pub world: String,
    #[serde(default, skip_serializing_if = "InstanceOwner::is_export")]
    pub owner: InstanceOwner,
    /// For an input: whether whoever instantiates the image may leave it out.
    /// A runner never makes one.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    /// For an input: how long a call waits for whoever lent it to be there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_secs: Option<u64>,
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

/// A profile in an image: its interface, by name, its binding, and how
/// its world renames its tools. Its configuration is the runner's, supplied
/// at link.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageProfile {
    pub interface: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub binding: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename: Option<Rename>,
    /// Whether an instance passed for one of its world may lack it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    /// What implements it, if not the runner.
    #[serde(default, skip_serializing_if = "Implementer::is_runner")]
    pub by: Implementer,
}

/// What implements a world's profile.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Implementer {
    /// The runner, or a module, if the world is one's.
    #[default]
    Runner,
    /// A patch of the image, whose interface the profile has.
    Patch(PatchBinding),
    /// Profile `profile` of the world's attachment at `index`.
    Attached { index: usize, profile: String },
}

impl Implementer {
    fn is_runner(&self) -> bool {
        *self == Self::Runner
    }
}

impl ImageProfile {
    /// Returns the profile as `spec` has it, implemented by `by`.
    pub fn new(spec: &ProfileSpec, by: Implementer) -> Self {
        Self {
            interface: spec.interface.name.clone(),
            binding: spec.binding.clone(),
            rename: spec.rename.clone(),
            optional: spec.optional,
            by,
        }
    }

    /// Returns the profile as named `name`, configured with `config`.
    fn spec(&self, name: &str, interface: &Arc<Interface>, config: Value) -> ProfileSpec {
        ProfileSpec {
            name: name.to_owned(),
            interface: interface.clone(),
            binding: self.binding.clone(),
            config,
            rename: self.rename.clone(),
            optional: self.optional,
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
    /// What makes the instances that need a machine, by the runner's name
    /// for it.
    pub factories: &'a IndexMap<String, FactoryBinding>,
    /// The runner's own patches, if it declares any.
    pub runner: Option<RunnerImage<'a>>,
    /// The directory relative paths in profile config resolve against.
    pub root: &'a Path,
}

/// The patches a runner declares, which its triggers and middleware call, as
/// an image exporting each by its name. They link apart from the image the
/// runner links: they reach only the instances the runner declares for them,
/// and whatever call they're intercepting. The runner's middleware and
/// factories select those instances and their worlds as `runner/<name>`.
#[derive(Clone, Copy)]
pub struct RunnerImage<'a> {
    pub image: &'a Image,
    /// How the runner configures its own instances' profiles, by instance.
    pub instances: &'a IndexMap<String, InstanceConfig>,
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

/// A linked image: its exported world, which consumers instantiate. It holds
/// no instances itself: whoever instantiates it passes its inputs.
#[derive(Debug)]
pub struct Runtime {
    pub image: ImageHash,
    /// The image's world: each exported profile's patch. Unexported
    /// patches link too, but only patches reach them.
    pub exports: Arc<ExportWorld>,
}

impl Runtime {
    /// Tells `keeper` of the instances made from now on that a restart would
    /// lose. Later calls are ignored.
    pub(crate) fn kept_by(&self, keeper: Arc<dyn Keeper>) {
        let _ = self.exports.agents().shared().calls.keeper.set(keeper);
    }

    /// The patches of `side`.
    pub fn world(&self, side: Side) -> Option<&Arc<ExportWorld>> {
        match side {
            Side::Image => Some(&self.exports),
            Side::Runner => self.exports.runner(),
        }
    }

    /// Mints an instance of the image's exported world for `owner`, whose calls
    /// `harness` runs, with one of the runner's own patches beside it, passing
    /// it an instance for each of its inputs, by name: see
    /// [`ExportWorld::mint`].
    pub fn instantiate(
        &self,
        harness: &HarnessHandle,
        owner: Principal,
        inputs: IndexMap<String, Arc<Mint>>,
    ) -> Result<Arc<ExportInstance>, ExportError> {
        self.exports.instantiate(harness, owner, inputs)
    }

    /// Instantiates the image's exported world for `owner` as
    /// [`Runtime::instantiate`] does, passing it a new instance for each of
    /// its inputs but the optional ones, which it goes without.
    pub fn instantiate_minting(
        &self,
        harness: &HarnessHandle,
        owner: Principal,
    ) -> anyhow::Result<Arc<ExportInstance>> {
        self.instantiate_lent(harness, owner, IndexMap::new())
    }

    /// Instantiates the image's exported world for `owner` as
    /// [`Runtime::instantiate_minting`] does, passing it the instances `lent`
    /// for its inputs, optional or not, rather than minting those.
    pub(crate) fn instantiate_lent(
        &self,
        harness: &HarnessHandle,
        owner: Principal,
        mut lent: IndexMap<String, Arc<Mint>>,
    ) -> anyhow::Result<Arc<ExportInstance>> {
        for (name, _) in self.exports.inputs() {
            if !lent.contains_key(name) && !self.exports.is_optional(name) {
                lent.insert(name.to_owned(), self.exports.mint(name)?);
            }
        }
        Ok(self.instantiate(harness, owner, lent)?)
    }

    /// Waits until every instance is disposed, once its owner let go of it:
    /// for a process about to exit, which closed its export instances.
    pub async fn close(&self) {
        self.exports.close().await;
        // Last, as intercepts of what that disposes may use them.
        if let Some(runner) = self.exports.runner() {
            runner.close().await;
        }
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
        if self.problems.iter().any(LinkProblem::needs_factory) {
            f.write_str(THIS_MACHINE)?;
        }
        Ok(())
    }
}

/// How a runner makes everything no other factory does on the machine it's on.
const THIS_MACHINE: &str = r#"
to have this machine make whatever no other factory does, add to the runner:
  factory here {
      command "ivsrv" "tools"
      makes "*"
  }"#;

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
    #[error("factory `{factory}`: {message}")]
    Factory { factory: String, message: String },
    #[error(
        "instance `{instance}` of world `{world}` needs a machine, for its profile `{profile}` \
         (`{interface}`), and no factory makes it"
    )]
    NoFactory {
        /// Named as the runner does, as `world` is.
        instance: String,
        world: String,
        profile: String,
        interface: String,
    },
    #[error("world `{world}` attaches itself")]
    AttachmentCycle { world: String },
    #[error(
        "the runner configures profile `{profile}` in instance `{instance}`, but a world attached to it \
         implements that"
    )]
    AttachedProfile { instance: String, profile: String },
    #[error("module `{world}`: {}", .failure.problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Module {
        world: String,
        failure: Box<LinkFailure>,
    },
    #[error("the runner's patches: {}", .failure.problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    Runner { failure: Box<LinkFailure> },
    #[error(
        "the runner configures profile `{profile}` in instance `{instance}`, whose world doesn't \
         have it"
    )]
    UnknownProfile { instance: String, profile: String },
    #[error("instance `{instance}`: {source}")]
    Profile {
        instance: String,
        source: Box<ProfileError>,
    },
    #[error("patch `{patch}`: {source}")]
    Patch { patch: String, source: LinkError },
    #[error("intercept `{patch}`: {message}")]
    Middleware {
        patch: PatchAddress,
        message: String,
    },
}

impl LinkProblem {
    /// Whether it's, or includes, an instance no factory makes.
    fn needs_factory(&self) -> bool {
        match self {
            Self::NoFactory { .. } => true,
            Self::Module { failure, .. } | Self::Runner { failure } => {
                failure.problems.iter().any(Self::needs_factory)
            }
            _ => false,
        }
    }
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
        let calls = Arc::<Calls>::default();
        let sharing = || {
            Arc::new(Shared {
                calls: calls.clone(),
                live: Default::default(),
            })
        };
        let mut problems = self.check_middleware(&deployment);
        let layers = self.layers(&deployment);
        let services = Services {
            middleware: layers.clone().into(),
            ..deployment.services.clone()
        };
        let factories = Arc::new(Factories {
            bindings: deployment.factories.clone(),
            layers,
            calls: calls.clone(),
        });
        let mut runner = None;
        if let Some(RunnerImage { image, instances }) = deployment.runner {
            let own = Deployment {
                services: &services,
                instances,
                factories: &selecting(deployment.factories, RUNNER_PREFIX),
                runner: None,
                ..deployment
            };
            match image.link_sharing(own, sharing(), &factories, RUNNER_PREFIX, None) {
                Ok(linked) => runner = Some(linked.exports),
                Err(failure) => problems.push(LinkProblem::Runner {
                    failure: Box::new(failure),
                }),
            }
        }
        let deployment = Deployment {
            services: &services,
            ..deployment
        };
        let linked = self.link_sharing(deployment, sharing(), &factories, "", runner);
        if problems.is_empty() {
            return linked;
        }
        problems.extend(linked.err().map(|f| f.problems).unwrap_or_default());
        Err(LinkFailure {
            image: self.hash(),
            problems,
        })
    }

    /// Returns the runner's middleware, each intercept with the hook it calls:
    /// one may be left out if its patch has only one.
    fn layers(&self, deployment: &Deployment<'_>) -> Vec<Layer> {
        let mut layers = deployment.services.middleware.to_vec();
        for layer in &mut layers {
            if let LayerKind::Patch(address) = &mut layer.kind
                && address.hook.is_none()
            {
                let image = self.on(address.side, deployment);
                address.hook = image.and_then(|image| image.only_hook(&address.name));
            }
        }
        layers
    }

    /// Links the image as [`Image::link`] does, sharing `shared` with what
    /// imports it, if anything. What the runner's names for this image's
    /// instances and worlds start with is `prefix`: nothing, for the one it
    /// links. `runner` are the runner's own patches.
    fn link_sharing(
        &self,
        deployment: Deployment<'_>,
        shared: Arc<Shared>,
        factories: &Arc<Factories>,
        prefix: &str,
        runner: Option<Arc<ExportWorld>>,
    ) -> Result<Runtime, LinkFailure> {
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
        problems.extend(self.check_makes(&deployment, prefix));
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
            .exporting(self.exports.clone())
            .sharing(shared.clone())
            .choosing((prefix == RUNNER_PREFIX).then(|| {
                let names = factories.bindings.keys();
                names.cloned().collect()
            }))
            .run_by(runner.as_ref().map(|runner| runner.agents().clone())),
        );
        if prefix.is_empty() {
            shared.calls.fill(&agents);
        }
        let layers = &deployment.services.middleware;
        let stack = Stack::new(layers, &agents);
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
            let services = Services {
                middleware: Arc::new([]),
                ..deployment.services.clone()
            };
            let within = format!("{world}/");
            let deployment = Deployment {
                services: &services,
                instances: &instances,
                factories: &selecting(deployment.factories, &within),
                ..deployment
            };
            let linked = module.link_sharing(
                deployment,
                shared.clone(),
                factories,
                &format!("{prefix}{within}"),
                None,
            );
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
        let mut linker = InstanceLinker {
            image: self,
            deployment: &deployment,
            interfaces: &interfaces,
            agents: &agents,
            modules: &modules,
            factories,
            prefix,
            problems,
        };
        let mut instances = IndexMap::new();
        let mut mint_specs = IndexMap::new();
        let mut failed_instances = HashSet::new();
        for (instance, image_instance) in &self.instances {
            let Some(spec) = linker.instance(instance, image_instance) else {
                failed_instances.insert(instance.as_str());
                continue;
            };
            // Each tool calls the instance its caller's frame holds, inside
            // the middleware around it.
            let mut profiles = IndexMap::new();
            for (profile, minted) in &spec.profiles {
                let mut linked = minted.resolved.clone();
                spec.wrap(&mut linked, &stack, None);
                profiles.insert(profile.clone(), linked);
            }
            instances.insert(instance.clone(), LinkedWorld::new(profiles));
            mint_specs.insert(instance.clone(), Arc::new(spec));
        }
        let mut slots: IndexMap<&str, IndexMap<String, LinkedWorld>> = IndexMap::new();
        for (patch, inputs) in &self.inputs {
            let linked = inputs
                .iter()
                .filter_map(|(slot, input)| {
                    Some((slot.clone(), linker.slot(patch, slot, &input.world)?))
                })
                .collect();
            slots.insert(patch, linked);
        }
        let mut problems = linker.problems;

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
            // A slot hides an instance of the image with its name.
            let mut visible = instances.clone();
            visible.extend(slots.shift_remove(name.as_str()).unwrap_or_default());
            let ctx = LinkContext {
                services: deployment.services,
                providers: deployment.providers,
                instances: &visible,
                agents: &agents,
                image: Some(image),
            };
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
            layers: layers.to_vec(),
        }));
        let capabilities = self
            .exports
            .iter()
            .map(|(profile, export)| (profile, &self.patches[&export.patch]))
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
            .map(|(profile, export)| (profile.clone(), patches[&export.patch].clone()))
            .collect();
        Ok(Runtime {
            image,
            exports: Arc::new(
                ExportWorld::new(patches, capabilities, agents, runner)
                    .describing(self.descriptions())
                    .continuing(self.continuing()),
            ),
        })
    }

    /// Returns a problem for each selection of a factory that selects
    /// nothing, an instance that needs no machine, or what another factory
    /// does. A module's are checked as it links, and so are the runner's own,
    /// if it has any.
    fn check_makes(&self, deployment: &Deployment<'_>, prefix: &str) -> Vec<LinkProblem> {
        let mut problems = Vec::new();
        let mut selected: Vec<(&Makes, &str)> = Vec::new();
        for (factory, binding) in deployment.factories {
            for makes in &binding.makes {
                let name = makes.name();
                let own = name.is_some_and(|name| name.starts_with(RUNNER_PREFIX));
                if name.is_some_and(|name| self.module_of(name).is_some())
                    || own && deployment.runner.is_some()
                {
                    continue;
                }
                let world = match makes {
                    Makes::Instance(name) => self.instances.get(name).map(|i| Some(&i.world)),
                    Makes::World(world) => self.worlds.contains_key(world).then_some(Some(world)),
                    // The runner's names for a module's or its own were
                    // checked with the image's.
                    Makes::Everything if !prefix.is_empty() => continue,
                    Makes::Everything => Some(None),
                };
                let mut problem = |message: &str| {
                    problems.push(LinkProblem::Factory {
                        factory: factory.clone(),
                        message: format!("it makes {makes}, {message}"),
                    });
                };
                match world {
                    None if own => problem("and the runner declares no patches of its own"),
                    None => problem("which the image doesn't have"),
                    Some(Some(world)) if !self.needs_machine(world, deployment.registry) => {
                        problem("but nothing in that needs a machine, so there's nothing to make")
                    }
                    Some(_) => {}
                }
                match selected.iter().find(|(other, _)| *other == makes) {
                    Some((_, other)) => problem(&format!("and so does factory `{other}`")),
                    None => selected.push((makes, factory)),
                }
            }
        }
        problems
    }

    /// Returns the image whose exports are the patches of `side`: this one, or
    /// the runner's.
    fn on<'a>(&'a self, side: Side, deployment: &Deployment<'a>) -> Option<&'a Image> {
        match side {
            Side::Image => Some(self),
            Side::Runner => deployment.runner.map(|runner| runner.image),
        }
    }

    /// Returns a problem for each intercept naming a patch there isn't, or
    /// whose hook can't take an intercepted call, or that chooses a factory
    /// for what isn't one's `request`, or that the runner doesn't have.
    fn check_middleware(&self, deployment: &Deployment<'_>) -> Vec<LinkProblem> {
        let mut problems = Vec::new();
        for layer in deployment.services.middleware.iter() {
            let LayerKind::Patch(address) = &layer.kind else {
                continue;
            };
            let mut problem = |message: String| {
                problems.push(LinkProblem::Middleware {
                    patch: address.clone(),
                    message,
                });
            };
            let image = self.on(address.side, deployment);
            let Some((image, patch)) =
                image.and_then(|image| Some((image, image.exported(&address.name)?)))
            else {
                problem(match address.side {
                    Side::Image => "the image doesn't export it".to_owned(),
                    Side::Runner => "the runner declares no such patch".to_owned(),
                });
                continue;
            };
            let sample = Site {
                world: String::new(),
                instance: String::new(),
                profile: String::new(),
                interface: String::new(),
                tool: String::new(),
                minted: None,
                factory: layer.only.is_factorys().then(String::new),
            };
            let input = intercept_input(&sample, Some(InstanceId::generate()), json!({}));
            for message in image.check_intercept(address, patch, &input) {
                problem(message);
            }
            let chosen: Vec<String> = patch.nodes.values().filter_map(chooses).collect();
            if let Some(factory) = chosen.first()
                && !layer.only.is_requests()
            {
                problem(format!(
                    "it continues with `factory \"{factory}\"`, so it must select only \
                     factories' `request`s: `intercept \"*/factory/request\" \
                     caller=\"factory\"`"
                ));
            }
            for factory in chosen {
                if !deployment.factories.contains_key(&factory) {
                    problem(format!(
                        "it continues with factory `{factory}`, which the runner doesn't have"
                    ));
                }
            }
        }
        problems
    }

    /// Says what keeps the runner from calling `patch`, exported as `address`
    /// names it, with `input`, an intercepted call: the hook must take it,
    /// and the patch have exactly the terminals `success` and `error`.
    fn check_intercept(
        &self,
        address: &PatchAddress,
        patch: &PatchSpec,
        input: &Value,
    ) -> Vec<String> {
        let hook = address.hook.clone();
        let Some(hook) = hook.or_else(|| self.only_hook(&address.name)) else {
            return vec![format!(
                "it has several hooks: name the one that takes the call, `{address}/<hook>`"
            )];
        };
        let mut problems = Vec::new();
        match patch.nodes.get(hook.as_str()) {
            Some(NodeSpec::Hook { schema }) => {
                if let Err(error) = schema.validate(&fit(schema, input.clone())) {
                    problems.push(format!(
                        "hook `{hook}` can't take an intercepted call `{{tool, world, instance, \
                         instance_id, profile, interface, arguments}}` ({error})"
                    ));
                }
            }
            _ => problems.push(format!("it has no hook `{hook}`")),
        }
        let terminals: Vec<&str> = patch
            .nodes
            .iter()
            .filter(|(_, node)| matches!(node, NodeSpec::Terminal { .. }))
            .map(|(id, _)| id.as_str())
            .collect();
        if terminals.len() != 2 || ![SUCCESS, ERROR].iter().all(|t| terminals.contains(t)) {
            problems.push(format!(
                "its terminals must be `{SUCCESS}` and `{ERROR}`; it has {}",
                terminals
                    .iter()
                    .map(|t| format!("`{t}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        problems
    }

    /// Returns what each hook of each exported profile does, by profile and
    /// hook, for a caller that's no provider's model in particular.
    fn descriptions(&self) -> IndexMap<String, IndexMap<ivcore::NodeId, String>> {
        let of = |export: &PatchBinding| {
            let interface = self
                .interfaces
                .get(&format!("{PATCH_INTERFACE}{}", export.patch))?;
            let described = interface.tools.iter().filter_map(|tool| {
                let text = tool.description.resolve(&ProviderPath::default())?;
                // Nothing is known of its caller to fill it in with.
                let text = text.render(&Value::Null).ok()?;
                Some((tool.name.as_str().into(), text))
            });
            Some(described.collect())
        };
        self.exports
            .iter()
            .filter_map(|(profile, export)| Some((profile.clone(), of(export)?)))
            .collect()
    }

    /// Returns the exported profiles whose patches run an agent that can pick
    /// its conversation up again.
    fn continuing(&self) -> IndexSet<String> {
        let continues = |profile: &&String| {
            let agents = self.exported(profile).map(embedded).unwrap_or_default();
            agents.iter().any(|agent| agent.continues)
        };
        self.exports.keys().filter(continues).cloned().collect()
    }

    /// Returns the patch of exported profile `profile`.
    fn exported(&self, profile: &str) -> Option<&PatchSpec> {
        self.patches.get(&self.exports.get(profile)?.patch)
    }

    /// Returns exported profile `profile`'s patch's hook, if it has one.
    fn only_hook(&self, profile: &str) -> Option<String> {
        let hooks = hooks(self.exported(profile)?);
        match hooks.len() {
            1 => hooks.into_keys().next(),
            _ => None,
        }
    }

    /// Whether instances of `world` have a profile that needs a machine,
    /// unless the runner gives one's another implementation.
    fn needs_machine(&self, world: &str, registry: &Registry) -> bool {
        !self.modules.contains_key(world)
            && self.worlds.get(world).is_some_and(|world| {
                world.profiles.values().any(|profile| {
                    profile.by.is_runner() && registry.needs_machine(&profile.interface)
                })
            })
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
            let Some(world) = self.worlds.get(&image_instance.world) else {
                continue;
            };
            for profile in instance_config
                .profiles
                .keys()
                .chain(instance_config.implementations.keys())
            {
                let (instance, profile) = (instance.clone(), profile.clone());
                match world.profiles.get(&profile).map(|profile| &profile.by) {
                    None => problems.push(LinkProblem::UnknownProfile { instance, profile }),
                    Some(Implementer::Attached { .. }) => {
                        problems.push(LinkProblem::AttachedProfile { instance, profile });
                    }
                    Some(_) => {}
                }
            }
        }
        problems
    }
}

/// Links an image's instances and slots, collecting what's wrong.
struct InstanceLinker<'a> {
    image: &'a Image,
    deployment: &'a Deployment<'a>,
    interfaces: &'a IndexMap<&'a str, Arc<Interface>>,
    agents: &'a Arc<Agents>,
    modules: &'a IndexMap<String, Arc<ExportWorld>>,
    factories: &'a Arc<Factories>,
    /// What the runner's names for the image's start with.
    prefix: &'a str,
    problems: Vec<LinkProblem>,
}

impl InstanceLinker<'_> {
    /// Links instance `name` and what its world attaches, or returns `None`
    /// if any of it fails.
    fn instance(&mut self, name: &str, instance: &ImageInstance) -> Option<MintSpec> {
        let config = self.deployment.instances.get(name);
        let mut spec = self.world(name, &instance.world, config, &mut Vec::new())?;
        spec.owner = instance.owner.clone();
        spec.optional = instance.optional;
        spec.wait = instance.wait_secs.map(Duration::from_secs);
        spec.inputs = instance.inputs.clone();
        let module = !matches!(self.prefix, "" | RUNNER_PREFIX);
        // A module's importer passes it one that's made already, and nothing
        // here makes an optional one.
        if !(module && spec.owner == InstanceOwner::Input || spec.optional) {
            self.check_made(&spec);
        }
        Some(spec)
    }

    /// Finds a problem if `spec`, or what's attached to it, needs a machine
    /// and no factory makes it.
    fn check_made(&mut self, spec: &MintSpec) {
        let mut profiles = spec.profiles.iter();
        if spec.placement.is_none()
            && let Some((name, profile)) =
                profiles.find(|(_, profile)| matches!(profile.backing, Backing::Substrate))
        {
            self.problems.push(LinkProblem::NoFactory {
                instance: format!("{}{}", self.prefix, spec.name),
                world: format!("{}{}", self.prefix, spec.world),
                profile: name.clone(),
                interface: profile.linked.spec().interface.name.clone(),
            });
        }
        for attachment in &spec.attachments {
            self.check_made(&attachment.spec);
        }
    }

    /// Links world `world`, one of whose instances is, or is attached to,
    /// `instance`; `within` are the worlds it's being attached to.
    fn world(
        &mut self,
        instance: &str,
        world: &str,
        config: Option<&InstanceConfig>,
        within: &mut Vec<String>,
    ) -> Option<MintSpec> {
        if within.iter().any(|outer| outer == world) {
            self.problems.push(LinkProblem::AttachmentCycle {
                world: world.to_owned(),
            });
            return None;
        }
        let image: &Image = self.image;
        let Some(definition) = image.worlds.get(world) else {
            self.problems.push(LinkProblem::MissingWorld {
                instance: instance.to_owned(),
                world: world.to_owned(),
            });
            return None;
        };
        // A module that didn't link is reported already.
        let module = match image.modules.contains_key(world) {
            true => Some(self.modules.get(world)?.clone()),
            false => None,
        };
        let mut complete = true;
        let mut profiles = IndexMap::new();
        for (name, profile) in &definition.profiles {
            match self.profile(instance, world, name, profile, module.is_some(), config) {
                Ok(profile) => {
                    profiles.insert(name.clone(), profile);
                }
                Err(problem) => {
                    self.problems.push(problem);
                    complete = false;
                }
            }
        }
        within.push(world.to_owned());
        let mut attachments = Vec::new();
        for attachment in &definition.attachments {
            match self.world(instance, &attachment.world, None, within) {
                Some(mut spec) => {
                    spec.inputs = attachment.inputs.clone();
                    let fills = attachment.fills.clone();
                    attachments.push(AttachSpec {
                        spec: Arc::new(spec),
                        fills,
                        role: attachment.role.clone(),
                    });
                }
                None => complete = false,
            }
        }
        within.pop();
        let made = profiles
            .values()
            .any(|profile| matches!(profile.backing, Backing::Substrate));
        complete.then(|| MintSpec {
            name: instance.to_owned(),
            world: world.to_owned(),
            prefix: self.prefix.to_owned(),
            owner: InstanceOwner::Export,
            optional: false,
            wait: None,
            placement: made
                .then(|| self.placement(instance, world, !within.is_empty()))
                .flatten(),
            profiles,
            module,
            inputs: IndexMap::new(),
            attachments,
        })
    }

    /// Returns what makes `instance` of `world`: the factory selecting it by
    /// name, or else by its world, or else the one making everything. One
    /// attached to `instance` doesn't go by its name.
    fn placement(&self, instance: &str, world: &str, attached: bool) -> Option<Arc<Placement>> {
        let by_name = Makes::Instance(instance.to_owned());
        let by_world = Makes::World(world.to_owned());
        let selecting = |makes: &Makes| {
            let mut factories = self.deployment.factories.iter();
            factories.find(|(_, binding)| binding.makes.contains(makes))
        };
        let (factory, _) = (!attached)
            .then(|| selecting(&by_name))
            .flatten()
            .or_else(|| selecting(&by_world))
            .or_else(|| selecting(&Makes::Everything))?;
        Some(Arc::new(Placement {
            factories: self.factories.clone(),
            factory: factory.clone(),
            name: format!("{}{instance}", self.prefix),
            world: format!("{}{world}", self.prefix),
        }))
    }

    /// Links profile `name` of `instance`. One the runner implements is
    /// configured with its instance's `config` and linked to the instance's
    /// remote for it, if any, or else the registry's implementation of its
    /// interface, which an instance's factory replaces if that needs a
    /// machine. Nothing need implement one that only a client lends.
    fn profile(
        &self,
        instance: &str,
        world: &str,
        name: &str,
        profile: &ImageProfile,
        module: bool,
        config: Option<&InstanceConfig>,
    ) -> Result<MintProfile, LinkProblem> {
        let interface = self.interface(world, name, profile)?;
        let settings = config
            .and_then(|config| config.profiles.get(name))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let spec = profile.spec(name, interface, settings);
        let failed = |source| LinkProblem::Profile {
            instance: instance.to_owned(),
            source: Box::new(source),
        };
        let remote = config.and_then(|config| config.implementations.get(name));
        let instances = &self.image.instances;
        let only_lent = instances
            .get(instance)
            .is_some_and(|spec| spec.optional && spec.world == world);
        let linked = match remote {
            Some(remote) => Some(Linked::remote(remote.clone(), &spec)),
            None if module || only_lent => None,
            None if matches!(profile.by, Implementer::Attached { .. }) => None,
            None => Some(self.deployment.registry.link_world_profile(
                &spec,
                self.deployment.root,
                self.agents,
                self.deployment.services,
            )),
        };
        let linked = linked.transpose().map_err(failed)?;
        // A runner may implement a patch's interface itself.
        let remote = linked.as_ref().is_some_and(|l| l.attachment().is_some());
        let backing = match &profile.by {
            _ if remote => Backing::Harness,
            _ if module => Backing::Module,
            Implementer::Runner if self.deployment.registry.needs_machine(&profile.interface) => {
                Backing::Substrate
            }
            Implementer::Runner => Backing::Harness,
            Implementer::Patch(binding) => Backing::Patch(binding.clone()),
            Implementer::Attached { index, profile } => Backing::Attached {
                index: *index,
                profile: profile.clone(),
            },
        };
        let resolve = |tool: &str| -> Arc<dyn ToolImpl> {
            Arc::new(Resolve {
                instance: instance.to_owned(),
                profile: name.to_owned(),
                tool: tool.to_owned(),
                agents: self.agents.clone(),
            })
        };
        let linked = match linked {
            Some(linked) => linked,
            None => Linked::dispatch(&spec, |tool, _| resolve(tool)),
        };
        let mut resolved = linked.clone();
        resolved.resolve_with(|tool, _, _| resolve(tool));
        Ok(MintProfile {
            linked,
            resolved,
            backing,
        })
    }

    fn interface(
        &self,
        world: &str,
        profile: &str,
        image: &ImageProfile,
    ) -> Result<&Arc<Interface>, LinkProblem> {
        self.interfaces
            .get(image.interface.as_str())
            .ok_or_else(|| LinkProblem::MissingInterface {
                world: world.to_owned(),
                profile: profile.to_owned(),
                interface: image.interface.clone(),
            })
    }

    /// Links slot `slot` of `patch` as its type, `world`, declares it: its
    /// tools call whatever instance the patch is passed.
    fn slot(&mut self, patch: &str, slot: &str, world: &str) -> Option<LinkedWorld> {
        let Some(definition) = self.image.worlds.get(world) else {
            self.problems.push(LinkProblem::MissingWorld {
                instance: format!("{patch}/{slot}"),
                world: world.to_owned(),
            });
            return None;
        };
        let mut profiles = IndexMap::new();
        for (name, profile) in &definition.profiles {
            let linked = self.interface(world, name, profile).map(|interface| {
                let spec = profile.spec(name, interface, json!({}));
                Linked::dispatch(&spec, |tool, caller| {
                    Arc::new(SlotTool {
                        slot: slot.to_owned(),
                        profile: name.clone(),
                        tool: tool.to_owned(),
                        caller,
                        agents: self.agents.clone(),
                    })
                })
            });
            match linked {
                Ok(linked) => {
                    profiles.insert(name.clone(), linked);
                }
                Err(problem) => {
                    self.problems.push(problem);
                    return None;
                }
            }
        }
        Some(LinkedWorld {
            profiles,
            slot: true,
        })
    }
}

/// Returns `factories`, each making only what it does of the names starting
/// with `prefix`, which it goes on without.
fn selecting(
    factories: &IndexMap<String, FactoryBinding>,
    prefix: &str,
) -> IndexMap<String, FactoryBinding> {
    factories
        .iter()
        .map(|(name, binding)| {
            let makes = binding.makes.iter();
            let binding = FactoryBinding {
                makes: makes.filter_map(|makes| makes.within(prefix)).collect(),
                ..binding.clone()
            };
            (name.clone(), binding)
        })
        .collect()
}

/// Returns the factory `node` continues a `request` with, if it's a `next`
/// that names one.
fn chooses(node: &NodeSpec) -> Option<String> {
    match node {
        NodeSpec::Intrinsic(intrinsic) if intrinsic.name == NEXT => {
            serde_json::from_value::<NextArgs>(intrinsic.args.clone())
                .ok()?
                .factory
        }
        _ => None,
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
