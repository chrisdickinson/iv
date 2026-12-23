//! The `JavaScript` interface's implementation: `run_js` runs JavaScript a model
//! writes, as a [`SCRIPT`](crate::SCRIPT) node runs its source, with the
//! tools of the world its binding names as `iv:<instance>/<profile>` imports;
//! `list_modules` describes those imports, so a model can write against a
//! world it doesn't otherwise see.
//!
//! The script itself touches nothing: it runs in Wasm with no preopened
//! directories or Node APIs, and acts only through the tools it imports,
//! each running wherever its own profile does (its substrate).
//!
//! The source is compiled when it's called, so a new script costs a compile
//! (cached by source); calls it makes to tools go through the world's
//! middleware like any patch's.

use std::sync::Arc;

use async_trait::async_trait;
use ivagent::interface::Request;
use ivagent::tools::patch::Agents;
use ivagent::world::ToolImpl;
use ivagent::{Provided, ProviderPath, WorldContext};
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::Script;

/// The interface's name.
pub const JS_INTERFACE: &str = "JavaScript";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The world instance whose tools scripts may import.
    instance: String,
}

/// Implements `JavaScript`.
pub fn provide(request: &Request<'_>, runtime: WorldContext<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let run = Arc::new(RunJs {
        world: settings.instance,
        agents: runtime.agents.clone(),
    });
    let list = Arc::new(ListModules {
        world: run.world.clone(),
        agents: run.agents.clone(),
    });
    Ok(request
        .tools
        .iter()
        .filter_map(|&tool| {
            let (parameters, implementation): (Schema, Arc<dyn ToolImpl>) = match tool {
                "run_js" => (Schema::object([("source", Schema::string())]), run.clone()),
                "list_modules" => (Schema::object([]), list.clone()),
                _ => return None,
            };
            Some(Provided {
                name: tool.to_owned(),
                parameters,
                returns: Schema::any(),
                implementation,
            })
        })
        .collect())
}

/// `list_modules`: what a script may import, each profile of the world as
/// `iv:<instance>/<profile>` with its tools' descriptions and schemas, by
/// the names scripts import them as (before any renaming).
struct ListModules {
    world: String,
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for ListModules {
    async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        let world = self.agents.instance(&self.world)?;
        let mut modules = Vec::new();
        for (name, linked) in &world.profiles {
            let profile = linked.instantiate(&ProviderPath::default())?;
            let tools: Vec<Value> = linked
                .selected()
                .into_iter()
                .zip(&profile.tools)
                .map(|(name, tool)| {
                    let mut entry = json!({
                        "name": name,
                        "description": tool.definition.description,
                        "parameters": tool.definition.parameters,
                    });
                    if let Some((spec, _)) = linked.tool(name)
                        && spec.returns != Schema::any()
                    {
                        entry["returns"] = json!(spec.returns);
                    }
                    entry
                })
                .collect();
            let mut module = json!({
                "module": format!("iv:{}/{name}", self.world),
                "tools": tools,
            });
            if let Some(instructions) = profile.instructions {
                module["instructions"] = json!(instructions);
            }
            modules.push(module);
        }
        Ok(json!({"modules": modules}))
    }
}

struct RunJs {
    world: String,
    agents: Arc<Agents>,
}

#[async_trait]
impl ToolImpl for RunJs {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let source = module(
            arguments["source"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("`source` must be a string"))?,
        );
        let world = self.agents.instance(&self.world)?.clone();
        let name = self.world.clone();
        let agents = self.agents.clone();
        // Compiling runs the toolchain, which blocks for a while.
        let script = tokio::task::spawn_blocking(move || {
            Script::compile(
                &source,
                Some((&name, &world)),
                Schema::any(),
                Schema::any(),
                &agents,
            )
        })
        .await??;
        script
            .execute(ctx.clone(), &json!({}))
            .await
            .map_err(anyhow::Error::msg)
    }
}

/// Returns `source` as a module: as is if it has a default export, or else
/// as the body of an async default export, with its leading imports kept at
/// the top, so a model may write statements and `return` a result.
fn module(source: &str) -> String {
    if source.contains("export default") {
        return source.to_owned();
    }
    let mut imports = String::new();
    let mut rest = source.trim_start();
    while rest.starts_with("import ") || rest.starts_with("import{") {
        let end = rest.find(['\n', ';']).map_or(rest.len(), |at| at + 1);
        imports.push_str(rest[..end].trim_end());
        imports.push('\n');
        rest = rest[end..].trim_start();
    }
    format!("{imports}export default async () => {{\n{rest}\n}};\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_wraps_statements_and_keeps_imports() {
        assert_eq!(
            module(
                "import { bash } from \"iv:w/sh\";\nconst r = await bash({ command: \"ls\" });\nreturn r.stdout;"
            ),
            "import { bash } from \"iv:w/sh\";\nexport default async () => {\nconst r = await bash({ command: \"ls\" });\nreturn r.stdout;\n};\n"
        );
        let full = "export default () => 1;";
        assert_eq!(module(full), full);
    }
}
