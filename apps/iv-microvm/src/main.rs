//! `iv-microvm`: an iv `Factory` over MCP, making AWS Lambda MicroVMs.
//!
//! Configuration comes from the environment (or flags), and AWS credentials
//! from the standard chain, so it's the same whether a runner starts it or
//! it runs on its own.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use clap::Parser;
use iv_microvm::{Aws, Image, MicrovmFactory};
use ivagent::mcp::server;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

#[derive(Parser)]
#[command(version, about = "Backs iv instances with AWS Lambda MicroVMs.")]
struct Cli {
    #[command(flatten)]
    image: Image,
    /// Serves streamable HTTP at `/mcp` on this loopback address, rather
    /// than stdio.
    #[arg(long, env = "IV_MICROVM_LISTEN")]
    listen: Option<SocketAddr>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Stdout is the protocol's.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("IV_LOG_LEVEL")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let factory = Arc::new(MicrovmFactory::new(Arc::new(Aws::new(cli.image).await)));

    if let Some(listen) = cli.listen {
        anyhow::ensure!(
            listen.ip().is_loopback(),
            "`{listen}` isn't a loopback address: it authenticates no one yet, and whoever \
             reaches it can run VMs on your account"
        );
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        tracing::info!(
            "serving on http://{}{}",
            listener.local_addr()?,
            server::PATH
        );
        // The VMs are left to the harnesses that asked for them, which may
        // reconnect once it's back.
        return Ok(axum::serve(listener, server::router(factory)).await?);
    }

    // The harness that started it is its only client. When that's gone,
    // however it went, so is every VM's owner.
    let mut interrupted = signal(SignalKind::interrupt())?;
    let mut terminated = signal(SignalKind::terminate())?;
    let input = BufReader::new(tokio::io::stdin());
    let served = tokio::select! {
        served = server::serve(factory.clone(), input, tokio::io::stdout()) => served,
        _ = interrupted.recv() => Ok(()),
        _ = terminated.recv() => Ok(()),
    };
    factory.shutdown().await;
    served?;
    // Reading stdin holds a thread that would keep the runtime from ending.
    std::process::exit(0)
}
