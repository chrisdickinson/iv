//! The `shell` interface's implementation: runs a bash script in a workspace
//! directory. Unlike `command`, nothing is allowlisted here; gate it with an
//! intercept (see `crate::middleware`), e.g. a classifier patch that reads
//! the session's `history`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::command::{clip, drain, returns};
use crate::interface::{Provided, Request};
use crate::jobs;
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
}

fn default_shell() -> String {
    "bash".to_owned()
}

pub fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let bash = Arc::new(Bash {
        root: request.resolve(&settings.root),
        shell: settings.shell,
    });
    Ok(request
        .tools
        .iter()
        .filter(|&&tool| tool == "bash")
        .map(|&tool| Provided {
            name: tool.to_owned(),
            parameters: Schema::object([("command", Schema::string())]),
            returns: returns(),
            implementation: bash.clone(),
        })
        .collect())
}

struct Bash {
    root: PathBuf,
    shell: String,
}

#[async_trait]
impl ToolImpl for Bash {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let command = arguments["command"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("`command` must be a string"))?;
        // Dropping the call (cancellation) kills the shell. Long-running
        // scripts are left to the Facilitator's backgrounding.
        let mut child = tokio::process::Command::new(&self.shell)
            .arg("-c")
            .arg(command)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        // Both streams also go to the job's output as they arrive, so a
        // detached script's progress can be read before it ends.
        let sink = jobs::output();
        let (stdout, stderr) = tokio::try_join!(
            drain(child.stdout.take(), sink.clone()),
            drain(child.stderr.take(), sink),
        )?;
        let status = child.wait().await?;
        let mut result = json!({
            "stdout": clip(&stdout),
            "stderr": clip(&stderr),
        });
        if let Some(status) = status.code() {
            result["status"] = json!(status);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash() -> Bash {
        Bash {
            root: std::env::temp_dir(),
            shell: default_shell(),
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
        let result = bash()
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
}
