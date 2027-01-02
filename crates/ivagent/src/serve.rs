//! Serving the built-in tools of a machine over MCP, as a factory: from the
//! machine the harness runs on, or from inside an instance another factory
//! made.
//!
//! Each request for an instance says which profile it's for in its `_meta`
//! (see [`Route`]), with the profile's binding and config, so one server
//! implements every profile of every world. One without is for the factory
//! itself: `request`, `ready` and `dispose`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{ActionContext, Authority, HarnessHandle, RecordId};
use serde_json::{Map, Value, json};

use crate::attach::Route;
use crate::interface::{Interface, Linked, ProfileSpec};
use crate::link::Registry;
use crate::mcp::server::{Handler, meta, tool_result};
use crate::mint::{DISPOSE, FACTORY, FACTORY_INTERFACE, REQUEST};
use crate::text::ProviderPath;
use crate::world::ToolImpl;

/// Implements the prelude's interfaces that need a machine, over a directory
/// of this one, and `Factory`, whose instances are all that directory, or each
/// a copy of one.
///
/// Whoever reaches it can run anything: `Shell` is one of them. An
/// instance's walls are what confines it, not this.
pub struct Workspace {
    interfaces: IndexMap<String, Arc<Interface>>,
    factory: ProfileSpec,
    registry: Registry,
    root: PathBuf,
    copies: Option<Arc<Copies>>,
    harness: HarnessHandle,
}

/// A directory each instance gets a copy of.
#[derive(Clone, Debug)]
pub struct Copies {
    pub seed: PathBuf,
    /// Where the copies go, each named by its instance.
    pub dir: PathBuf,
}

impl Copies {
    /// Returns where the copy of `instance` is. It's an opaque string here,
    /// so one that would name a path elsewhere is refused.
    fn path(&self, instance: &str) -> anyhow::Result<PathBuf> {
        let opaque = |c: char| c.is_ascii_alphanumeric() || c == '-';
        anyhow::ensure!(
            !instance.is_empty() && instance.chars().all(opaque),
            "`{instance}` isn't an instance's id"
        );
        Ok(self.dir.join(instance))
    }

    async fn make(&self, instance: &str) -> anyhow::Result<()> {
        let path = self.path(instance)?;
        let Self { seed, dir } = self.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            copy(&seed, &path)
        })
        .await?
    }

    async fn remove(&self, instance: &str) -> anyhow::Result<()> {
        match tokio::fs::remove_dir_all(self.path(instance)?).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

/// Copies directory `from` to `to`: a clone where the filesystem makes one
/// (APFS), else file by file.
fn copy(from: &Path, to: &Path) -> anyhow::Result<()> {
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

impl Workspace {
    /// Serves `root`, taking the interfaces' definitions from `prelude`.
    pub fn new(prelude: &IndexMap<String, Arc<Interface>>, root: PathBuf) -> anyhow::Result<Self> {
        let registry = Registry::builtin();
        let factory = prelude
            .get(FACTORY_INTERFACE)
            .with_context(|| format!("the prelude has no `{FACTORY_INTERFACE}`"))?;
        Ok(Self {
            interfaces: prelude
                .iter()
                .filter(|(name, _)| registry.needs_machine(name))
                .map(|(name, interface)| (name.clone(), interface.clone()))
                .collect(),
            factory: ProfileSpec {
                name: FACTORY.to_owned(),
                interface: factory.clone(),
                binding: json!({}),
                config: json!({}),
                rename: None,
                optional: false,
            },
            registry,
            root,
            copies: None,
            harness: ivcore::spawn(None),
        })
    }

    /// Gives each instance a copy of a directory, rather than the root.
    #[must_use]
    pub fn copying(mut self, copies: Copies) -> Self {
        self.copies = Some(Arc::new(copies));
        self
    }

    /// Returns the directory of the instance a request with `meta` is for,
    /// which the relative paths in its profiles' config resolve against.
    fn root(&self, meta: &Map<String, Value>) -> anyhow::Result<PathBuf> {
        let Some(copies) = &self.copies else {
            return Ok(self.root.clone());
        };
        let instance = meta
            .get(Route::INSTANCE)
            .and_then(Value::as_str)
            .with_context(|| format!("the request's `_meta` has no `{}`", Route::INSTANCE))?;
        copies.path(instance)
    }

    /// Links the profile a request with `meta` is for: the factory's own, if it
    /// names no interface.
    fn profile(&self, mut meta: Map<String, Value>) -> anyhow::Result<Linked> {
        let Some(name) = meta.get(Route::INTERFACE).and_then(Value::as_str) else {
            return Ok(Linked::dispatch(&self.factory, |tool, _| {
                Arc::new(Manage {
                    tool: tool.to_owned(),
                    copies: self.copies.clone(),
                })
            }));
        };
        let root = self.root(&meta)?;
        let interface = self.interfaces.get(name).with_context(|| {
            let served: Vec<_> = self.interfaces.keys().map(String::as_str).collect();
            format!("it doesn't implement `{name}`, only {}", served.join(", "))
        })?;
        let profile = meta
            .get(Route::PROFILE)
            .and_then(Value::as_str)
            .unwrap_or(name)
            .to_owned();
        let mut settings = |key| {
            meta.remove(key)
                .filter(|value| !value.is_null())
                .unwrap_or_else(|| json!({}))
        };
        let spec = ProfileSpec {
            name: profile,
            interface: interface.clone(),
            binding: settings(Route::BINDING),
            config: settings(Route::CONFIG),
            rename: None,
            optional: false,
        };
        Ok(self.registry.link_profile(&spec, &root)?)
    }

    async fn invoke(&self, linked: &Linked, params: &Value) -> anyhow::Result<Value> {
        let name = params["name"].as_str().context("the call has no `name`")?;
        let (tool, implementation) = linked
            .tool(name)
            .with_context(|| format!("there's no tool `{name}`"))?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        tool.parameters.schema.validate(&arguments)?;
        let record = RecordId::generate();
        let ctx = ActionContext {
            record,
            root: record,
            session: None,
            authority: Authority::default(),
            harness: self.harness.clone(),
        };
        implementation.invoke(&ctx, arguments).await
    }
}

/// A tool of the factory: only copies are made, or disposed of.
struct Manage {
    tool: String,
    copies: Option<Arc<Copies>>,
}

#[async_trait]
impl ToolImpl for Manage {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let instance = arguments["instance"]
            .as_str()
            .context("`instance` must be a string")?;
        match (self.tool.as_str(), &self.copies) {
            (REQUEST, copies) => {
                let Some(copies) = copies else {
                    // The directory everything shares, so nothing was made.
                    return Ok(json!({"handle": null}));
                };
                copies.make(instance).await?;
                Ok(json!({"handle": {"copy": instance}}))
            }
            (DISPOSE, Some(copies)) => {
                copies.remove(instance).await?;
                Ok(json!({}))
            }
            _ => Ok(json!({})),
        }
    }
}

#[async_trait]
impl Handler for Workspace {
    fn name(&self) -> &str {
        "iv-workspace"
    }

    async fn list(&self, params: Value) -> anyhow::Result<Value> {
        let linked = self.profile(meta(&params))?;
        let specs = linked.spec().tools().iter();
        let tools = linked.instantiate(&ProviderPath::default())?.tools;
        let tools: Vec<_> = specs
            .zip(tools)
            .map(|(spec, tool)| {
                json!({
                    "name": spec.name,
                    "description": tool.definition.description,
                    "inputSchema": Value::from(tool.definition.parameters),
                    "outputSchema": Value::from(spec.returns.clone()),
                })
            })
            .collect();
        Ok(json!({"tools": tools}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        let linked = self.profile(meta(&params))?;
        Ok(tool_result(self.invoke(&linked, &params).await))
    }
}
