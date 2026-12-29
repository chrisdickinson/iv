//! `ivsrv tools`: the end of the harness on the machine its tools act on.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::any;
use clap::Args;
use ivagent::mcp::oauth::state_dir;
use ivagent::mcp::server;
use ivagent::serve::{Copies, Workspace};
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

#[derive(Args)]
pub struct Options {
    /// The directory the tools work in, which the relative paths in a
    /// profile's config resolve against.
    #[arg(long, default_value = ".")]
    root: PathBuf,
    /// Gives each instance a copy of this directory to work in instead, until
    /// it's disposed. Copies go under `$IV_STATE_DIR/instances`.
    #[arg(long, value_name = "SEED", conflicts_with = "root")]
    copy: Option<PathBuf>,
    /// Serves streamable HTTP at `/mcp` on this address, rather than stdio,
    /// e.g. `0.0.0.0:8080`.
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// Runs this with `sh` in `--root` when AWS validates a new MicroVM
    /// image, which it does in a VM of its own. AWS then has what the command
    /// read at hand when a VM starts, rather than fetching it on first use.
    /// The image fails to build if the command does.
    #[arg(long, requires = "listen")]
    warm: Option<String>,
}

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

/// Serves the machine's tools at `--listen`, or over stdio without it.
pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options {
        root,
        copy,
        listen,
        warm,
    } = options;
    let root = root
        .canonicalize()
        .with_context(|| format!("`--root {}`", root.display()))?;
    let mut workspace = Workspace::new(&ivconfig::prelude()?, root.clone())?;
    if let Some(seed) = copy {
        workspace = workspace.copying(Copies {
            seed: seed
                .canonicalize()
                .with_context(|| format!("`--copy {}`", seed.display()))?,
            dir: state_dir().join("instances"),
        });
    }
    let workspace = Arc::new(workspace);
    let Some(listen) = listen else {
        // Ctrl-c at the terminal reaches it with the harness that started it,
        // which decides what to end: only that going away ends this.
        let mut interrupted = signal(SignalKind::interrupt())?;
        tokio::spawn(async move { while interrupted.recv().await.is_some() {} });
        let mut terminated = signal(SignalKind::terminate())?;
        let input = BufReader::new(tokio::io::stdin());
        return tokio::select! {
            served = server::serve(workspace, input, tokio::io::stdout()) => Ok(served?),
            _ = terminated.recv() => Ok(()),
        };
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
        let root = std::env::temp_dir().join(format!("ivsrv-warm-{}", std::process::id()));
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
