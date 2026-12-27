//! `ivcli serve`: the harness's end inside a VM.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::any;
use ivagent::mcp::server;
use ivagent::serve::Workspace;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Where AWS Lambda MicroVMs post lifecycle hooks: `ready` while building an
/// image, `validate` in a VM started from it, `run` and the rest in every other.
/// Being up is all any but `validate` waits for here.
const MICROVM_HOOKS: &str = "/aws/lambda-microvms/runtime/v1/{hook}";

/// The command `validate` runs, once however often it's asked.
struct Warm {
    command: Option<String>,
    root: PathBuf,
    run: Mutex<Run>,
}

enum Run {
    Unstarted,
    Running(JoinHandle<bool>),
    Done(bool),
}

impl Warm {
    /// Returns 503, which asks AWS to try again, until the command finishes.
    async fn validate(&self) -> StatusCode {
        let Some(command) = &self.command else {
            return StatusCode::OK;
        };
        let mut run = self.run.lock().await;
        if let Run::Unstarted = *run {
            let mut command = shell(command, &self.root);
            *run = Run::Running(tokio::spawn(async move {
                let status = command.status().await;
                eprintln!("warming: {status:?}");
                status.is_ok_and(|status| status.success())
            }));
        }
        if let Run::Running(task) = &mut *run
            && task.is_finished()
        {
            *run = Run::Done(task.await.unwrap_or(false));
        }
        match *run {
            Run::Done(true) => StatusCode::OK,
            Run::Done(false) => StatusCode::INTERNAL_SERVER_ERROR,
            Run::Unstarted | Run::Running(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

fn shell(command: &str, root: &std::path::Path) -> Command {
    let mut shell = Command::new("sh");
    shell.args(["-c", command]).current_dir(root);
    shell.stdin(std::process::Stdio::null());
    shell
}

async fn hook(State(warm): State<Arc<Warm>>, Path(hook): Path<String>) -> StatusCode {
    match hook.as_str() {
        "validate" => warm.validate().await,
        _ => StatusCode::OK,
    }
}

/// Serves the tools of `root` at `listen`, or over stdio without one.
pub async fn run(
    root: PathBuf,
    listen: Option<SocketAddr>,
    warm: Option<String>,
) -> anyhow::Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("`--root {}`", root.display()))?;
    let workspace = Arc::new(Workspace::new(&ivconfig::prelude()?, root.clone()));
    let Some(listen) = listen else {
        let input = BufReader::new(tokio::io::stdin());
        return Ok(server::serve(workspace, input, tokio::io::stdout()).await?);
    };
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    let warm = Arc::new(Warm {
        command: warm,
        root,
        run: Mutex::new(Run::Unstarted),
    });
    let router = server::router(workspace).route(MICROVM_HOOKS, any(hook).with_state(warm));
    eprintln!(
        "serving on http://{}{}",
        listener.local_addr()?,
        server::PATH
    );
    Ok(axum::serve(listener, router).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn validate(command: Option<&str>, root: &std::path::Path) -> StatusCode {
        let warm = Warm {
            command: command.map(str::to_owned),
            root: root.to_owned(),
            run: Mutex::new(Run::Unstarted),
        };
        loop {
            match warm.validate().await {
                StatusCode::SERVICE_UNAVAILABLE => tokio::task::yield_now().await,
                status => {
                    assert_eq!(warm.validate().await, status, "it answers the same again");
                    return status;
                }
            }
        }
    }

    #[tokio::test]
    async fn test_validate_runs_the_command_once_and_answers_when_it_ends() {
        let root = std::env::temp_dir().join(format!("iv-serve-warm-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(validate(None, &root).await, StatusCode::OK);
        assert_eq!(
            validate(Some("echo ran >> log"), &root).await,
            StatusCode::OK
        );
        let log = std::fs::read_to_string(root.join("log")).unwrap();
        assert_eq!(log, "ran\n");
        assert_eq!(
            validate(Some("exit 3"), &root).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
