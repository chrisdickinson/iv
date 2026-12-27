//! Serving the built-in tools of a directory over MCP, from inside an
//! instance a factory made: the harness runs where the user is, and this
//! where the files are.
//!
//! Each request says which profile it's for in its `_meta` (see [`Route`]),
//! with the profile's binding, so one server implements every profile of
//! every world.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::{ActionContext, HarnessHandle, RecordId};
use serde_json::{Map, Value, json};

use crate::attach::Route;
use crate::interface::{Interface, Linked, ProfileSpec};
use crate::link::Registry;
use crate::mcp::server::{Handler, meta, tool_result};
use crate::text::ProviderPath;

/// The interfaces whose implementations need only a directory.
const SERVED: &[&str] = &["ReadFs", "WriteFs", "Command", "Shell", "Time"];

/// Implements the prelude's workspace interfaces over the directory `root`.
///
/// Whoever reaches it can run anything: `Shell` is one of them. An
/// instance's walls are what confines it, not this.
pub struct Workspace {
    interfaces: IndexMap<String, Arc<Interface>>,
    registry: Registry,
    root: PathBuf,
    harness: HarnessHandle,
}

impl Workspace {
    /// Serves `root`, taking the interfaces' definitions from `prelude`.
    pub fn new(prelude: &IndexMap<String, Arc<Interface>>, root: PathBuf) -> Self {
        Self {
            interfaces: prelude
                .iter()
                .filter(|(name, _)| SERVED.contains(&name.as_str()))
                .map(|(name, interface)| (name.clone(), interface.clone()))
                .collect(),
            registry: Registry::builtin(),
            root,
            harness: ivcore::spawn(None),
        }
    }

    /// Links the profile a request is for.
    fn profile(&self, params: &Value) -> anyhow::Result<Linked> {
        let mut meta = meta(params);
        let name = meta
            .get(Route::INTERFACE)
            .and_then(Value::as_str)
            .with_context(|| format!("the request's `_meta` has no `{}`", Route::INTERFACE))?;
        let interface = self.interfaces.get(name).with_context(|| {
            let served: Vec<_> = self.interfaces.keys().map(String::as_str).collect();
            format!("it doesn't implement `{name}`, only {}", served.join(", "))
        })?;
        let profile = meta
            .get(Route::PROFILE)
            .and_then(Value::as_str)
            .unwrap_or(name)
            .to_owned();
        let mut spec = ProfileSpec {
            name: profile,
            interface: interface.clone(),
            binding: meta
                .remove(Route::BINDING)
                .filter(|binding| !binding.is_null())
                .unwrap_or_else(|| json!({})),
            config: json!({}),
            rename: None,
        };
        spec.configure(Map::from_iter([("root".to_owned(), json!(self.root))]));
        Ok(self.registry.link_profile(&spec, &self.root)?)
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
            harness: self.harness.clone(),
        };
        implementation.invoke(&ctx, arguments).await
    }
}

#[async_trait]
impl Handler for Workspace {
    fn name(&self) -> &str {
        "iv-workspace"
    }

    async fn list(&self, params: Value) -> anyhow::Result<Value> {
        let linked = self.profile(&params)?;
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
        let linked = self.profile(&params)?;
        Ok(tool_result(self.invoke(&linked, &params).await))
    }
}
