//! The TUI's own harness: patches that work on the prompt, run beside the TUI
//! wherever the harness it talks to is.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use ivagent::server::protocol::{CreateInstance, Lifetime};
use ivagent::server::{Host, Identity};
use ivconfig::{Lend, RunnerConfig};
use ivsrv::{CLOSING, Harness, LIMIT};
use ivtui::Connected;

/// The TUI's harness, running.
pub struct Own {
    pub host: Arc<Host>,
    pub connected: Connected,
    /// What it's to lend.
    pub lends: Vec<Lend>,
}

/// What to run.
pub struct Source {
    described: Described,
    /// Whether it forgets what it did when it ends.
    memory: bool,
}

/// Where it's described.
enum Described {
    /// Where the user said.
    Given(PathBuf),
    /// Beside the runner, if there.
    Beside(PathBuf),
}

impl Source {
    /// Returns `given`, or else `tui.kdl` beside `runner`.
    pub fn new(given: Option<PathBuf>, runner: &Path, memory: bool) -> Self {
        let described = match given {
            Some(path) => Described::Given(path),
            None => Described::Beside(runner.with_file_name("tui.kdl")),
        };
        Self { described, memory }
    }

    /// Runs `tui` with the harness, or with why there isn't one, then closes
    /// it.
    pub async fn with<T>(&self, tui: impl AsyncFnOnce(anyhow::Result<Option<Own>>) -> T) -> T {
        let own = self.start().await;
        let running = own.as_ref().ok().and_then(Option::as_ref);
        let host = running.map(|own| own.host.clone());
        let result = tui(own).await;
        if let Some(host) = host
            && !host.shutdown(CLOSING).await
        {
            eprintln!("some of the TUI's instances weren't cleaned up within {CLOSING:?}");
        }
        result
    }

    async fn start(&self) -> anyhow::Result<Option<Own>> {
        let path = match &self.described {
            Described::Beside(path) if !path.exists() => return Ok(None),
            Described::Given(path) | Described::Beside(path) => path,
        };
        let runner = RunnerConfig::load_for(path, ivtui::INTERFACES)?;
        let lends = runner.lends.clone();
        let starting = async {
            let host = Harness::own(runner, self.memory)?.host(LIMIT).await?;
            let (client, notices) = host.connect(Identity::local(), "ivtui").await?;
            let lifetime = Lifetime::Connection;
            let attached = client.request(CreateInstance { lifetime }).await?;
            let connected = Connected {
                client,
                notices,
                attached,
            };
            anyhow::Ok(Own {
                host,
                connected,
                lends,
            })
        };
        let started = starting
            .await
            .with_context(|| format!("running `{}`", path.display()))?;
        Ok(Some(started))
    }
}
