//! Minting instances of worlds.
//!
//! Where an instance is declared says who owns it: a patch's are minted per
//! entry into the patch, the image's per instance of its exported world,
//! and an `input` is passed in by whoever instantiates the image. Each is
//! minted on first use, by its world's factory if the runner gives it one,
//! and disposed when its owner ends. Without a factory an instance is the
//! runner's host: its tools are the ones linked with the image.
//!
//! A factory's calls go through the runner's middleware that selects
//! `caller="factory"`, as tools of profile `factory` of the instance
//! (`<instance>/factory/<tool>`), in the frame whose call minted it: an
//! intercept can refuse `request` or `ready`, so nothing is minted, but not
//! `dispose`, which the factory is asked for even if the intercept doesn't
//! continue it.
//!
//! Tools resolve their instance when they're called, through the calling
//! frame (see [`crate::tools::patch::Frame`]): linking wraps each instance
//! tool in [`Resolve`], which finds the minted instance and calls its
//! implementation of the tool.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::schema::Kind;
use ivcore::{ActionContext, InstanceId, NodeId, RecordId, Schema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};

use crate::Services;
use crate::attach::{Remote, Scope};
use crate::export::{ExportInstance, ExportWorld};
use crate::image::InstanceOwner;
use crate::interface::{Factory, Linked, ProfileSpec, Provided, Request};
use crate::link::{LinkedWorld, Registry};
use crate::mcp::{Auth, McpServer, Transport};
use crate::middleware::{Caller, Layer, Site, Stack};
use crate::tools::patch::Agents;
use crate::world::ToolImpl;

// MARK: Factories

/// Makes instances of a world: the prelude's `factory` interface.
#[async_trait]
pub trait InstanceFactory: Send + Sync {
    /// Says what it is, for messages.
    fn describe(&self) -> String;

    /// Starts making instance `instance` of `world`, returning a handle the
    /// harness passes back.
    async fn request(&self, instance: InstanceId, world: &str) -> anyhow::Result<Value>;

    /// Waits until the instance can be reached, returning how to reach each
    /// profile, by profile name or `*` for every one: `{url}` or `{command}`
    /// for an MCP server, or `{config}` to run the profile's built-in
    /// implementation on the host with that config.
    async fn ready(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<Value>;

    /// Releases the instance. Disposing twice is harmless.
    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()>;
}

/// A runner's factory for a world, and how many instances it may hold at
/// once.
#[derive(Clone)]
pub struct FactoryBinding {
    pub factory: Arc<dyn InstanceFactory>,
    /// Holds a permit per live instance, for a world with `max`.
    pub limit: Option<Arc<Semaphore>>,
}

impl FactoryBinding {
    pub fn new(factory: Arc<dyn InstanceFactory>, max: Option<usize>) -> Self {
        Self {
            factory,
            limit: max.map(|max| Arc::new(Semaphore::new(max))),
        }
    }
}

impl std::fmt::Debug for FactoryBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FactoryBinding")
            .field("factory", &self.factory.describe())
            .field(
                "max",
                &self.limit.as_ref().map(|limit| limit.available_permits()),
            )
            .finish()
    }
}

/// A factory an MCP server implements.
pub struct RemoteFactory {
    pub remote: Arc<dyn Remote>,
}

impl RemoteFactory {
    async fn call(&self, tool: &str, arguments: Value) -> anyhow::Result<Value> {
        let connection = self.remote.connect(&Scope::Runner).await?;
        connection.call(tool, arguments).await
    }
}

#[async_trait]
impl InstanceFactory for RemoteFactory {
    fn describe(&self) -> String {
        self.remote.describe()
    }

    async fn request(&self, instance: InstanceId, world: &str) -> anyhow::Result<Value> {
        let result = self
            .call("request", json!({"instance": instance, "world": world}))
            .await?;
        Ok(result.get("handle").cloned().unwrap_or(Value::Null))
    }

    async fn ready(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<Value> {
        let result = self
            .call("ready", json!({"instance": instance, "handle": handle}))
            .await?;
        Ok(result.get("servers").cloned().unwrap_or(Value::Null))
    }

    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        self.call("dispose", json!({"instance": instance, "handle": handle}))
            .await?;
        Ok(())
    }
}

/// The built-in factory: each instance is a directory on the host, a copy
/// of `seed` (or empty), under `dir`, and its profiles run on the host with
/// `root` there.
pub struct LocalFactory {
    pub seed: Option<PathBuf>,
    /// Where instances' directories go.
    pub dir: PathBuf,
}

impl LocalFactory {
    fn path(&self, instance: InstanceId) -> PathBuf {
        self.dir.join(instance.to_string())
    }
}

#[async_trait]
impl InstanceFactory for LocalFactory {
    fn describe(&self) -> String {
        match &self.seed {
            Some(seed) => format!("local copies of {}", seed.display()),
            None => "local directories".to_owned(),
        }
    }

    async fn request(&self, instance: InstanceId, _world: &str) -> anyhow::Result<Value> {
        let path = self.path(instance);
        let seed = self.seed.clone();
        let target = path.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match seed {
                Some(seed) => copy(&seed, &target),
                None => Ok(std::fs::create_dir(&target)?),
            }
        })
        .await??;
        Ok(json!({"dir": path}))
    }

    async fn ready(&self, _instance: InstanceId, handle: &Value) -> anyhow::Result<Value> {
        Ok(json!({"*": {"config": {"root": handle["dir"]}}}))
    }

    async fn dispose(&self, instance: InstanceId, _handle: &Value) -> anyhow::Result<()> {
        let path = self.path(instance);
        tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
        .await??;
        Ok(())
    }
}

/// Copies directory `from` to `to`: a clone where the filesystem makes one
/// (APFS), else file by file.
fn copy(from: &std::path::Path, to: &std::path::Path) -> anyhow::Result<()> {
    if cfg!(target_os = "macos") {
        let status = std::process::Command::new("cp")
            .arg("-Rc")
            .arg(from)
            .arg(to)
            .status()?;
        anyhow::ensure!(status.success(), "copying {} failed", from.display());
        return Ok(());
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

// MARK: Minting

/// What a runtime mints its instances from: each instance's world, owner,
/// and profiles as linked, and its world's factory.
pub(crate) struct Minting {
    pub(crate) instances: IndexMap<String, MintSpec>,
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

    /// Makes `call` to instance `instance`'s factory, for `ctx`, inside the
    /// middleware selecting it.
    async fn call_factory(
        &self,
        ctx: &ActionContext,
        instance: &str,
        call: &Arc<FactoryCall>,
    ) -> anyhow::Result<Value> {
        let implementation: Arc<dyn ToolImpl> = call.clone();
        let implementation = match self.agents() {
            Ok(agents) => {
                let site = Site {
                    world: self.instances[instance].world.clone(),
                    instance: instance.to_owned(),
                    profile: FACTORY.to_owned(),
                    interface: FACTORY.to_owned(),
                    tool: call.tool.name().to_owned(),
                    minted: Some(call.id),
                };
                Stack::new(&self.layers, &agents).wrap(
                    &site,
                    Caller::Factory,
                    implementation,
                    &Schema::any(),
                )
            }
            Err(_) => implementation,
        };
        implementation.invoke(ctx, call.arguments()).await
    }
}

/// The profile and interface a factory's calls have, to middleware.
const FACTORY: &str = "factory";

#[derive(Clone, Copy)]
enum FactoryTool {
    Request,
    Ready,
    Dispose,
}

impl FactoryTool {
    fn name(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Ready => "ready",
            Self::Dispose => "dispose",
        }
    }
}

/// A call to a factory, as a tool middleware wraps: `request {instance,
/// world}` → `{handle}`, `ready {instance, handle}` → `{servers}`, `dispose
/// {instance, handle}` → `{}`. It's made with its own arguments, whatever
/// an intercept continues it with.
struct FactoryCall {
    factory: Arc<dyn InstanceFactory>,
    tool: FactoryTool,
    id: InstanceId,
    world: String,
    handle: Value,
    /// Whether the factory was called: a `dispose` an intercept didn't
    /// continue is made anyway.
    reached: AtomicBool,
}

impl FactoryCall {
    fn new(
        factory: &Arc<dyn InstanceFactory>,
        tool: FactoryTool,
        id: InstanceId,
        world: &str,
        handle: Value,
    ) -> Arc<Self> {
        Arc::new(Self {
            factory: factory.clone(),
            tool,
            id,
            world: world.to_owned(),
            handle,
            reached: AtomicBool::new(false),
        })
    }

    fn arguments(&self) -> Value {
        match self.tool {
            FactoryTool::Request => json!({"instance": self.id, "world": self.world}),
            _ => json!({"instance": self.id, "handle": self.handle}),
        }
    }

    async fn call(&self) -> anyhow::Result<Value> {
        self.reached.store(true, Ordering::SeqCst);
        let (factory, id) = (&self.factory, self.id);
        Ok(match self.tool {
            FactoryTool::Request => json!({"handle": factory.request(id, &self.world).await?}),
            FactoryTool::Ready => json!({"servers": factory.ready(id, &self.handle).await?}),
            FactoryTool::Dispose => {
                factory.dispose(id, &self.handle).await?;
                json!({})
            }
        })
    }
}

#[async_trait]
impl ToolImpl for FactoryCall {
    async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        self.call().await
    }
}

pub(crate) struct MintSpec {
    pub(crate) world: String,
    pub(crate) owner: InstanceOwner,
    pub(crate) factory: Option<FactoryBinding>,
    /// The instance's profiles, linked on the host and configured by the
    /// runner, before any resolving or middleware.
    pub(crate) profiles: LinkedWorld,
    /// For an instance of an imported module's world: the module.
    pub(crate) module: Option<ModuleSpec>,
}

/// An imported module, and what an instance of it is passed.
pub(crate) struct ModuleSpec {
    pub(crate) world: Arc<ExportWorld>,
    /// The instance passed as each of the module's inputs, by input.
    pub(crate) inputs: IndexMap<String, String>,
}

/// The instances one owner holds, minted on first use.
pub struct Mints {
    minting: Arc<Minting>,
    cells: Mutex<IndexMap<String, Arc<Mint>>>,
}

impl Mints {
    pub(crate) fn new(minting: Arc<Minting>) -> Arc<Self> {
        Arc::new(Self {
            minting,
            cells: Mutex::default(),
        })
    }

    /// Returns instance `name`, unminted until first used.
    pub(crate) fn get(&self, name: &str) -> anyhow::Result<Arc<Mint>> {
        let mut cells = self.cells.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mint) = cells.get(name) {
            return Ok(mint.clone());
        }
        let mint = Mint::new(&self.minting, name)?;
        cells.insert(name.to_owned(), mint.clone());
        Ok(mint)
    }
}

/// An instance, minted when first used.
pub struct Mint {
    minting: Arc<Minting>,
    name: String,
    /// Assigned when it's declared, so middleware can name it before it's
    /// minted.
    id: InstanceId,
    cell: OnceCell<Arc<Minted>>,
    /// Its tools inside its runtime's middleware, for a module it's passed
    /// to: [`Mint::pinned`].
    pinned: std::sync::OnceLock<LinkedWorld>,
}

impl std::fmt::Debug for Mint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mint")
            .field("name", &self.name)
            .field("id", &self.id)
            .field("minted", &self.cell.initialized())
            .finish()
    }
}

impl Mint {
    pub(crate) fn new(minting: &Arc<Minting>, name: &str) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(
            minting.instances.contains_key(name),
            "the image has no instance `{name}`"
        );
        Ok(Arc::new(Self {
            minting: minting.clone(),
            name: name.to_owned(),
            id: InstanceId::generate(),
            cell: OnceCell::new(),
            pinned: std::sync::OnceLock::new(),
        }))
    }

    /// The instance's name in the image.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The world it instantiates.
    pub fn world(&self) -> &str {
        &self.spec().world
    }

    /// Its id, which the factory is asked to make it as.
    pub fn id(&self) -> InstanceId {
        self.id
    }

    /// Whether it's minted yet.
    pub fn is_minted(&self) -> bool {
        self.cell.initialized()
    }

    /// Its tools, each inside the middleware of the runtime it belongs to
    /// and calling this instance, whichever frame calls it: how a module
    /// calls an instance it was passed, so the importer's middleware covers
    /// what the module does with it.
    pub(crate) fn pinned(self: &Arc<Self>) -> anyhow::Result<&LinkedWorld> {
        if let Some(pinned) = self.pinned.get() {
            return Ok(pinned);
        }
        let agents = self.minting.agents()?;
        let stack = Stack::new(&self.minting.layers, &agents);
        let spec = self.spec();
        let mut profiles = IndexMap::new();
        for (name, linked) in &spec.profiles.profiles {
            let mut linked = linked.clone();
            let mint = Arc::downgrade(self);
            linked.resolve_with(|tool, _, host| {
                Arc::new(Pinned {
                    mint: mint.clone(),
                    profile: name.clone(),
                    tool: tool.to_owned(),
                    host,
                })
            });
            linked.wrap_pinned(&stack, &spec.world, &self.name, Some(self.id));
            profiles.insert(name.clone(), linked);
        }
        Ok(self.pinned.get_or_init(|| LinkedWorld { profiles }))
    }

    fn spec(&self) -> &MintSpec {
        &self.minting.instances[&self.name]
    }

    /// Returns the minted instance, minting it if it isn't yet, for the
    /// call `ctx`.
    pub(crate) async fn minted(&self, ctx: &ActionContext) -> anyhow::Result<Arc<Minted>> {
        self.cell
            .get_or_try_init(|| async { self.mint(ctx).await.map(Arc::new) })
            .await
            .cloned()
    }

    async fn mint(&self, ctx: &ActionContext) -> anyhow::Result<Minted> {
        let spec = self.spec();
        let agents = &self.minting.agents()?;
        let id = self.id;
        if let Some(module) = &spec.module {
            // Its inputs are the instances the calling frame holds.
            let mut inputs = IndexMap::new();
            for (input, instance) in &module.inputs {
                inputs.insert(input.clone(), agents.mint(ctx.root, instance)?);
            }
            let export = module.world.instantiate_passing(id, &ctx.harness, inputs);
            tracing::debug!(instance = %self.name, id = %export.id(), "instantiated a module");
            return Ok(Minted {
                id: export.id(),
                handle: Value::Null,
                factory: None,
                profiles: IndexMap::new(),
                export: Some(export),
                _permit: None,
            });
        }
        let Some(binding) = &spec.factory else {
            tracing::debug!(instance = %self.name, %id, "minted on the host");
            return Ok(Minted {
                id,
                handle: Value::Null,
                factory: None,
                profiles: IndexMap::new(),
                export: None,
                _permit: None,
            });
        };
        let permit = match &binding.limit {
            Some(limit) => Some(limit.clone().acquire_owned().await?),
            None => None,
        };
        let factory = &binding.factory;
        let request = FactoryCall::new(factory, FactoryTool::Request, id, &spec.world, Value::Null);
        let handle = self
            .minting
            .call_factory(ctx, &self.name, &request)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "{} couldn't make instance `{}`: {error:#}",
                    factory.describe(),
                    self.name
                )
            })?
            .get("handle")
            .cloned()
            .unwrap_or(Value::Null);
        // Disposed if anything below fails.
        let mut minted = Minted {
            id,
            handle,
            factory: Some(Made {
                factory: factory.clone(),
                minting: self.minting.clone(),
                name: self.name.clone(),
                ctx: ctx.clone(),
            }),
            profiles: IndexMap::new(),
            export: None,
            _permit: permit,
        };
        let ready = FactoryCall::new(
            factory,
            FactoryTool::Ready,
            id,
            &spec.world,
            minted.handle.clone(),
        );
        let servers = self
            .minting
            .call_factory(ctx, &self.name, &ready)
            .await?
            .get("servers")
            .cloned()
            .unwrap_or(Value::Null);
        for (name, linked) in &spec.profiles.profiles {
            let server = servers.get(name.as_str()).or_else(|| servers.get("*"));
            let Some(server) = server else {
                anyhow::bail!(
                    "{} made instance `{}` without saying how to reach profile `{name}`",
                    factory.describe(),
                    self.name
                );
            };
            let relinked = self
                .relink(linked.spec(), server, agents)
                .map_err(|error| {
                    anyhow::anyhow!("instance `{}` profile `{name}`: {error:#}", self.name)
                })?;
            minted.profiles.insert(name.clone(), relinked);
        }
        tracing::debug!(instance = %self.name, %id, "minted by {}", factory.describe());
        Ok(minted)
    }

    /// Links `spec` to what `server` says reaches it.
    fn relink(
        &self,
        spec: &ProfileSpec,
        server: &Value,
        agents: &Arc<Agents>,
    ) -> anyhow::Result<Linked> {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case", deny_unknown_fields)]
        enum Server {
            Url(String),
            Command(Vec<String>),
            Config(serde_json::Map<String, Value>),
        }
        let server: Server = serde_json::from_value(server.clone()).map_err(|error| {
            anyhow::anyhow!("a server is `{{url}}`, `{{command}}` or `{{config}}` ({error})")
        })?;
        let minting = &self.minting;
        let transport = match server {
            Server::Config(config) => {
                let mut spec = spec.clone();
                let mut merged = spec.config.as_object().cloned().unwrap_or_default();
                // `*` reaches every profile, so its keys apply where the
                // interface takes them.
                let takes = |key: &str| match spec.interface.config.as_ref().map(|c| &c.kind) {
                    Some(Kind::Object(object)) => object.properties.contains_key(key),
                    _ => false,
                };
                for (key, value) in config {
                    if takes(&key) {
                        merged.insert(key, value);
                    }
                }
                spec.config = Value::Object(merged);
                return Ok(minting.registry.link_world_profile(
                    &spec,
                    &minting.root,
                    agents,
                    &minting.services,
                )?);
            }
            Server::Url(url) => Transport::Http {
                url,
                auth: Auth::None,
            },
            Server::Command(mut command) => {
                anyhow::ensure!(!command.is_empty(), "`command` is empty");
                Transport::Stdio {
                    command: command.remove(0),
                    args: command,
                    env: IndexMap::new(),
                    dir: minting.root.clone(),
                }
            }
        };
        Ok(Linked::remote(Arc::new(McpServer::new(transport)), spec)?)
    }
}

/// A minted instance: its profiles, when a factory made it; without one,
/// the host's are its own.
pub(crate) struct Minted {
    pub(crate) id: InstanceId,
    handle: Value,
    factory: Option<Made>,
    profiles: IndexMap<String, Linked>,
    /// An instance of an imported module.
    export: Option<Arc<ExportInstance>>,
    _permit: Option<OwnedSemaphorePermit>,
}

/// What made an instance: its factory, and the call that minted it, which
/// middleware sees its disposal as.
struct Made {
    factory: Arc<dyn InstanceFactory>,
    minting: Arc<Minting>,
    name: String,
    ctx: ActionContext,
}

impl Drop for Minted {
    fn drop(&mut self) {
        if let Some(export) = self.export.take() {
            export.dispose();
        }
        let Some(made) = self.factory.take() else {
            return;
        };
        let (id, handle) = (self.id, std::mem::take(&mut self.handle));
        // Its permit is held until it's disposed.
        let permit = self._permit.take();
        let dispose = async move {
            let world = &made.minting.instances[&made.name].world;
            let call = FactoryCall::new(&made.factory, FactoryTool::Dispose, id, world, handle);
            let mut result = made
                .minting
                .call_factory(&made.ctx, &made.name, &call)
                .await;
            if !call.reached.load(Ordering::SeqCst) {
                // An intercept may watch a disposal, not stop it.
                if let Err(error) = &result {
                    tracing::warn!(%id, "middleware refused disposing an instance: {error:#}");
                }
                result = call.call().await;
            }
            match result {
                Ok(_) => tracing::debug!(%id, "disposed"),
                Err(error) => tracing::warn!(%id, "disposing an instance failed: {error:#}"),
            }
            drop(permit);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(dispose);
            }
            Err(_) => tracing::warn!(%id, "no runtime to dispose an instance on"),
        }
    }
}

// MARK: Resolving

/// A tool of an instance, as linked with the image: calls the tool of the
/// instance the calling frame holds.
pub(crate) struct Resolve {
    pub(crate) instance: String,
    pub(crate) profile: String,
    pub(crate) tool: String,
    /// Who it's linked for: an instance passed in from another runtime is
    /// called through that runtime's middleware for the same caller.
    pub(crate) caller: Caller,
    /// The host's implementation, for an instance without a factory.
    pub(crate) host: Arc<dyn ToolImpl>,
    pub(crate) agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for Resolve {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let mint = self.agents.mint(ctx.root, &self.instance)?;
        if !Arc::ptr_eq(&mint.minting, self.agents.minting()?) {
            // Passed in by an importer: its middleware covers the call.
            let pinned = mint.pinned()?;
            let implementation = pinned
                .profiles
                .get(&self.profile)
                .and_then(|linked| linked.tool_for(&self.tool, self.caller))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "instance `{}` profile `{}` has no tool `{}`",
                        self.instance,
                        self.profile,
                        self.tool
                    )
                })?
                .clone();
            return implementation.invoke(ctx, arguments).await;
        }
        let minted = mint.minted(ctx).await?;
        call_minted(
            &minted,
            &self.profile,
            &self.tool,
            &self.host,
            ctx,
            arguments,
        )
        .await
    }
}

/// A tool of one instance, called from another runtime.
struct Pinned {
    mint: Weak<Mint>,
    profile: String,
    tool: String,
    host: Arc<dyn ToolImpl>,
}

#[async_trait]
impl ToolImpl for Pinned {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let mint = self
            .mint
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the instance is disposed"))?;
        let minted = mint.minted(ctx).await?;
        call_minted(
            &minted,
            &self.profile,
            &self.tool,
            &self.host,
            ctx,
            arguments,
        )
        .await
    }
}

/// Calls `tool` of `profile` of a minted instance: the factory's, or
/// without one, the host's.
async fn call_minted(
    minted: &Minted,
    profile: &str,
    tool: &str,
    host: &Arc<dyn ToolImpl>,
    ctx: &ActionContext,
    arguments: Value,
) -> anyhow::Result<Value> {
    let Some(linked) = minted.profiles.get(profile) else {
        return host.invoke(ctx, arguments).await;
    };
    if let Some(attachment) = linked.attachment() {
        attachment.attach(&Scope::Runner).await?;
    }
    let (_, implementation) = linked
        .tool(tool)
        .ok_or_else(|| anyhow::anyhow!("instance profile `{profile}` has no tool `{tool}`"))?;
    implementation.invoke(ctx, arguments).await
}

impl Agents {
    /// Returns instance `instance` as the frame of `root` holds it: its
    /// patch entry's, its export instance's, or the one passed in to that;
    /// outside an export instance, the runtime's own.
    pub(crate) fn mint(&self, root: RecordId, instance: &str) -> anyhow::Result<Arc<Mint>> {
        let minting = self.minting()?;
        let spec = minting
            .instances
            .get(instance)
            .ok_or_else(|| anyhow::anyhow!("the image has no instance `{instance}`"))?;
        let frame = self.frame(root);
        let held = match &spec.owner {
            InstanceOwner::Patch { .. } => frame.locals.map(|locals| locals.get(instance)),
            InstanceOwner::Export => frame
                .export
                .map(|export| export.mints().and_then(|mints| mints.get(instance))),
            InstanceOwner::Input => frame.export.map(|export| export.input(instance)),
        };
        match held {
            Some(mint) => mint,
            None => self.detached()?.get(instance),
        }
    }
}

/// Implements a profile of an instance of an imported module's world: each
/// tool calls the hook it's named after, of the profile's patch, in the
/// module instance the calling frame holds.
pub(crate) struct ModuleFactory {
    pub(crate) instance: String,
    pub(crate) profile: String,
    pub(crate) module: Arc<ExportWorld>,
    pub(crate) agents: Arc<Agents>,
}

impl Factory for ModuleFactory {
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
        let patch =
            self.module.profiles().get(&self.profile).ok_or_else(|| {
                anyhow::anyhow!("the module exports no profile `{}`", self.profile)
            })?;
        Ok(request
            .tools
            .iter()
            .filter_map(|tool| {
                let hook = NodeId::from(*tool);
                let parameters = patch.hook(&hook)?.clone();
                Some(Provided {
                    name: (*tool).to_owned(),
                    parameters,
                    returns: crate::agent::returns(),
                    implementation: Arc::new(ModuleTool {
                        instance: self.instance.clone(),
                        profile: self.profile.clone(),
                        hook,
                        agents: self.agents.clone(),
                    }),
                })
            })
            .collect())
    }
}

struct ModuleTool {
    instance: String,
    profile: String,
    hook: NodeId,
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for ModuleTool {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let mint = self.agents.mint(ctx.root, &self.instance)?;
        let minted = mint.minted(ctx).await?;
        let export = minted.export.clone().ok_or_else(|| {
            anyhow::anyhow!("instance `{}` isn't an instance of a module", self.instance)
        })?;
        let depth = self.agents.frame(ctx.root).depth;
        export
            .call_nested(ctx, &self.profile, self.hook.clone(), arguments, depth)
            .await
    }
}
