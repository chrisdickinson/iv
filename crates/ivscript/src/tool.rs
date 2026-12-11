//! The `js` interface's implementation: `run_js` runs JavaScript a model
//! writes, as a [`SCRIPT`](crate::SCRIPT) node runs its source, with the
//! tools of the world its binding names as `iv:<world>/<profile>` imports.
//!
//! The source is compiled when it's called, so a new script costs a compile
//! (cached by source); calls it makes to tools go through the world's
//! middleware like any patch's.

use std::sync::Arc;

use async_trait::async_trait;
use ivagent::interface::Request;
use ivagent::tools::patch::Agents;
use ivagent::world::ToolImpl;
use ivagent::{Provided, WorldContext};
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::runtime::Script;

/// The interface's name.
pub const JS_INTERFACE: &str = "js";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The world whose tools scripts may import.
    world: String,
}

/// Implements `js`.
pub fn provide(request: &Request<'_>, runtime: WorldContext<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let run = Arc::new(RunJs {
        world: settings.world,
        agents: runtime.agents.clone(),
    });
    Ok(request
        .tools
        .iter()
        .filter(|&&tool| tool == "run_js")
        .map(|&tool| Provided {
            name: tool.to_owned(),
            parameters: Schema::object([("source", Schema::string())]),
            returns: Schema::any(),
            implementation: run.clone(),
        })
        .collect())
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
        let world = self.agents.world(&self.world)?.clone();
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
