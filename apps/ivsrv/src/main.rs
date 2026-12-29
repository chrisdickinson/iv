//! iv as a server.

use std::time::Duration;

use clap::{Parser, Subcommand};

mod tools;

/// How long an exit waits for the calls it cut short to end what they were
/// running.
const ENDING: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(version, about = "iv as a server.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves this machine's tools (`ReadFs`, `WriteFs`, `Command`, `Shell`,
    /// `Neovim`) over MCP, as one of a runner's factories, or from inside a VM
    /// one made. It takes no harness or runner. Whoever can reach it can run
    /// anything.
    Tools(tools::Options),
}

fn main() -> anyhow::Result<()> {
    let Cli { command } = Cli::parse();
    // Stdout is the protocol's.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("IV_LOG_LEVEL")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let runtime = tokio::runtime::Runtime::new()?;
    let result = match command {
        Command::Tools(options) => runtime.block_on(tools::run(options)),
    };
    // Dropping the calls still running ends their processes. Reading stdin
    // may hold a thread past this.
    runtime.shutdown_timeout(ENDING);
    result
}
