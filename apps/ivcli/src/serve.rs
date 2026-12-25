//! `ivcli serve`: the harness's end inside a VM.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use axum::http::StatusCode;
use axum::routing::any;
use ivagent::mcp::server;
use ivagent::serve::Workspace;
use tokio::io::BufReader;
use tokio::net::TcpListener;

/// Where AWS Lambda MicroVMs post lifecycle hooks: `ready` while building an
/// image, `run` and the rest while running one. Being up is all any of them
/// waits for here.
const MICROVM_HOOKS: &str = "/aws/lambda-microvms/runtime/v1/{hook}";

/// Serves the tools of `root` at `listen`, or over stdio without one.
pub async fn run(root: PathBuf, listen: Option<SocketAddr>) -> anyhow::Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("`--root {}`", root.display()))?;
    let workspace = Arc::new(Workspace::new(&ivconfig::prelude()?, root));
    let Some(listen) = listen else {
        let input = BufReader::new(tokio::io::stdin());
        return Ok(server::serve(workspace, input, tokio::io::stdout()).await?);
    };
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("listening on {listen}"))?;
    let router = server::router(workspace).route(MICROVM_HOOKS, any(|| async { StatusCode::OK }));
    eprintln!(
        "serving on http://{}{}",
        listener.local_addr()?,
        server::PATH
    );
    Ok(axum::serve(listener, router).await?)
}
