//! A profile for telling the time.

use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::world::{Tool, ToolImpl, ToolProfile};

pub fn profile(name: &str) -> ToolProfile {
    ToolProfile {
        name: name.to_owned(),
        instructions: None,
        tools: vec![Tool {
            definition: ToolDefinition {
                name: "now".to_owned(),
                description: "Returns the current local date and time in RFC 3339 format."
                    .to_owned(),
                parameters: Schema::object([]),
            },
            implementation: Arc::new(Now),
        }],
    }
}

struct Now;

#[async_trait]
impl ToolImpl for Now {
    async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        Ok(json!({"now": chrono::Local::now().to_rfc3339()}))
    }
}
