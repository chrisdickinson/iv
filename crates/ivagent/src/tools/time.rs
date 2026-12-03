//! The `time` interface's implementation: telling the time.

use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde_json::{Value, json};

use crate::interface::{Provided, Request};
use crate::world::ToolImpl;

pub fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    Ok(request
        .tools
        .iter()
        .filter(|&&tool| tool == "now")
        .map(|&tool| Provided {
            name: tool.to_owned(),
            parameters: Schema::object([]),
            returns: Schema::object([("now", Schema::string())]),
            implementation: Arc::new(Now),
        })
        .collect())
}

struct Now;

#[async_trait]
impl ToolImpl for Now {
    async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        Ok(json!({"now": chrono::Local::now().to_rfc3339()}))
    }
}
