//! Linking: resolving what specs name but don't contain. A [`Registry`] holds
//! the implementations: profile factories by interface name and intrinsic
//! factories by name. A [`LinkContext`] holds what intrinsics are linked
//! against: providers, linked worlds, and the runtime's agents.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use indexmap::{IndexMap, IndexSet};
use ivcore::{ImageHash, Intrinsic, LinkError, Patch, PatchSpec};
use ivllm::Provider;
use serde_json::Value;

use crate::Services;
use crate::agent::{self, AgentError, FACILITATOR, PATCH_INTERFACE, RENDER};
use crate::attach::Remote;
use crate::call::{self, CALL};
use crate::history::{self, HISTORY_INTERFACE};
use crate::image::Capability;
use crate::interface::{Factory, Linked, ProfileError, ProfileSpec, Provided, Request};
use crate::middleware::{self, MIDDLEWARE_INTERFACE, NEXT};
use crate::object::{self, OBJECT};
use crate::text::ProviderPath;
use crate::tools;
use crate::tools::patch::{Agents, PatchFactory};

/// A provider agents run on, with the path their text is resolved for and
/// the capabilities the runner declares for it.
#[derive(Clone)]
pub struct ProviderBinding {
    pub provider: Arc<dyn Provider>,
    pub path: ProviderPath,
    pub capabilities: IndexSet<Capability>,
}

impl fmt::Debug for ProviderBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderBinding")
            .field("provider", &self.provider.name())
            .field("path", &self.path)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// What intrinsics are linked against.
#[derive(Clone, Copy)]
pub struct LinkContext<'a> {
    pub services: &'a Services,
    /// Providers by name.
    pub providers: &'a IndexMap<String, ProviderBinding>,
    /// Linked world instances, by instance name.
    pub instances: &'a IndexMap<String, LinkedWorld>,
    /// The runtime's agents, for the agents that call them.
    pub agents: &'a Arc<Agents>,
    /// The image being linked, recorded on each patch.
    pub image: Option<ImageHash>,
}

impl LinkContext<'_> {
    pub fn provider(&self, name: &str) -> Result<&ProviderBinding, AgentError> {
        self.providers
            .get(name)
            .ok_or_else(|| AgentError::UnknownProvider(name.to_owned()))
    }
}

/// An instance of a world, its profiles linked: agents that name it share
/// their implementations, and the attachments of remote ones.
#[derive(Clone, Debug, Default)]
pub struct LinkedWorld {
    /// The world's profiles, by name, each configured for this instance.
    pub profiles: IndexMap<String, Linked>,
    /// Whether it's a patch's slot: its profiles are its type's, and stand
    /// for those of whatever instance the patch is passed.
    pub slot: bool,
}

impl LinkedWorld {
    pub fn new(profiles: IndexMap<String, Linked>) -> Self {
        Self {
            profiles,
            slot: false,
        }
    }
}

/// Constructs an intrinsic from its arguments.
pub trait IntrinsicFactory: Send + Sync {
    fn construct(&self, args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>>;
}

impl<F> IntrinsicFactory for F
where
    F: Fn(&Value, &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> + Send + Sync,
{
    fn construct(&self, args: &Value, ctx: &LinkContext<'_>) -> anyhow::Result<Arc<dyn Intrinsic>> {
        self(args, ctx)
    }
}

/// What a [`WorldFactory`] builds against: the runtime its tools run in.
#[derive(Clone, Copy)]
pub struct WorldContext<'a> {
    /// The runtime's agents, patches, and (once linked) worlds.
    pub agents: &'a Arc<Agents>,
    pub services: &'a Services,
}

/// Builds implementations of an interface's tools that need the runtime,
/// e.g. to call its patches or read its conversations, so they link only
/// into worlds.
pub trait WorldFactory: Send + Sync {
    fn provide(
        &self,
        request: &Request<'_>,
        runtime: WorldContext<'_>,
    ) -> anyhow::Result<Vec<Provided>>;
}

impl<F> WorldFactory for F
where
    F: Fn(&Request<'_>, WorldContext<'_>) -> anyhow::Result<Vec<Provided>> + Send + Sync,
{
    fn provide(
        &self,
        request: &Request<'_>,
        runtime: WorldContext<'_>,
    ) -> anyhow::Result<Vec<Provided>> {
        self(request, runtime)
    }
}

/// A [`WorldFactory`] bound to its runtime.
struct Bound<'a> {
    factory: &'a dyn WorldFactory,
    runtime: WorldContext<'a>,
}

impl Factory for Bound<'_> {
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
        self.factory.provide(request, self.runtime)
    }
}

/// Implementations of what specs import: profile factories and remotes by
/// interface name, and intrinsic factories by name.
#[derive(Clone, Default)]
pub struct Registry {
    profiles: IndexMap<String, Arc<dyn Factory>>,
    world_profiles: IndexMap<String, Arc<dyn WorldFactory>>,
    remotes: IndexMap<String, Arc<dyn Remote>>,
    /// The interfaces whose profile factories act on the machine they run on.
    machine: IndexSet<String>,
    intrinsics: IndexMap<String, Arc<dyn IntrinsicFactory>>,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field(
                "profiles",
                &self
                    .profiles
                    .keys()
                    .chain(self.world_profiles.keys())
                    .collect::<Vec<_>>(),
            )
            .field(
                "remotes",
                &self
                    .remotes
                    .iter()
                    .map(|(interface, remote)| (interface, remote.describe()))
                    .collect::<Vec<_>>(),
            )
            .field("intrinsics", &self.intrinsics.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Registry {
    /// Returns a registry of the built-ins: the `ReadFs`, `WriteFs`, `Command`, `Shell`,
    /// `Neovim`, and `Time` profile factories, the `Middleware` and `History`
    /// world factories, and the [`RENDER`], [`FACILITATOR`],
    /// [`CALL`], and [`OBJECT`] intrinsics.
    pub fn builtin() -> Self {
        let mut registry = Self::default();
        registry
            .register_machine("ReadFs", tools::fs::provide)
            .register_machine("WriteFs", tools::fs::provide)
            .register_machine("Command", tools::command::provide)
            .register_machine("Shell", tools::shell::provide)
            .register_machine("Neovim", tools::nvim::provide)
            .register("Rex", tools::rex::provide)
            .register("RexCommand", tools::rex::provide)
            .register("Time", tools::time::provide)
            .register_world(MIDDLEWARE_INTERFACE, middleware::provide)
            .register_world(HISTORY_INTERFACE, history::provide)
            .register_intrinsic(RENDER, agent::render)
            .register_intrinsic(FACILITATOR, agent::facilitator)
            .register_intrinsic(CALL, call::call)
            .register_intrinsic(NEXT, middleware::next)
            .register_intrinsic(OBJECT, object::object);
        registry
    }

    /// Registers the profile factory for `interface`, which runs in the
    /// harness whatever makes the instance.
    pub fn register(
        &mut self,
        interface: impl Into<String>,
        factory: impl Factory + 'static,
    ) -> &mut Self {
        let interface = interface.into();
        self.machine.shift_remove(&interface);
        self.profiles.insert(interface, Arc::new(factory));
        self
    }

    /// Registers the profile factory for `interface`, whose tools act on the
    /// machine they run on: an instance with a profile of it is made by one
    /// of the runner's factories, which says what implements it. The harness
    /// links with this one only to check the profile.
    pub fn register_machine(
        &mut self,
        interface: impl Into<String>,
        factory: impl Factory + 'static,
    ) -> &mut Self {
        let interface = interface.into();
        self.register(interface.clone(), factory);
        self.machine.insert(interface);
        self
    }

    /// Whether what implements `interface` acts on the machine it runs on,
    /// and no remote implements it instead.
    pub fn needs_machine(&self, interface: &str) -> bool {
        self.machine.contains(interface) && !self.remotes.contains_key(interface)
    }

    /// Registers the world factory for `interface`, in place of any profile
    /// factory.
    pub fn register_world(
        &mut self,
        interface: impl Into<String>,
        factory: impl WorldFactory + 'static,
    ) -> &mut Self {
        let interface = interface.into();
        self.profiles.shift_remove(&interface);
        self.machine.shift_remove(&interface);
        self.world_profiles.insert(interface, Arc::new(factory));
        self
    }

    /// Registers `remote` as the implementation of `interface`, in place of
    /// any factory.
    pub fn register_remote(
        &mut self,
        interface: impl Into<String>,
        remote: Arc<dyn Remote>,
    ) -> &mut Self {
        self.remotes.insert(interface.into(), remote);
        self
    }

    pub fn register_intrinsic(
        &mut self,
        name: impl Into<String>,
        factory: impl IntrinsicFactory + 'static,
    ) -> &mut Self {
        self.intrinsics.insert(name.into(), Arc::new(factory));
        self
    }

    /// Builds `profile`'s tools with the factory for its interface and checks
    /// them against the interface. A remote's tools are checked when they're
    /// attached instead.
    pub fn link_profile(&self, profile: &ProfileSpec, base: &Path) -> Result<Linked, ProfileError> {
        if let Some(remote) = self.remotes.get(&profile.interface.name) {
            return Linked::remote(remote.clone(), profile);
        }
        let factory =
            self.profiles
                .get(&profile.interface.name)
                .ok_or_else(|| ProfileError::NoFactory {
                    profile: profile.name.clone(),
                    interface: profile.interface.name.clone(),
                })?;
        Linked::link(factory.as_ref(), profile, base)
    }

    /// Links `profile` as [`Registry::link_profile`] does, except that a
    /// world factory may implement it, and a patch's interface
    /// (`patch:<name>`) without a remote calls that patch of `agents`.
    pub fn link_world_profile(
        &self,
        profile: &ProfileSpec,
        base: &Path,
        agents: &Arc<Agents>,
        services: &Services,
    ) -> Result<Linked, ProfileError> {
        let interface = &profile.interface.name;
        if !self.remotes.contains_key(interface)
            && let Some(factory) = self.world_profiles.get(interface)
        {
            let bound = Bound {
                factory: factory.as_ref(),
                runtime: WorldContext { agents, services },
            };
            return Linked::link(&bound, profile, base);
        }
        match interface.strip_prefix(PATCH_INTERFACE) {
            Some(patch) if !self.remotes.contains_key(interface) => Linked::link(
                &PatchFactory {
                    agents: agents.clone(),
                    patch: patch.to_owned(),
                },
                profile,
                base,
            ),
            _ => self.link_profile(profile, base),
        }
    }

    /// Builds `spec`, constructing each intrinsic it names against `ctx`.
    pub fn link_patch(
        &self,
        spec: &PatchSpec,
        ctx: &LinkContext<'_>,
    ) -> Result<Arc<Patch>, LinkError> {
        spec.link(ctx.image, &mut |source| {
            let factory = self.intrinsics.get(&source.name).ok_or_else(|| {
                anyhow::anyhow!("no intrinsic named `{}` is registered", source.name)
            })?;
            factory.construct(&source.args, ctx)
        })
    }
}
