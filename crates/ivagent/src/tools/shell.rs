//! The `Shell` interface's implementation: runs a bash script in a workspace
//! directory. Unlike `Command`, nothing is allowlisted here; gate it with an
//! intercept (see `crate::middleware`), e.g. a classifier patch that reads
//! the session's `History`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::command::{clip, drain, returns};
use super::group::Group;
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
        // Dropping the call (cancellation) kills the shell and what it's
        // running. Long-running scripts are left to the Facilitator's
        // backgrounding.
        let (mut child, mut group) = Group::spawn(
            tokio::process::Command::new(&self.shell)
                .arg("-c")
                .arg(command)
                .current_dir(&self.root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;
        // Both streams also go to the job's output as they arrive, so a
        // detached script's progress can be read before it ends.
        let sink = jobs::output();
        let (stdout, stderr) = tokio::try_join!(
            drain(child.stdout.take(), sink.clone()),
            drain(child.stderr.take(), sink),
        )?;
        let status = child.wait().await?;
        group.exited();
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
    use ivcore::Authority;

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
            authority: Authority::default(),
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

    #[tokio::test]
    async fn test_cancelling_a_script_ends_what_it_was_running() {
        let started = std::env::temp_dir().join(format!("iv-shell-group-{}", std::process::id()));
        let command = format!(
            "sleep 300 & echo $! > {0}.new; mv {0}.new {0}; wait",
            started.display()
        );
        let (bash, ctx) = (bash(), ctx());
        let call = bash.invoke(&ctx, json!({ "command": command }));
        let sleep = async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&started) {
                    return pid.trim().to_owned();
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let pid = tokio::select! {
            result = call => panic!("it ended by itself: {result:?}"),
            pid = sleep => pid,
        };
        std::fs::remove_file(&started).unwrap();
        // `kill -0` succeeds while it's running.
        for _ in 0..500 {
            let alive = std::process::Command::new("sh")
                .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
                .status()
                .unwrap();
            if !alive.success() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("`sleep` outlived the call");
    }
}
