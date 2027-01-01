//! `ivsrv users`: who may log in to a hosted harness.

use anyhow::Context;
use clap::{Args, Subcommand};
use ivsrv::Deployed;

#[derive(Args)]
pub struct Options {
    #[command(flatten)]
    deployed: Deployed,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Allows someone to log in.
    Allow {
        /// Their id, which they're told when they log in and aren't allowed.
        id: String,
        /// Gives them the sessions of this owner, instead of a new one. `local`
        /// is whoever has used the harness without logging in.
        #[arg(long = "as", value_name = "OWNER")]
        owner: Option<String>,
    },
    /// Stops allowing someone, at once, and closes their instances.
    Remove {
        /// The id they were allowed with.
        id: String,
    },
    /// Lists who's allowed: each one's id, and owner.
    List,
}

pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options { deployed, action } = options;
    let runner = deployed.runner()?;
    let hosted = runner.hosted.as_ref().context(
        "nobody logs in to this harness: its runner has no `serve`, so only this machine can use it",
    )?;
    let issuer = hosted.issuer();
    let store = deployed.connect(&runner).await?;
    match action {
        Action::Allow { id, owner } => {
            let owner = store.allow(issuer, &id, owner.map(Into::into)).await?;
            println!("allowed {id}, as {owner}");
        }
        Action::Remove { id } => {
            let removed = store.remove(issuer, &id).await;
            let removed = removed.context("removing them, so check `users list` and try again")?;
            let removed = removed.with_context(|| format!("{id} isn't allowed"))?;
            let (owner, closed) = (removed.owner, removed.closed);
            println!("removed {id}, and closed {closed} instances");
            println!(
                "their sessions are kept: `ivsrv users allow <id> --as {owner}` gives them back"
            );
        }
        Action::List => {
            for allowed in store.allowed(issuer).await? {
                println!("{}  {}", allowed.subject, allowed.owner);
            }
        }
    }
    Ok(())
}
