//! A read-only file system profile, confined to one directory: the profile's
//! substrate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::world::{Tool, ToolImpl, ToolProfile};

/// The most bytes `read_file` returns.
const READ_LIMIT: usize = 256 * 1024;
/// The most entries `list_dir` returns.
const LIST_LIMIT: usize = 500;

pub fn profile(name: &str, root: PathBuf) -> ToolProfile {
    let substrate = Arc::new(Substrate { root });
    let path = || {
        Schema::object([(
            "path",
            Schema::string().describe("A path relative to the workspace root; `.` is the root."),
        )])
    };
    ToolProfile {
        name: name.to_owned(),
        instructions: Some(
            "`list_dir` and `read_file` read a workspace directory. Paths are relative to its \
             root."
                .to_owned(),
        ),
        tools: vec![
            Tool {
                definition: ToolDefinition {
                    name: "list_dir".to_owned(),
                    description: "Lists a workspace directory. Directories end in `/`.".to_owned(),
                    parameters: path(),
                },
                implementation: Arc::new(ListDir(substrate.clone())),
            },
            Tool {
                definition: ToolDefinition {
                    name: "read_file".to_owned(),
                    description: "Reads a UTF-8 file from the workspace.".to_owned(),
                    parameters: path(),
                },
                implementation: Arc::new(ReadFile(substrate)),
            },
        ],
    }
}

struct Substrate {
    root: PathBuf,
}

impl Substrate {
    /// Resolves `path` against the root, rejecting paths that escape it.
    async fn resolve(&self, path: &str) -> anyhow::Result<PathBuf> {
        let root = tokio::fs::canonicalize(&self.root)
            .await
            .with_context(|| format!("workspace root `{}` is unavailable", self.root.display()))?;
        let candidate = tokio::fs::canonicalize(root.join(path.trim_start_matches('/')))
            .await
            .with_context(|| format!("no such path `{path}`"))?;
        anyhow::ensure!(
            candidate.starts_with(&root),
            "`{path}` is outside the workspace"
        );
        Ok(candidate)
    }
}

fn path_argument(arguments: &Value) -> &str {
    arguments.get("path").and_then(Value::as_str).unwrap_or(".")
}

struct ListDir(Arc<Substrate>);

#[async_trait]
impl ToolImpl for ListDir {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = self.0.resolve(path_argument(&arguments)).await?;
        let mut reader = tokio::fs::read_dir(&path).await?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.next_entry().await? {
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().await?.is_dir() {
                name.push('/');
            }
            entries.push(name);
        }
        entries.sort();
        let truncated = entries.len() > LIST_LIMIT;
        entries.truncate(LIST_LIMIT);
        Ok(json!({"entries": entries, "truncated": truncated}))
    }
}

struct ReadFile(Arc<Substrate>);

#[async_trait]
impl ToolImpl for ReadFile {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = self.0.resolve(path_argument(&arguments)).await?;
        let mut bytes = tokio::fs::read(&path).await?;
        let truncated = bytes.len() > READ_LIMIT;
        bytes.truncate(READ_LIMIT);
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            // Truncation may split a character; keep the valid prefix.
            Err(error) if truncated => {
                let valid = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes)?
            }
            Err(_) => anyhow::bail!("`{}` is not UTF-8 text", display(&path)),
        };
        if truncated {
            Ok(Value::String(format!(
                "{text}\n[truncated at {READ_LIMIT} bytes]"
            )))
        } else {
            Ok(Value::String(text))
        }
    }
}

fn display(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
