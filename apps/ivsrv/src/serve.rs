//! `ivsrv serve`: a harness, for clients on this machine, MCP's included.

use std::net::SocketAddr;
use std::time::Duration;

use clap::Args;
use ivagent::{mcp, server};
use ivsrv::{CLOSING, LIMIT, Source};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    source: Source,
    /// Where to listen, which must be a loopback address: whoever can reach it
    /// can use the harness as you.
    #[arg(long, default_value = "127.0.0.1:4100")]
    listen: SocketAddr,
    /// The most hours an instance keeps running with nobody connected to it.
    #[arg(long, value_name = "HOURS", default_value_t = LIMIT.as_secs() / 3600,
          value_parser = clap::value_parser!(u64).range(1..=24 * 365))]
    limit: u64,
}

/// Serves the harness until it's interrupted, then closes its instances.
pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options {
        source,
        listen,
        limit,
    } = options;
    // First, so an address that can't be used is known at once.
    let listener = server::listen(listen).await?;
    let image = source.image()?;
    let harness = source.load(&image, source.runner()?).await?;
    let host = harness.host(Duration::from_secs(limit * 3600)).await?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    let mut terminated = signal(SignalKind::terminate())?;
    let address = listener.local_addr()?;
    eprintln!("serving {} on ws://{address}", image.hash());
    eprintln!(
        "its exports are MCP tools at http://{address}{}",
        mcp::server::PATH
    );
    let served = tokio::select! {
        served = server::serve(listener, host.clone()) => served,
        _ = interrupted.recv() => Ok(()),
        _ = terminated.recv() => Ok(()),
    };
    eprintln!("closing");
    if !host.shutdown(CLOSING).await {
        eprintln!("some instances weren't cleaned up within {CLOSING:?}");
    }
    Ok(served?)
}
