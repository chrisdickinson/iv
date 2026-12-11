//! The `shell` interface's implementation: runs a bash script in a workspace
//! directory. Unlike `command`, nothing is allowlisted here; gate it with an
//! intercept (see `crate::middleware`), e.g. a classifier patch that reads
//! the session's `history`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::command::{clip, returns};
use crate::interface::{Provided, Request};
use crate::world::ToolImpl;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The directory scripts run in; the runner's root by default.
    #[serde(default = "crate::tools::here")]
    root: PathBuf,
    /// The interpreter, run as `<shell> -c <command>`.
    #[serde(default = "default_shell")]
    shell: String,
    /// How long a script may run, unless a call asks for less.
    #[serde(default = "default_timeout_secs")]
    timeout_secs: u64,
}

fn default_shell() -> String {
    "bash".to_owned()
}

fn default_timeout_secs() -> u64 {
    300
}

pub fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let bash = Arc::new(Bash {
        root: request.resolve(&settings.root),
        shell: settings.shell,
        timeout: Duration::from_secs(settings.timeout_secs),
    });
    Ok(request
        .tools
        .iter()
        .filter(|&&tool| tool == "bash")
        .map(|&tool| Provided {
            name: tool.to_owned(),
            parameters: Schema::try_from(json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer"},
                },
                "required": ["command"],
            }))
            .expect("the bash schema is valid"),
            returns: returns(),
            implementation: bash.clone(),
        })
        .collect())
}

struct Bash {
    root: PathBuf,
    shell: String,
    /// The longest a script may run.
    timeout: Duration,
}

#[async_trait]
impl ToolImpl for Bash {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let command = arguments["command"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("`command` must be a string"))?;
        let timeout = arguments["timeout_secs"]
            .as_u64()
            .map_or(self.timeout, |secs| {
                self.timeout.min(Duration::from_secs(secs))
            });
        // Dropping the call (cancellation, or a timeout) kills the shell.
        let child = tokio::process::Command::new(&self.shell)
            .arg("-c")
            .arg(command)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {timeout:?}"))??;
        let mut result = json!({
            "stdout": clip(&output.stdout),
            "stderr": clip(&output.stderr),
        });
        if let Some(status) = output.status.code() {
            result["status"] = json!(status);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash(timeout_secs: u64) -> Bash {
        Bash {
            root: std::env::temp_dir(),
            shell: default_shell(),
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    fn ctx() -> ActionContext {
        ActionContext {
            record: ivcore::RecordId::generate(),
            root: ivcore::RecordId::generate(),
            session: None,
            harness: ivcore::spawn(None),
        }
    }

    #[tokio::test]
    async fn test_bash_runs_a_script_through_the_shell() {
        let result = bash(10)
            .invoke(
                &ctx(),
                json!({"command": "echo a | tr a b; echo oops >&2; exit 3"}),
            )
            .await
            .unwrap();
        assert_eq!(
            result,
            json!({"status": 3, "stdout": "b\n", "stderr": "oops\n"})
        );
    }

    #[tokio::test]
    async fn test_a_call_may_shorten_but_not_extend_the_timeout() {
        let error = bash(1)
            .invoke(&ctx(), json!({"command": "sleep 5", "timeout_secs": 60}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out after 1s"), "{error}");
    }
}
