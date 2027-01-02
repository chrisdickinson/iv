//! The TUI's own harness: patches that work on the prompt, run beside the TUI
//! wherever the harness it talks to is.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use ivagent::server::protocol::{CreateInstance, Lifetime};
use ivagent::server::{Host, Identity};
use ivconfig::{ConfigError, Lend, RunnerConfig};
use ivsrv::{CLOSING, Harness, LIMIT};
use ivtui::Connected;
use url::Url;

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

    /// Whether it lends the harness at `url` a Neovim. If it can't be read,
    /// that's for when it's started.
    pub fn lends_nvim(&self, url: &str) -> bool {
        let runner = self.path().map(load).transpose().ok().flatten();
        runner
            .zip(url.parse().ok())
            .is_some_and(|(runner, url)| lends_nvim(&runner, &url))
    }

    /// Returns where it's described, if it is.
    fn path(&self) -> Option<&Path> {
        match &self.described {
            Described::Beside(path) if !path.exists() => None,
            Described::Given(path) | Described::Beside(path) => Some(path),
        }
    }

    async fn start(&self) -> anyhow::Result<Option<Own>> {
        let Some(path) = self.path() else {
            return Ok(None);
        };
        let runner = load(path)?;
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

fn load(path: &Path) -> Result<RunnerConfig, ConfigError> {
    RunnerConfig::load_for(path, ivtui::INTERFACES)
}

fn lends_nvim(runner: &RunnerConfig, url: &Url) -> bool {
    let Ok(Some(image)) = runner.image() else {
        return false;
    };
    let mut lends = runner.lends.iter();
    lends.any(|lend| {
        let instance = image.instances.get(&lend.instance);
        let world = instance.and_then(|instance| image.worlds.get(&instance.world));
        let mut profiles = world.into_iter().flat_map(|world| world.profiles.values());
        lend.to.as_ref() == Some(url) && profiles.any(|profile| profile.interface == "Neovim")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_neovim_is_lent_where_the_runner_says() {
        let runner = |profiles: &str| {
            let text = format!(
                "world Desk {{ {profiles} }}\ninstance desk \"Desk\"\nlend desk\n\
                 lend desk to=\"http://127.0.0.1:4100\""
            );
            RunnerConfig::parse_for(&text, Path::new("tui.kdl"), ivtui::INTERFACES).unwrap()
        };
        let here = "http://127.0.0.1:4100/".parse().unwrap();
        let there = "https://iv.example.com".parse().unwrap();
        let nvim = runner("profile files \"ReadFs\"; profile nvim \"Neovim\"");
        assert!(lends_nvim(&nvim, &here));
        assert!(!lends_nvim(&nvim, &there));
        assert!(!lends_nvim(&runner("profile files \"ReadFs\""), &here));
    }
}
