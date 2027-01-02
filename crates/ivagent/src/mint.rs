//! Minting instances of worlds.
//!
//! Where an instance is declared says who owns it: a patch's are minted per
//! entry into the patch, the image's per instance of its exported world,
//! and an `input` is passed in by whoever instantiates the image. Each is
//! minted on first use, by the factory the runner selects it for, and
//! disposed when its owner ends. Only an instance with a profile that needs a
//! machine (see [`Registry::needs_machine`]) has a factory, which says what
//! implements those; the rest run in the harness, as linked with the image.
//!
//! A factory's calls go through the runner's middleware that selects
//! `caller="factory"`, as tools of profile `factory` of the instance
//! (`<instance>/factory/<tool>`), in the frame whose call minted it: an
//! intercept can refuse `request` or `ready`, so nothing is minted, but not
//! `dispose`, which the factory is asked for even if the intercept doesn't
//! continue it. `request`'s `factory` argument names the factory that gets
//! it: at first the one that `makes` the instance, and whichever an intercept
//! continues it with. The first to succeed gets the instance's other calls.
//!
//! A world may attach others: each instance of it mints one of each, passes
//! itself as one of their inputs, and offers their profiles as its own. One
//! attached for a role, the lifecycle, isn't offered: its `ready` runs before
//! the instance's owner gets it, and its `dispose` before the factory's, seen
//! by middleware as the factory's calls are (`<instance>/<profile>/ready`).
//!
//! A patch reaches the instances it's passed, by slot, and those it
//! declares. Tools resolve them when they're called, through the calling
//! frame (see [`crate::tools::patch::Frame`]): linking makes each tool of a
//! slot a [`SlotTool`], and of a declared instance a [`Resolve`], which find
//! the instance and call its implementation of the tool.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{ActionContext, InstanceId, RecordId, Schema};
use serde_json::{Map, Value, json};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore, watch};

use crate::Services;
use crate::address::Side;
use crate::attach::{self, Connection, Remote, Route};
use crate::export::{ExportInstance, ExportWorld, Within};
use crate::image::{InstanceOwner, PatchBinding};
use crate::interface::{Linked, ProfileSpec};
use crate::lend::{Lender, Lent, lent_by};
use crate::link::{LinkedWorld, Registry};
use crate::middleware::{Caller, Layer, Site, Stack, fit};
use crate::tools;
use crate::tools::patch::{Agents, Calls, Frame, HeldFrame};
use crate::world::ToolImpl;

// MARK: Factories

/// Makes instances of a world: the prelude's `Factory` interface.
#[async_trait]
pub trait InstanceFactory: Send + Sync {
    /// Says what it is, for messages.
    fn describe(&self) -> String;

    /// Starts making instance `instance` of `world`, declared as `name`,
    /// returning a handle the harness passes back.
    async fn request(&self, instance: InstanceId, name: &str, world: &str)
    -> anyhow::Result<Value>;

    /// Waits until the instance can be reached.
    async fn ready(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()>;

    /// Returns what implements `profile`, which needs a machine, on a ready
    /// instance.
    fn reach(&self, instance: InstanceId, handle: &Value, profile: &ProfileSpec) -> Reach;

    /// Releases the instance. Disposing twice is harmless.
    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()>;

    /// Checks that it's able to make instances, before any is needed.
    async fn check(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// What implements a profile on a factory's instance.
pub enum Reach {
    /// The registry's implementation, in the harness, with these keys of its
    /// configuration set where its interface takes them.
    Host(Map<String, Value>),
    /// The instance's own tools.
    Remote(Arc<dyn Remote>),
}

/// A factory as the runner names it.
#[derive(Clone)]
pub struct FactoryBinding {
    /// The instances it makes unless an intercept chooses another.
    pub makes: Vec<Makes>,
    pub factory: Arc<dyn InstanceFactory>,
    /// Holds a permit per live instance, for a factory with `max`.
    pub limit: Option<Arc<Semaphore>>,
}

/// Selects instances for a factory. An imported module's names are
/// `<import>/…`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Makes {
    /// The instance the image declares with this name, though not what its
    /// world attaches to it.
    Instance(String),
    /// Every instance of this world that no factory selects by name.
    World(String),
    /// Every instance that needs a machine and no factory selects otherwise,
    /// the modules' and the runner's own among them.
    Everything,
}

impl Makes {
    /// The name it selects by, if it selects by one.
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Instance(name) | Self::World(name) => Some(name),
            Self::Everything => None,
        }
    }

    /// Returns what it selects of the names starting with `prefix`, a
    /// module's or the runner's own.
    pub(crate) fn within(&self, prefix: &str) -> Option<Self> {
        let strip = |name: &str| name.strip_prefix(prefix).map(str::to_owned);
        Some(match self {
            Self::Instance(name) => Self::Instance(strip(name)?),
            Self::World(name) => Self::World(strip(name)?),
            Self::Everything => Self::Everything,
        })
    }
}

impl std::fmt::Display for Makes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Instance(name) => write!(f, "instance `{name}`"),
            Self::World(name) => write!(f, "world `{name}`"),
            Self::Everything => f.write_str("everything"),
        }
    }
}

impl FactoryBinding {
    /// A factory holding at most `max` instances at once, whichever worlds
    /// they're of; making another waits for one to be disposed.
    pub fn new(
        factory: Arc<dyn InstanceFactory>,
        max: Option<usize>,
        makes: impl IntoIterator<Item = Makes>,
    ) -> Self {
        Self {
            makes: makes.into_iter().collect(),
            factory,
            limit: max.map(|max| Arc::new(Semaphore::new(max))),
        }
    }
}

impl std::fmt::Debug for FactoryBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let available = self.limit.as_ref().map(|limit| limit.available_permits());
        f.debug_struct("FactoryBinding")
            .field("makes", &self.makes)
            .field("factory", &self.factory.describe())
            .field("available", &available)
            .finish()
    }
}

/// The factories a runner names, for the image it links, the modules that
/// imports and the runner's own patches, and the middleware around their
/// calls.
pub(crate) struct Factories {
    pub(crate) bindings: IndexMap<String, FactoryBinding>,
    pub(crate) layers: Vec<Layer>,
    /// Has the agents of the image the runner links, not of a module.
    pub(crate) calls: Arc<Calls>,
}

impl Factories {
    fn get(&self, name: &str) -> anyhow::Result<&FactoryBinding> {
        self.bindings.get(name).ok_or_else(|| {
            let names: Vec<_> = self.bindings.keys().map(|n| format!("`{n}`")).collect();
            anyhow::anyhow!(
                "the runner has no factory `{name}`; it has {}",
                names.join(", ")
            )
        })
    }
}

/// Told of each instance that has something of its own, which a harness that
/// takes over from this one couldn't reach: something its factory made for it
/// (the handle isn't null), or that its lifecycles did.
#[async_trait]
pub(crate) trait Keeper: Send + Sync {
    /// Instance `id`, named `name`, was made for a call into export instance
    /// `within`, and is about to be used.
    async fn made(&self, within: InstanceId, id: InstanceId, name: &str) -> anyhow::Result<()>;

    /// Instance `id` is disposed.
    async fn disposed(&self, within: InstanceId, id: InstanceId);
}

/// What makes an instance unless middleware chooses otherwise: a factory by
/// name, and what that calls the instance.
pub(crate) struct Placement {
    pub(crate) factories: Arc<Factories>,
    pub(crate) factory: String,
    /// The instance's name and world, qualified as the runner does.
    pub(crate) name: String,
    pub(crate) world: String,
}

/// A factory an MCP server implements. The harness holds one connection to
/// the server, and calls the instances' tools through it: each request names
/// its instance and profile (see [`Route`]), and the server passes it on.
pub struct RemoteFactory {
    shared: Arc<Shared>,
}

impl RemoteFactory {
    pub fn new(remote: Arc<dyn Remote>) -> Self {
        Self {
            shared: Arc::new(Shared {
                remote,
                connection: tokio::sync::Mutex::default(),
            }),
        }
    }

    async fn call(&self, tool: &str, arguments: Value) -> anyhow::Result<Value> {
        let connection = self.shared.connection().await?;
        connection.call(tool, arguments).await
    }
}

/// A factory's server, and the connection to it that everything shares.
struct Shared {
    remote: Arc<dyn Remote>,
    connection: tokio::sync::Mutex<Option<Arc<dyn Connection>>>,
}

impl Shared {
    /// Returns the connection, connecting if there's none or it closed.
    async fn connection(&self) -> anyhow::Result<Arc<dyn Connection>> {
        // Held while connecting, so there's only ever one.
        let mut held = self.connection.lock().await;
        if let Some(connection) = held.as_ref().filter(|connection| !connection.closed()) {
            return Ok(connection.clone());
        }
        let connection = self.remote.connect(&attach::Scope::Runner).await?;
        *held = Some(connection.clone());
        Ok(connection)
    }
}

/// A profile of an instance, through its factory's connection.
struct Routed {
    shared: Arc<Shared>,
    route: Route,
}

#[async_trait]
impl Remote for Routed {
    fn describe(&self) -> String {
        self.shared.remote.describe()
    }

    async fn connect(&self, _scope: &attach::Scope) -> anyhow::Result<Arc<dyn Connection>> {
        Ok(self.shared.connection().await?.routed(self.route.clone()))
    }
}

#[async_trait]
impl InstanceFactory for RemoteFactory {
    fn describe(&self) -> String {
        self.shared.remote.describe()
    }

    async fn request(
        &self,
        instance: InstanceId,
        name: &str,
        world: &str,
    ) -> anyhow::Result<Value> {
        let result = self
            .call(
                "request",
                json!({"instance": instance, "name": name, "world": world}),
            )
            .await?;
        Ok(result.get("handle").cloned().unwrap_or(Value::Null))
    }

    async fn ready(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        self.call("ready", json!({"instance": instance, "handle": handle}))
            .await?;
        Ok(())
    }

    fn reach(&self, instance: InstanceId, handle: &Value, profile: &ProfileSpec) -> Reach {
        Reach::Remote(Arc::new(Routed {
            shared: self.shared.clone(),
            route: Route {
                instance,
                handle: handle.clone(),
                profile: profile.name.clone(),
                interface: profile.interface.name.clone(),
                binding: profile.binding.clone(),
                config: profile.config.clone(),
            },
        }))
    }

    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        self.call("dispose", json!({"instance": instance, "handle": handle}))
            .await?;
        Ok(())
    }

    /// Connects, which a server refuses if it's misconfigured, and checks
    /// that it has a factory's tools.
    async fn check(&self) -> anyhow::Result<()> {
        let offers = self.shared.connection().await?.tools().await?;
        for tool in [REQUEST, READY, DISPOSE] {
            anyhow::ensure!(
                offers.iter().any(|offer| offer.name == tool),
                "it isn't a factory: it has no tool `{tool}`"
            );
        }
        Ok(())
    }
}

// MARK: Minting

/// What a runtime mints its instances from: how each one links, by name.
pub(crate) struct Minting {
    pub(crate) instances: IndexMap<String, Arc<MintSpec>>,
    pub(crate) registry: Registry,
    pub(crate) services: Services,
    pub(crate) root: PathBuf,
    /// The runtime's agents, which hold this.
    pub(crate) agents: Weak<Agents>,
    /// The runner's middleware, for a call pinned to one of its instances.
    pub(crate) layers: Vec<Layer>,
}

impl Minting {
    fn agents(&self) -> anyhow::Result<Arc<Agents>> {
        self.agents
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the runtime is gone"))
    }

    /// Makes a call of the harness's own to `site`, for `ctx`, inside the
    /// middleware selecting it: a lifecycle's.
    async fn call_site(
        &self,
        ctx: &ActionContext,
        site: &Site,
        call: Arc<dyn ToolImpl>,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let agents = self.agents.upgrade();
        call_site(&self.layers, agents, ctx, site, call, arguments).await
    }
}

/// Makes the harness's own `call` to `site`, inside those of `layers`
/// selecting it.
async fn call_site(
    layers: &[Layer],
    agents: Option<Arc<Agents>>,
    ctx: &ActionContext,
    site: &Site,
    call: Arc<dyn ToolImpl>,
    arguments: Value,
) -> anyhow::Result<Value> {
    let implementation = match agents {
        Some(agents) => {
            Stack::new(layers, &agents).wrap(site, Caller::Factory, call, &Schema::any())
        }
        None => call,
    };
    implementation.invoke(ctx, arguments).await
}

/// The profile a factory's calls have, to middleware.
pub(crate) const FACTORY: &str = "factory";

/// The prelude's interface for what makes and disposes of instances.
pub(crate) const FACTORY_INTERFACE: &str = "Factory";

/// The factory's tool that makes an instance, whose intercepts may choose
/// the factory.
pub(crate) const REQUEST: &str = "request";

/// What a factory made for an instance.
#[derive(Clone)]
struct Substrate {
    /// The factory's name.
    by: String,
    factory: Arc<dyn InstanceFactory>,
    handle: Value,
}

/// A substrate, holding its place under its factory's `max`.
struct Made {
    substrate: Substrate,
    /// Held until it's disposed.
    _permit: Option<OwnedSemaphorePermit>,
}

/// How far a `request` got.
#[derive(Default)]
enum Requested {
    #[default]
    Nothing,
    Made(Made),
    /// Its instance took what was made, or gave up on it.
    Settled,
}

enum FactoryTool {
    Request,
    Ready(Substrate),
    Dispose(Substrate),
}

impl FactoryTool {
    fn name(&self) -> &'static str {
        match self {
            Self::Request => REQUEST,
            Self::Ready(_) => READY,
            Self::Dispose(_) => DISPOSE,
        }
    }
}

/// A call to a factory, as a tool middleware wraps: `request {instance,
/// name, world, factory}` → `{handle}`, `ready {instance, handle}` → `{}`,
/// `dispose {instance, handle}` → `{}`. An intercept may continue `request`
/// with another `factory`. The rest are its own arguments, whatever it's
/// continued with, but not if they name another instance: the intercept
/// would believe it had redirected the call.
struct FactoryCall {
    placement: Arc<Placement>,
    tool: FactoryTool,
    id: InstanceId,
    /// Whether a factory was called: a `dispose` an intercept didn't
    /// continue is made anyway.
    reached: AtomicBool,
    /// What a `request` made, locked while one runs.
    requested: Arc<tokio::sync::Mutex<Requested>>,
}

impl FactoryCall {
    fn new(placement: &Arc<Placement>, tool: FactoryTool, id: InstanceId) -> Arc<Self> {
        Arc::new(Self {
            placement: placement.clone(),
            tool,
            id,
            reached: AtomicBool::new(false),
            requested: Arc::default(),
        })
    }

    /// Makes the call, inside the middleware selecting it.
    async fn make(self: &Arc<Self>, ctx: &ActionContext) -> anyhow::Result<Value> {
        let Placement {
            factories,
            factory,
            name,
            world,
        } = &*self.placement;
        let (by, arguments) = match &self.tool {
            FactoryTool::Request => (
                factory,
                json!({"instance": self.id, "name": name, "world": world, "factory": factory}),
            ),
            FactoryTool::Ready(made) | FactoryTool::Dispose(made) => (
                &made.by,
                json!({"instance": self.id, "handle": made.handle}),
            ),
        };
        let site = Site {
            world: world.clone(),
            instance: name.clone(),
            profile: FACTORY.to_owned(),
            interface: FACTORY_INTERFACE.to_owned(),
            tool: self.tool.name().to_owned(),
            minted: Some(self.id),
            factory: Some(by.clone()),
        };
        let Factories { layers, calls, .. } = &**factories;
        let agents = calls.agents(Side::Image).ok();
        call_site(layers, agents, ctx, &site, self.clone(), arguments).await
    }

    /// Asks factory `by` for the instance, waiting for a place under its
    /// `max`, on a task of its own: cancelling the use must not lose track of
    /// what's being made. An intercept that continues it twice gets the same
    /// instance.
    async fn request(&self, by: &str) -> anyhow::Result<Value> {
        let binding = self.placement.factories.get(by)?;
        let mut requested = self.requested.clone().lock_owned().await;
        match &*requested {
            Requested::Nothing => {}
            Requested::Made(Made { substrate, .. }) if substrate.by == by => {
                return Ok(substrate.handle.clone());
            }
            Requested::Made(Made { substrate, .. }) => {
                anyhow::bail!("factory `{}` already made the instance", substrate.by)
            }
            Requested::Settled => anyhow::bail!("the instance's `request` is over"),
        }
        let permit = match &binding.limit {
            Some(limit) => Some(limit.clone().acquire_owned().await?),
            None => None,
        };
        self.reached.store(true, Ordering::SeqCst);
        let (id, placement) = (self.id, self.placement.clone());
        let (by, factory) = (by.to_owned(), binding.factory.clone());
        let requesting = tokio::spawn(async move {
            let handle = factory
                .request(id, &placement.name, &placement.world)
                .await
                .map_err(|error| anyhow::anyhow!("{}: {error:#}", factory.describe()))?;
            *requested = Requested::Made(Made {
                substrate: Substrate {
                    by,
                    factory,
                    handle: handle.clone(),
                },
                _permit: permit,
            });
            anyhow::Ok(handle)
        });
        requesting.await?
    }

    /// Takes what it made, if anything, once it's done; it can't make more.
    async fn settle(&self) -> Option<Made> {
        match std::mem::replace(&mut *self.requested.lock().await, Requested::Settled) {
            Requested::Made(made) => Some(made),
            _ => None,
        }
    }

    /// Calls the factory, or for `request`, the one named `by`.
    async fn call(&self, by: &str) -> anyhow::Result<Value> {
        Ok(match &self.tool {
            FactoryTool::Request => json!({"handle": self.request(by).await?}),
            FactoryTool::Ready(made) => {
                made.factory.ready(self.id, &made.handle).await?;
                json!({})
            }
            FactoryTool::Dispose(made) => {
                self.reached.store(true, Ordering::SeqCst);
                made.factory.dispose(self.id, &made.handle).await?;
                json!({})
            }
        })
    }
}

#[async_trait]
impl ToolImpl for FactoryCall {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        if let Some(instance) = arguments.get("instance") {
            let named: InstanceId = serde_json::from_value(instance.clone())
                .with_context(|| format!("middleware changed `{}`'s instance", self.tool.name()))?;
            anyhow::ensure!(
                named == self.id,
                "middleware changed `{}`'s instance from {} to {named}",
                self.tool.name(),
                self.id
            );
        }
        let by = match arguments.get("factory") {
            None => &self.placement.factory,
            Some(Value::String(by)) => by,
            Some(other) => anyhow::bail!("`factory` is a factory's name, not {other}"),
        };
        self.call(by).await
    }
}

/// How an instance links: its world's profiles, what makes its substrate,
/// and what its world attaches to it.
pub(crate) struct MintSpec {
    /// Its name in the image; an attachment goes by its parent's.
    pub(crate) name: String,
    pub(crate) world: String,
    /// What the runner's names for those start with.
    pub(crate) prefix: String,
    pub(crate) owner: InstanceOwner,
    /// For an input: whether it may be left out.
    pub(crate) optional: bool,
    /// For an input: how long a call waits for whoever lent it to be there.
    pub(crate) wait: Option<Duration>,
    /// What makes it, if any of its profiles needs a machine.
    pub(crate) placement: Option<Arc<Placement>>,
    pub(crate) profiles: IndexMap<String, MintProfile>,
    /// For an instance of an imported module's world: the module.
    pub(crate) module: Option<Arc<ExportWorld>>,
    /// The instances passed as its module's inputs, or an attachment's own,
    /// by input.
    pub(crate) inputs: IndexMap<String, String>,
    /// The worlds attached to it, in order.
    pub(crate) attachments: Vec<AttachSpec>,
}

impl MintSpec {
    /// Its profiles that the runner implements, which are what can be lent.
    pub(crate) fn lendable(&self) -> impl Iterator<Item = (&String, &Linked)> {
        let profiles = self.profiles.iter();
        profiles
            .filter(|(_, profile)| profile.is_runners())
            .map(|(name, profile)| (name, &profile.linked))
    }

    /// Returns it with what `lent` has of it run by `lender`, and without the
    /// rest of what the runner would implement.
    pub(crate) fn lent(&self, lent: &Lent, lender: &Arc<dyn Lender>) -> Self {
        let profiles = self.profiles.iter().filter_map(|(name, profile)| {
            let linked = match profile.is_runners() {
                true if !lent.profiles.contains_key(name) => return None,
                true => lent_by(lender, &profile.linked),
                false => profile.linked.clone(),
            };
            let backing = match profile.is_runners() {
                true => Backing::Harness,
                false => profile.backing.clone(),
            };
            let profile = MintProfile {
                linked,
                resolved: profile.resolved.clone(),
                backing,
            };
            Some((name.clone(), profile))
        });
        Self {
            name: self.name.clone(),
            world: self.world.clone(),
            prefix: self.prefix.clone(),
            owner: self.owner.clone(),
            optional: self.optional,
            wait: self.wait,
            placement: None,
            profiles: profiles.collect(),
            module: None,
            inputs: self.inputs.clone(),
            attachments: self.attachments.clone(),
        }
    }

    /// Wraps a profile of it in `stack`, pinned to instance `id` if it's
    /// that one's.
    pub(crate) fn wrap(&self, linked: &mut Linked, stack: &Stack, id: Option<InstanceId>) {
        let qualified = |name| format!("{}{name}", self.prefix);
        linked.wrap(stack, &qualified(&self.world), &qualified(&self.name), id);
    }

    /// Where a call of the harness's own to `tool` of `profile` goes, for
    /// instance `id`.
    fn site(&self, id: InstanceId, profile: &str, interface: &str, tool: &str) -> Site {
        Site {
            world: format!("{}{}", self.prefix, self.world),
            instance: format!("{}{}", self.prefix, self.name),
            profile: profile.to_owned(),
            interface: interface.to_owned(),
            tool: tool.to_owned(),
            minted: Some(id),
            factory: None,
        }
    }
}

/// A profile of an instance, and what its tools call.
pub(crate) struct MintProfile {
    /// Linked, before any middleware. Only a [`Backing::Harness`]'s
    /// implementations are called.
    pub(crate) linked: Linked,
    /// Its tools as calling the instance the calling frame holds.
    pub(crate) resolved: Linked,
    pub(crate) backing: Backing,
}

impl MintProfile {
    /// Whether the runner implements it, rather than the image.
    fn is_runners(&self) -> bool {
        matches!(self.backing, Backing::Substrate | Backing::Harness)
    }
}

#[derive(Clone)]
pub(crate) enum Backing {
    /// The instance's factory says what implements it.
    Substrate,
    /// What it's linked to implements it, in the harness or over MCP,
    /// whatever makes the instance.
    Harness,
    /// A patch of the image, passed these instances.
    Patch(PatchBinding),
    /// Profile `profile` of the attachment at `index`.
    Attached { index: usize, profile: String },
    /// A patch of the imported module the instance is one of.
    Module,
}

/// A world attached to another: minted with each instance of it.
#[derive(Clone)]
pub(crate) struct AttachSpec {
    pub(crate) spec: Arc<MintSpec>,
    /// The input its parent fills.
    pub(crate) fills: String,
    /// The profile filling a role, whose tools aren't the parent's.
    pub(crate) role: Option<String>,
}

/// How long an attachment's teardown is waited for before its parent's
/// substrate is disposed anyway.
const DETACH: Duration = Duration::from_secs(10);

/// Counts instances that have something to dispose, so whoever ends them
/// can wait until it's done.
#[derive(Clone)]
pub(crate) struct Live(watch::Sender<usize>);

/// Counts one instance until dropped.
struct LiveToken(Live);

impl Default for Live {
    fn default() -> Self {
        Self(watch::Sender::new(0))
    }
}

impl Live {
    fn token(&self) -> LiveToken {
        self.0.send_modify(|count| *count += 1);
        LiveToken(self.clone())
    }

    /// Waits until every instance counted is disposed.
    pub(crate) async fn ended(&self) {
        // The sender is `self`'s, so it doesn't close meanwhile.
        let _ = self.0.subscribe().wait_for(|count| *count == 0).await;
    }
}

impl Drop for LiveToken {
    fn drop(&mut self) {
        self.0.0.send_modify(|count| *count -= 1);
    }
}

// MARK: Owners

/// The instances a patch, a module or an attachment is passed, by slot.
pub(crate) type Slots = IndexMap<String, Handle>;

/// An instance as something other than its owner holds it.
#[derive(Clone)]
pub(crate) enum Handle {
    /// Kept alive while it's held.
    Held(Arc<Mint>),
    /// What an attachment is attached to, which outlives it: its substrate,
    /// usable before the instance is ready for its owner.
    Parent(Weak<Core>),
    /// Nothing: the image's optional input by this name was left out.
    Absent(Arc<str>),
}

/// Nothing was passed for an optional input.
#[derive(Debug, thiserror::Error)]
#[error("`{0}` is optional, and nothing was passed for it")]
pub(crate) struct Absent(Arc<str>);

impl From<Arc<Mint>> for Handle {
    fn from(mint: Arc<Mint>) -> Self {
        Self::Held(mint)
    }
}

impl Handle {
    pub(crate) fn core(&self) -> anyhow::Result<Arc<Core>> {
        match self {
            Self::Held(mint) => Ok(mint.core.clone()),
            Self::Parent(core) => core
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("the instance it's attached to is disposed")),
            Self::Absent(input) => Err(Absent(input.clone()).into()),
        }
    }

    /// Its tools, each inside the middleware of the runtime it belongs to
    /// and calling this instance, whichever frame calls it.
    pub(crate) fn pinned(&self) -> anyhow::Result<LinkedWorld> {
        self.core()?.pinned(self.stage())
    }

    /// Whether nothing was passed, or what was lacks `profile`, which may only
    /// be so for an optional one.
    pub(crate) fn lacks(&self, profile: &str) -> anyhow::Result<bool> {
        Ok(match self {
            Self::Absent(_) => true,
            _ => !self.core()?.spec.profiles.contains_key(profile),
        })
    }

    /// Calls `tool` of `profile` for a harness it's lent to, inside the
    /// middleware covering that.
    pub(crate) async fn lend(
        &self,
        ctx: &ActionContext,
        profile: &str,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let core = self.core()?;
        let spec = &core.spec;
        let linked = spec.profiles.get(profile).map(|profile| &profile.linked);
        let declared = linked.and_then(|linked| linked.tool(tool));
        let Some((linked, (declared, _))) = linked.zip(declared) else {
            anyhow::bail!("`{}` has no tool `{profile}/{tool}`", spec.name);
        };
        // The harness asking checked them, if it's what it says it is.
        let parameters = &declared.parameters.schema;
        parameters
            .validate(&arguments)
            .map_err(|error| anyhow::anyhow!("invalid arguments for `{tool}`: {error}"))?;
        let call = Arc::new(Pinned {
            core: Arc::downgrade(&core),
            stage: self.stage(),
            profile: profile.to_owned(),
            tool: tool.to_owned(),
        });
        let site = spec.site(core.id, profile, &linked.spec().interface.name, tool);
        let stack = Stack::new(&core.minting.layers, &core.minting.agents()?);
        stack
            .wrap(&site, Caller::Loan, call, &declared.returns)
            .invoke(ctx, arguments)
            .await
    }

    fn stage(&self) -> Stage {
        match self {
            Self::Held(_) | Self::Absent(_) => Stage::Ready,
            Self::Parent(_) => Stage::Made,
        }
    }
}

/// How far an instance must be minted for a call to it.
#[derive(Clone, Copy)]
enum Stage {
    /// Its substrate is made: for what's attached to it.
    Made,
    /// Its attachments are minted and its lifecycles ran: for its owner.
    Ready,
}

/// What names mean where an instance is declared.
#[derive(Clone, Default)]
struct Scope {
    /// The export instance the image's own instances are minted for; none
    /// for one an instantiator mints to pass.
    home: Option<Weak<ExportInstance>>,
    /// The instances passed to the patch declaring it.
    slots: Slots,
    /// The instances its owner holds.
    siblings: Weak<Mints>,
}

/// The instances one owner holds, minted on first use.
pub struct Mints {
    minting: Arc<Minting>,
    scope: Scope,
    cells: Mutex<IndexMap<String, Arc<Mint>>>,
    /// Counts them until they're disposed.
    live: Live,
}

impl Mints {
    pub(crate) fn new(
        minting: Arc<Minting>,
        home: Option<Weak<ExportInstance>>,
        slots: Slots,
        live: Live,
    ) -> Arc<Self> {
        Arc::new_cyclic(|siblings| Self {
            minting,
            scope: Scope {
                home,
                slots,
                siblings: siblings.clone(),
            },
            cells: Mutex::default(),
            live,
        })
    }

    /// Returns instance `name`, unminted until first used.
    pub(crate) fn get(&self, name: &str) -> anyhow::Result<Arc<Mint>> {
        let mut cells = self.cells.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mint) = cells.get(name) {
            return Ok(mint.clone());
        }
        let mint = Mint::new(&self.minting, name, self.scope.clone(), Some(&self.live))?;
        cells.insert(name.to_owned(), mint.clone());
        Ok(mint)
    }
}

// MARK: Instances

/// An instance, minted when first used and disposed when its owner, and
/// everything running that it's passed to, let go of it.
pub struct Mint {
    core: Arc<Core>,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mint")
            .field("name", &self.name())
            .field("id", &self.id())
            .field("minted", &self.is_minted())
            .finish()
    }
}

impl Mint {
    fn new(
        minting: &Arc<Minting>,
        name: &str,
        scope: Scope,
        owner: Option<&Live>,
    ) -> anyhow::Result<Arc<Self>> {
        let spec = minting
            .instances
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("the image has no instance `{name}`"))?;
        Ok(Self::as_spec(minting, spec, scope, owner))
    }

    fn as_spec(
        minting: &Arc<Minting>,
        spec: &Arc<MintSpec>,
        scope: Scope,
        owner: Option<&Live>,
    ) -> Arc<Self> {
        let mut live: Vec<Live> = owner.cloned().into_iter().collect();
        if let Ok(agents) = minting.agents() {
            live.push(agents.shared().live.clone());
        }
        Arc::new(Self {
            core: Core::new(minting, spec, scope, Slots::new(), live),
        })
    }

    /// Returns a new instance `name` of the runtime, owned by whoever holds
    /// it.
    pub(crate) fn unowned(minting: &Arc<Minting>, name: &str) -> anyhow::Result<Arc<Self>> {
        Self::new(minting, name, Scope::default(), None)
    }

    /// Returns a new instance as `spec` says, owned by whoever holds it.
    pub(crate) fn of(minting: &Arc<Minting>, spec: MintSpec) -> Arc<Self> {
        Self::as_spec(minting, &Arc::new(spec), Scope::default(), None)
    }

    /// The instance's name in the image.
    pub fn name(&self) -> &str {
        &self.core.spec.name
    }

    /// The world it instantiates.
    pub fn world(&self) -> &str {
        &self.core.spec.world
    }

    /// Its id, which the factory is asked to make it as.
    pub fn id(&self) -> InstanceId {
        self.core.id
    }

    /// Whether it's minted yet.
    pub fn is_minted(&self) -> bool {
        self.core.ready.initialized()
    }
}

impl Drop for Mint {
    fn drop(&mut self) {
        if let Some(minted) = self.core.ready.get() {
            minted.clone().tear_down_later();
        }
    }
}

/// An instance: what it's minted from, and what it was minted as.
pub(crate) struct Core {
    minting: Arc<Minting>,
    spec: Arc<MintSpec>,
    /// Assigned when it's declared, so middleware can name it before it's
    /// minted.
    id: InstanceId,
    scope: Scope,
    /// For an attachment: what it's attached to, by the input that fills.
    passed: Slots,
    /// Counts it among its owner's, and the runtime's, once minted.
    live: Vec<Live>,
    /// Set while it's being minted, for its attachments.
    made: Mutex<Weak<Minted>>,
    ready: OnceCell<Arc<Minted>>,
    /// Its tools inside its runtime's middleware, by stage: [`Core::pinned`].
    pinned: [OnceLock<LinkedWorld>; 2],
}

impl Core {
    fn new(
        minting: &Arc<Minting>,
        spec: &Arc<MintSpec>,
        scope: Scope,
        passed: Slots,
        live: Vec<Live>,
    ) -> Arc<Self> {
        Arc::new(Self {
            minting: minting.clone(),
            spec: spec.clone(),
            id: InstanceId::generate(),
            scope,
            passed,
            live,
            made: Mutex::default(),
            ready: OnceCell::new(),
            pinned: Default::default(),
        })
    }

    pub(crate) fn id(&self) -> InstanceId {
        self.id
    }

    /// The export instance it was minted for. One passed to those has none,
    /// so what it calls runs in the caller's, if `caller` runs in one of the
    /// same runtime.
    fn home(&self, agents: &Agents, caller: &Frame) -> Option<Arc<ExportInstance>> {
        match &self.scope.home {
            Some(home) => home.upgrade(),
            None => caller.home(agents),
        }
    }

    /// Returns the instance a profile of its world binds by `name`: one of
    /// the world's inputs, or one the image declares.
    fn bound(&self, name: &str, caller: &Frame) -> anyhow::Result<Handle> {
        match self.passed.get(name) {
            Some(passed) => Ok(passed.clone()),
            None => {
                let name = self.spec.inputs.get(name).map_or(name, String::as_str);
                self.declared(name, caller)
            }
        }
    }

    /// Returns the instance the image declares as `name`, for a call in
    /// `caller`.
    fn declared(&self, name: &str, caller: &Frame) -> anyhow::Result<Handle> {
        let agents = self.minting.agents()?;
        let home = self.home(&agents, caller);
        anyhow::ensure!(
            home.is_some() || self.scope.home.is_none(),
            "the instance of the image is gone"
        );
        agents.instance_of(home.as_ref(), name)
    }

    /// Returns the instances profile binding `binding` passes. Those
    /// it leaves open are what the action `ctx` passes.
    fn slots(&self, binding: &PatchBinding, ctx: &ActionContext) -> anyhow::Result<Slots> {
        let mut slots = Slots::new();
        let caller = self.minting.agents()?.frame(ctx.root);
        for (slot, name) in &binding.inputs {
            slots.insert(slot.clone(), self.bound(name, &caller)?);
        }
        if !binding.open.is_empty() {
            let passed = self.minting.agents()?.passed(ctx.record);
            for slot in &binding.open {
                let handle = passed.get(slot).ok_or_else(|| {
                    anyhow::anyhow!(
                        "`{}` takes an instance as `{slot}`, and the call passed none",
                        binding.patch
                    )
                })?;
                slots.insert(slot.clone(), handle.clone());
            }
        }
        Ok(slots)
    }

    /// Returns its tools, each inside the middleware of the runtime it
    /// belongs to and calling this instance: how anything it's passed to
    /// calls it, so its runner's middleware covers what they do with it.
    fn pinned(self: &Arc<Self>, stage: Stage) -> anyhow::Result<LinkedWorld> {
        let cell = &self.pinned[stage as usize];
        if let Some(pinned) = cell.get() {
            return Ok(pinned.clone());
        }
        let agents = self.minting.agents()?;
        let stack = Stack::new(&self.minting.layers, &agents);
        let mut profiles = IndexMap::new();
        for (name, profile) in &self.spec.profiles {
            let mut linked = profile.linked.clone();
            linked.resolve_with(|tool, _, _| {
                Arc::new(Pinned {
                    core: Arc::downgrade(self),
                    stage,
                    profile: name.clone(),
                    tool: tool.to_owned(),
                })
            });
            self.spec.wrap(&mut linked, &stack, Some(self.id));
            profiles.insert(name.clone(), linked);
        }
        Ok(cell.get_or_init(|| LinkedWorld::new(profiles)).clone())
    }

    /// Calls `tool` of `profile`, minting the instance as far as `stage` if
    /// it isn't yet.
    async fn call(
        self: &Arc<Self>,
        stage: Stage,
        profile: &str,
        tool: &str,
        ctx: &ActionContext,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let spec = self.spec.profiles.get(profile).ok_or_else(|| {
            anyhow::anyhow!("instance `{}` has no profile `{profile}`", self.spec.name)
        })?;
        let minted = match stage {
            Stage::Ready => self.minted(ctx).await?,
            Stage::Made => self
                .made
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("instance `{}` is disposed", self.spec.name))?,
        };
        match &spec.backing {
            Backing::Substrate => {
                let made = minted.profiles.get(profile);
                if let Some(attachment) = made.and_then(Linked::attachment) {
                    attachment.attach(&attach::Scope::of(ctx)).await?;
                }
                let (_, implementation) =
                    made.and_then(|made| made.tool(tool)).ok_or_else(|| {
                        anyhow::anyhow!("instance profile `{profile}` has no tool `{tool}`")
                    })?;
                implementation.invoke(ctx, arguments).await
            }
            Backing::Harness => {
                if let Some(attachment) = spec.linked.attachment() {
                    attachment.attach(&attach::Scope::of(ctx)).await?;
                }
                let (_, implementation) = spec.linked.tool(tool).ok_or_else(|| {
                    anyhow::anyhow!("instance profile `{profile}` has no tool `{tool}`")
                })?;
                implementation.invoke(ctx, arguments).await
            }
            Backing::Patch(binding) => {
                let slots = self.slots(binding, ctx)?;
                self.call_patch(&binding.patch, slots, tool, ctx, arguments)
                    .await
            }
            Backing::Attached { index, profile } => {
                let attached = &minted.attachments[*index];
                // Boxed, as attachments nest.
                Box::pin(attached.call(Stage::Ready, profile, tool, ctx, arguments)).await
            }
            Backing::Module => {
                minted
                    .export()?
                    .call_nested(ctx, profile, tool.into(), arguments)
                    .await
            }
        }
    }

    /// Calls `hook` of the image's patch `patch`, passing it `slots`, a
    /// frame deeper than `ctx`.
    async fn call_patch(
        &self,
        patch: &str,
        slots: Slots,
        hook: &str,
        ctx: &ActionContext,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let agents = &self.minting.agents()?;
        let frame = agents.frame(ctx.root);
        let home = self.home(agents, &frame);
        let frame = frame.deeper().entering(agents, home, slots);
        let patch = agents.patch(patch)?;
        tools::patch::call_framed(ctx, &patch, hook.into(), arguments, Some((agents, frame))).await
    }

    /// Returns the minted instance, minting it if it isn't yet, for the
    /// call `ctx`.
    async fn minted(self: &Arc<Self>, ctx: &ActionContext) -> anyhow::Result<Arc<Minted>> {
        self.ready.get_or_try_init(|| self.mint(ctx)).await.cloned()
    }

    /// Makes its substrate, then mints its attachments, then runs its
    /// lifecycles' `ready`, each in order. If any fails, or the call is
    /// cancelled, what was made is disposed.
    async fn mint(self: &Arc<Self>, ctx: &ActionContext) -> anyhow::Result<Arc<Minted>> {
        let guard = TearDownOnDrop(Some(Arc::new(self.make(ctx).await?)));
        let minted = guard.0.as_ref().expect("it's kept until the end").clone();
        *self.made.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&minted);
        let readied = async {
            for attached in &minted.attachments {
                Box::pin(attached.minted(ctx)).await?;
            }
            for (index, attachment) in self.spec.attachments.iter().enumerate() {
                if let Some(role) = &attachment.role {
                    minted.lifecycle_ready(index, role, ctx).await?;
                }
            }
            if let Some((keeper, within)) = minted.kept() {
                keeper.made(within, self.id, &self.spec.name).await?;
            }
            anyhow::Ok(())
        }
        .await;
        let minted = guard.disarm();
        match readied {
            Ok(()) => Ok(minted),
            Err(error) => {
                minted.tear_down().await;
                Err(error)
            }
        }
    }

    /// Makes its substrate, if it needs one, and what's minted with it,
    /// itself unminted.
    async fn make(self: &Arc<Self>, ctx: &ActionContext) -> anyhow::Result<Minted> {
        let spec = &self.spec;
        let agents = &self.minting.agents()?;
        let id = self.id;
        let frame = agents.frame(ctx.root);
        let mut minted = Minted {
            core: Arc::downgrade(self),
            spec: spec.clone(),
            minting: self.minting.clone(),
            id,
            origin: Origin::new(ctx, &frame),
            factory: None,
            profiles: IndexMap::new(),
            export: None,
            attachments: Vec::new(),
            readied: Mutex::default(),
            live: Mutex::new(Some(self.live.iter().map(Live::token).collect())),
        };
        if let Some(module) = &spec.module {
            let mut inputs = self.passed.clone();
            for (input, instance) in &spec.inputs {
                inputs.insert(input.clone(), self.input(instance, &frame)?);
            }
            let importer = self.home(agents, &frame);
            let importer = importer.as_ref().map(Arc::downgrade);
            let export = module.instantiate_passing(
                id,
                &ctx.harness,
                inputs,
                importer,
                Within::from(&ctx.authority),
            );
            tracing::debug!(instance = %spec.name, %id, "instantiated a module");
            minted.export = Some(export);
        } else if let Some(placement) = &spec.placement {
            self.request(placement, &mut minted, agents).await?;
        } else {
            tracing::debug!(instance = %spec.name, %id, "minted in the harness");
        }
        let scope = Scope {
            home: self.scope.home.clone(),
            ..Scope::default()
        };
        minted.attachments = spec
            .attachments
            .iter()
            .map(|AttachSpec { spec, fills, .. }| {
                let parent = Handle::Parent(Arc::downgrade(self));
                let passed = Slots::from([(fills.clone(), parent)]);
                Core::new(&self.minting, spec, scope.clone(), passed, Vec::new())
            })
            .collect();
        Ok(minted)
    }

    /// Returns the instance it passes as a module's input by `name`: one
    /// passed to the patch declaring it, one of that patch's own, or one
    /// the image declares, for a call in `caller`.
    fn input(&self, name: &str, caller: &Frame) -> anyhow::Result<Handle> {
        if let Some(passed) = self.scope.slots.get(name) {
            return Ok(passed.clone());
        }
        match self.minting.instances.get(name).map(|spec| &spec.owner) {
            Some(InstanceOwner::Patch { .. }) => Ok(self
                .scope
                .siblings
                .upgrade()
                .ok_or_else(|| anyhow::anyhow!("the call owning `{name}` ended"))?
                .get(name)?
                .into()),
            _ => self.declared(name, caller),
        }
    }

    /// Asks its factory, or the one middleware chooses, for its substrate,
    /// into `minted`.
    async fn request(
        &self,
        placement: &Arc<Placement>,
        minted: &mut Minted,
        agents: &Arc<Agents>,
    ) -> anyhow::Result<()> {
        let (spec, id) = (&self.spec, self.id);
        let request = FactoryCall::new(placement, FactoryTool::Request, id);
        // Disposes what `request` makes, if anything below fails.
        let mut guard = DisposeOnDrop {
            minted,
            request: request.clone(),
            made: None,
            armed: true,
        };
        let result = request
            .make(&guard.minted.origin.ctx)
            .await
            .map_err(|error| {
                anyhow::anyhow!("couldn't make instance `{}`: {error:#}", spec.name)
            })?;
        let mut made = match request.settle().await {
            Some(made) => made,
            // An intercept answered without continuing the call.
            None => Made {
                substrate: Substrate {
                    by: placement.factory.clone(),
                    factory: placement.factories.get(&placement.factory)?.factory.clone(),
                    handle: Value::Null,
                },
                _permit: None,
            },
        };
        if let Some(handle) = result.get("handle") {
            made.substrate.handle = handle.clone();
        }
        let substrate = made.substrate.clone();
        guard.made = Some(made);
        FactoryCall::new(placement, FactoryTool::Ready(substrate.clone()), id)
            .make(&guard.minted.origin.ctx)
            .await?;
        let Substrate {
            by,
            factory,
            handle,
        } = &substrate;
        let mut profiles = IndexMap::new();
        for (name, profile) in &spec.profiles {
            if !matches!(profile.backing, Backing::Substrate) {
                continue;
            }
            let profile = profile.linked.spec();
            let relinked = self
                .relink(profile, factory.reach(id, handle, profile), agents)
                .map_err(|error| {
                    anyhow::anyhow!("instance `{}` profile `{name}`: {error:#}", spec.name)
                })?;
            profiles.insert(name.clone(), relinked);
        }
        guard.keep(profiles);
        tracing::debug!(instance = %spec.name, %id, "minted by `{by}`, {}", factory.describe());
        Ok(())
    }

    /// Links `spec` to what `reach` says implements it.
    fn relink(
        &self,
        spec: &ProfileSpec,
        reach: Reach,
        agents: &Arc<Agents>,
    ) -> anyhow::Result<Linked> {
        let config = match reach {
            Reach::Remote(remote) => return Ok(Linked::remote(remote, spec)?),
            Reach::Host(config) => config,
        };
        let minting = &self.minting;
        let mut spec = spec.clone();
        spec.configure(config);
        Ok(minting
            .registry
            .link_world_profile(&spec, &minting.root, agents, &minting.services)?)
    }
}

/// A minted instance.
pub(crate) struct Minted {
    core: Weak<Core>,
    spec: Arc<MintSpec>,
    minting: Arc<Minting>,
    id: InstanceId,
    origin: Origin,
    /// What a factory made for it.
    factory: Option<Made>,
    /// Its profiles that need a machine, as the factory implements them.
    profiles: IndexMap<String, Linked>,
    /// An instance of an imported module.
    export: Option<Arc<ExportInstance>>,
    /// An instance of each world attached to it, in order.
    attachments: Vec<Arc<Core>>,
    /// The lifecycles whose `ready` succeeded, in order.
    readied: Mutex<Vec<Arc<Lifecycle>>>,
    /// Counts it until it's torn down.
    live: Mutex<Option<Vec<LiveToken>>>,
}

/// Disposes what `request` made, or is making, if it's dropped before it's
/// kept.
struct DisposeOnDrop<'a> {
    minted: &'a mut Minted,
    request: Arc<FactoryCall>,
    /// What `request` made, once it's settled.
    made: Option<Made>,
    armed: bool,
}

impl DisposeOnDrop<'_> {
    fn keep(mut self, profiles: IndexMap<String, Linked>) {
        self.armed = false;
        self.minted.factory = self.made.take();
        self.minted.profiles = profiles;
    }
}

impl Drop for DisposeOnDrop<'_> {
    fn drop(&mut self) {
        let made = self.made.take();
        // Kept, or refused or cancelled before a factory heard of it.
        if !self.armed || (made.is_none() && !self.request.reached.load(Ordering::SeqCst)) {
            return;
        }
        let live = self
            .minted
            .live
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        let (request, minting) = (self.request.clone(), self.minted.minting.clone());
        let (id, origin) = (self.minted.id, self.minted.origin.clone());
        spawn_disposal(id, async move {
            let made = match made {
                Some(made) => Some(made),
                None => request.settle().await,
            };
            if let Some(made) = made {
                let under = origin.enter(&minting);
                made.dispose(id, &request.placement, &under.ctx).await;
            }
            drop(live);
        });
    }
}

impl Made {
    async fn dispose(&self, id: InstanceId, placement: &Arc<Placement>, ctx: &ActionContext) {
        let dispose = FactoryTool::Dispose(self.substrate.clone());
        let call = FactoryCall::new(placement, dispose, id);
        let mut result = call.make(ctx).await;
        if !call.reached.load(Ordering::SeqCst) {
            // An intercept may watch a disposal, not stop it.
            if let Err(error) = &result {
                tracing::warn!(%id, "middleware refused disposing an instance: {error:#}");
            }
            result = call.call(&self.substrate.by).await;
        }
        match result {
            Ok(_) => tracing::debug!(%id, "disposed"),
            Err(error) => tracing::warn!(%id, "disposing an instance failed: {error:#}"),
        }
    }
}

/// Tears an instance down if minting it is cancelled.
struct TearDownOnDrop(Option<Arc<Minted>>);

impl TearDownOnDrop {
    fn disarm(mut self) -> Arc<Minted> {
        self.0.take().expect("it's disarmed once")
    }
}

impl Drop for TearDownOnDrop {
    fn drop(&mut self) {
        if let Some(minted) = self.0.take() {
            minted.tear_down_later();
        }
    }
}

fn spawn_disposal(id: InstanceId, dispose: impl Future<Output = ()> + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(dispose);
        }
        Err(_) => tracing::warn!(%id, "no runtime to dispose an instance on"),
    }
}

/// The call that minted an instance, and what its frame inherited: its
/// disposal runs as part of the same.
#[derive(Clone)]
struct Origin {
    ctx: ActionContext,
    /// Without the instances it holds, which hold this.
    frame: Frame,
    export: Weak<ExportInstance>,
    /// The runner's own patches' instance beside `export`, which the
    /// intercepts of a disposal use, even one after `export` is gone.
    runner: Option<Arc<ExportInstance>>,
}

/// A Root Frame an instance is disposed under.
struct Teardown {
    ctx: ActionContext,
    _frame: Option<HeldFrame>,
}

impl Origin {
    fn new(ctx: &ActionContext, frame: &Frame) -> Self {
        Self {
            ctx: ctx.clone(),
            frame: Frame {
                depth: frame.depth,
                intercepts: frame.intercepts.clone(),
                teardown: true,
                ..Frame::default()
            },
            export: frame
                .export
                .as_ref()
                .map(Arc::downgrade)
                .unwrap_or_default(),
            runner: frame.export.as_ref().and_then(|export| export.runner()),
        }
    }

    /// Returns the context to dispose the instance in: the frame that
    /// minted it is likely gone, so a new one inherits what it did.
    fn enter(&self, minting: &Minting) -> Teardown {
        let ctx = ActionContext {
            root: RecordId::generate(),
            ..self.ctx.clone()
        };
        // Closing an export instance lets go of the runner's beside it
        // before the instances it was passed are disposed.
        let export = self
            .export
            .upgrade()
            .filter(|export| self.runner.is_none() || export.runner().is_some())
            .or_else(|| self.runner.clone());
        let frame = Frame {
            export,
            ..self.frame.clone()
        };
        let _frame = minting
            .agents()
            .ok()
            .map(|agents| agents.hold(ctx.root, frame));
        Teardown { ctx, _frame }
    }
}

impl Minted {
    fn export(&self) -> anyhow::Result<&Arc<ExportInstance>> {
        self.export.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "instance `{}` isn't an instance of a module",
                self.spec.name
            )
        })
    }

    /// Returns who to tell of the instance, and the export instance it was made
    /// for, if it has something of its own.
    fn kept(&self) -> Option<(Arc<dyn Keeper>, InstanceId)> {
        let made = |made: &Made| !made.substrate.handle.is_null();
        let lifecycles = self.spec.attachments.iter().any(|a| a.role.is_some());
        if !lifecycles && !self.factory.as_ref().is_some_and(made) {
            return None;
        }
        let within = self.origin.ctx.authority.instance?;
        let keeper = self
            .minting
            .agents()
            .ok()?
            .shared()
            .calls
            .keeper
            .get()?
            .clone();
        Some((keeper, within))
    }

    /// Runs `ready` of profile `profile` of the attachment at `index`.
    async fn lifecycle_ready(
        &self,
        index: usize,
        profile: &str,
        ctx: &ActionContext,
    ) -> anyhow::Result<()> {
        let attached = &self.attachments[index];
        // What it's passed is resolved once, so `dispose` gets the same
        // instances, even as their owner lets go of them.
        let slots = match attached.spec.profiles.get(profile).map(|p| &p.backing) {
            Some(Backing::Patch(binding)) => Some(attached.slots(binding, ctx)?),
            _ => None,
        };
        let lifecycle = Arc::new(Lifecycle {
            attached: attached.clone(),
            profile: profile.to_owned(),
            slots,
        });
        lifecycle.call(self, READY, ctx).await.map_err(|error| {
            anyhow::anyhow!(
                "instance `{}` isn't ready: `{}/{profile}`: {error:#}",
                self.spec.name,
                attached.spec.world
            )
        })?;
        self.readied
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(lifecycle);
        Ok(())
    }

    fn tear_down_later(self: Arc<Self>) {
        // Attachments reach the instance until they're gone.
        let core = self.core.upgrade();
        spawn_disposal(self.id, async move {
            self.tear_down().await;
            drop(core);
        });
    }

    /// Undoes [`Core::mint`], in reverse: runs each lifecycle's `dispose`,
    /// disposes the attachments, then the substrate. A failure is logged,
    /// and the rest goes on.
    async fn tear_down(&self) {
        let Some(live) = self.live.lock().unwrap_or_else(|p| p.into_inner()).take() else {
            return;
        };
        let under = self.origin.enter(&self.minting);
        let readied = std::mem::take(&mut *self.readied.lock().unwrap_or_else(|p| p.into_inner()));
        for lifecycle in readied.into_iter().rev() {
            if let Err(error) = lifecycle.call(self, DISPOSE, &under.ctx).await {
                tracing::warn!(
                    id = %self.id,
                    instance = %self.spec.name,
                    "`{}/{}`'s `dispose` failed: {error:#}",
                    lifecycle.attached.spec.world,
                    lifecycle.profile
                );
            }
        }
        for attached in self.attachments.iter().rev() {
            if let Some(minted) = attached.ready.get() {
                Box::pin(minted.tear_down()).await;
            }
        }
        if let Some(export) = &self.export {
            let closing = export.close();
            if tokio::time::timeout(DETACH, closing).await.is_err() {
                tracing::warn!(
                    id = %self.id,
                    instance = %self.spec.name,
                    "a module's instances are still being disposed"
                );
            }
        }
        if let (Some(made), Some(placement)) = (&self.factory, &self.spec.placement) {
            made.dispose(self.id, placement, &under.ctx).await;
        }
        if let Some((keeper, within)) = self.kept() {
            keeper.disposed(within, self.id).await;
        }
        drop(live);
    }
}

// MARK: Lifecycles

/// The interface whose tools the `Lifecycle` role's patches have as hooks.
pub const LIFECYCLE: &str = "Lifecycle";
pub(crate) const READY: &str = "ready";
pub(crate) const DISPOSE: &str = "dispose";

/// A profile filling the lifecycle role: its patch's `ready` decorates each
/// instance of the world it's attached to, and its `dispose` undoes that.
struct Lifecycle {
    attached: Arc<Core>,
    profile: String,
    /// What its patch is passed; a module's binds its own.
    slots: Option<Slots>,
}

impl Lifecycle {
    /// Calls `hook` for `parent`, inside the middleware selecting it. An
    /// `error` terminal fails it.
    async fn call(
        self: &Arc<Self>,
        parent: &Minted,
        hook: &'static str,
        ctx: &ActionContext,
    ) -> anyhow::Result<()> {
        let arguments = json!({"instance": parent.id});
        let call = Arc::new(LifecycleCall {
            lifecycle: self.clone(),
            hook,
            arguments: arguments.clone(),
        });
        let site = parent.spec.site(parent.id, &self.profile, LIFECYCLE, hook);
        parent
            .minting
            .call_site(ctx, &site, call, arguments)
            .await?;
        Ok(())
    }
}

/// A call to a lifecycle, as a tool middleware wraps. Like a
/// [`FactoryCall`], it's made with its own arguments.
struct LifecycleCall {
    lifecycle: Arc<Lifecycle>,
    hook: &'static str,
    arguments: Value,
}

#[async_trait]
impl ToolImpl for LifecycleCall {
    async fn invoke(&self, ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        let Lifecycle {
            attached,
            profile,
            slots,
        } = &*self.lifecycle;
        let spec = &attached.spec.profiles.get(profile).ok_or_else(|| {
            anyhow::anyhow!("world `{}` has no profile `{profile}`", attached.spec.world)
        })?;
        // A hook takes the parameters it declares.
        let arguments = self.arguments.clone();
        let arguments = match spec.linked.spec().interface.tool(self.hook) {
            Some(tool) => fit(&tool.parameters.schema, arguments),
            None => arguments,
        };
        let result = match (&spec.backing, slots) {
            (Backing::Patch(binding), Some(slots)) => {
                attached
                    .call_patch(&binding.patch, slots.clone(), self.hook, ctx, arguments)
                    .await?
            }
            _ => Box::pin(attached.call(Stage::Ready, profile, self.hook, ctx, arguments)).await?,
        };
        if result["terminal"] == json!(crate::call::ERROR) {
            let output = &result["output"];
            anyhow::bail!(
                "{}",
                output["error"]
                    .as_str()
                    .map_or_else(|| output.to_string(), str::to_owned)
            );
        }
        Ok(result)
    }
}

// MARK: Resolving

/// A tool of an instance a patch declares, or a script's world names, as
/// linked with the image: calls the tool of the instance the calling frame
/// holds.
pub(crate) struct Resolve {
    pub(crate) instance: String,
    pub(crate) profile: String,
    pub(crate) tool: String,
    pub(crate) agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for Resolve {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        // Held through the call: an owner may let go of it meanwhile.
        let handle = self.agents.mint(ctx.root, &self.instance)?;
        handle
            .core()?
            .call(handle.stage(), &self.profile, &self.tool, ctx, arguments)
            .await
    }
}

/// A tool of one instance, whichever frame calls it.
struct Pinned {
    core: Weak<Core>,
    stage: Stage,
    profile: String,
    tool: String,
}

#[async_trait]
impl ToolImpl for Pinned {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        self.core
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the instance is disposed"))?
            .call(self.stage, &self.profile, &self.tool, ctx, arguments)
            .await
    }
}

/// A tool of the instance passed as a patch's `slot`, as its type declares
/// it: calls it on whatever instance the calling frame was passed.
pub(crate) struct SlotTool {
    pub(crate) slot: String,
    pub(crate) profile: String,
    pub(crate) tool: String,
    pub(crate) caller: Caller,
    pub(crate) agents: Arc<Agents>,
}

impl SlotTool {
    /// Returns the instance the calling frame was passed, to hold while
    /// it's called, and its profile.
    fn passed(&self, ctx: &ActionContext) -> anyhow::Result<(Handle, Linked)> {
        let handle = self.agents.slot(ctx.root, &self.slot)?;
        let linked = handle.pinned()?.profiles.shift_remove(&self.profile);
        let linked = linked.ok_or_else(|| {
            anyhow::anyhow!(
                "the instance passed as `{}` has no profile `{}`",
                self.slot,
                self.profile
            )
        })?;
        Ok((handle, linked))
    }
}

#[async_trait]
impl ToolImpl for SlotTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let (_held, linked) = self.passed(ctx)?;
        let implementation = linked.tool_for(&self.tool, self.caller).ok_or_else(|| {
            anyhow::anyhow!(
                "the instance passed as `{}` has no tool `{}/{}`",
                self.slot,
                self.profile,
                self.tool
            )
        })?;
        implementation.invoke(ctx, arguments).await
    }

    async fn attach(&self, ctx: &ActionContext) -> anyhow::Result<()> {
        // Calling one that isn't there fails, which its caller may handle.
        if self
            .agents
            .slot(ctx.root, &self.slot)?
            .lacks(&self.profile)?
        {
            return Ok(());
        }
        let (_held, linked) = self.passed(ctx)?;
        if let Some(attachment) = linked.attachment() {
            attachment.attach(&attach::Scope::of(ctx)).await?;
        }
        Ok(())
    }
}

impl Agents {
    /// Returns instance `instance` as the frame of `root` holds it: its
    /// patch entry's, its export instance's, or the one passed in to that.
    pub(crate) fn mint(&self, root: RecordId, instance: &str) -> anyhow::Result<Handle> {
        let spec = self
            .minting()?
            .instances
            .get(instance)
            .ok_or_else(|| anyhow::anyhow!("the image has no instance `{instance}`"))?;
        let frame = self.frame(root);
        match (&spec.owner, &frame.locals) {
            (InstanceOwner::Patch { .. }, Some(locals)) => Ok(locals.get(instance)?.into()),
            (InstanceOwner::Patch { patch }, None) => anyhow::bail!(
                "instance `{instance}` is patch `{patch}`'s, and this call isn't in an entry into it"
            ),
            _ => self.instance_of(frame.home(self).as_ref(), instance),
        }
    }

    /// Returns instance `instance`, which the image declares, as `home`
    /// holds it.
    pub(crate) fn instance_of(
        &self,
        home: Option<&Arc<ExportInstance>>,
        instance: &str,
    ) -> anyhow::Result<Handle> {
        home.ok_or_else(|| {
            anyhow::anyhow!(
                "the call needs instance `{instance}`, but isn't running in an instance of the \
                 image, which would hold it"
            )
        })?
        .instance(instance)
    }

    /// Returns the instance the patch running in the frame of `root` was
    /// passed as `slot`.
    pub(crate) fn slot(&self, root: RecordId, slot: &str) -> anyhow::Result<Handle> {
        self.frame(root)
            .slots
            .get(slot)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("the patch wasn't passed an instance as `{slot}`"))
    }

    /// Returns the instance the patch running in the frame of `root` calls
    /// `name`: one it was passed, its own, or one the image declares.
    pub(crate) fn named(&self, root: RecordId, name: &str) -> anyhow::Result<Handle> {
        match self.slot(root, name) {
            Ok(handle) => Ok(handle),
            Err(_) => self.mint(root, name),
        }
    }
}
