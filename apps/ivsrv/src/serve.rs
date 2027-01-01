//! `ivsrv serve`: a harness, for clients on this machine, MCP's included.

use std::net::SocketAddr;
use std::time::Duration;

use clap::Args;
use ivagent::mcp;
use ivagent::server::{self, Lost, Resumed};
use ivsrv::{CLOSING, LIMIT, Source};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    source: Source,
    /// Where to listen. It must be a loopback address, as whoever can reach it
    /// can use the harness as you, unless the runner has them log in.
    #[arg(long, default_value = "127.0.0.1:4100")]
    listen: SocketAddr,
    /// The most hours an instance keeps running with nobody connected to it.
    #[arg(long, value_name = "HOURS", default_value_t = LIMIT.as_secs() / 3600,
          value_parser = clap::value_parser!(u64).range(1..=24 * 365))]
    limit: u64,
    /// The servers to share instances with: those on the same database that name
    /// the same pool. Any of them answers a client about any of the pool's
    /// instances, and they go on with those of one that's gone. By default, the
    /// address this one listens at, for the next server there.
    #[arg(long, env = "IV_POOL", value_name = "NAME")]
    pool: Option<String>,
    /// Closes the instances that no server is running, instead of resuming
    /// them.
    #[arg(long)]
    fresh: bool,
}

/// Serves the harness until it's interrupted, then leaves its instances to the
/// other servers of its pool, or the next one at its address. Without a database
/// it closes them.
pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options {
        source,
        listen,
        limit,
        pool,
        fresh,
    } = options;
    let image = source.image()?;
    let harness = source.load_served(&image, source.runner()?).await?;
    let hosted = harness.hosted().cloned();
    let listener = server::listen(listen, harness.mode().await?).await?;
    let limit = Duration::from_secs(limit * 3600);
    let address = listener.local_addr()?;
    let host = harness.host_at(address, pool, limit).await?;
    let mut interrupted = signal(SignalKind::interrupt())?;
    let mut terminated = signal(SignalKind::terminate())?;
    if fresh {
        let closed = host.discard().await?;
        eprintln!("closed {closed} instances the last server left");
    } else {
        let Resumed {
            instances,
            calls,
            failed,
        } = host.resume().await?;
        if instances > 0 {
            eprintln!("resumed {instances} instances, with {calls} running calls");
        }
        if failed > 0 {
            eprintln!("{failed} calls couldn't go on; attach to their instances to see why");
        }
    }
    eprintln!("serving {} on http://{address}", image.hash());
    let url = match &hosted {
        Some(hosted) => hosted.url().as_str().trim_end_matches('/').to_owned(),
        None => format!("http://{address}"),
    };
    if let Some(hosted) = &hosted {
        eprintln!("people log in at {url}, with {}", hosted.issuer());
    }
    eprintln!("its exports are MCP tools at {url}{}", mcp::server::PATH);
    let served = tokio::select! {
        served = server::serve(listener, host.clone()) => served.map_err(Into::into),
        () = host.lost() => Err(Lost.into()),
        _ = interrupted.recv() => Ok(()),
        _ = terminated.recv() => Ok(()),
    };
    eprintln!("closing");
    if !host.shutdown(CLOSING).await {
        eprintln!("some instances weren't cleaned up within {CLOSING:?}");
    }
    served
}
