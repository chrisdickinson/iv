//! Loading the harness an image and a runner describe, for the processes that
//! run one: `ivsrv serve`, and `ivcli`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Args;
use indexmap::IndexMap;
use ivagent::mcp::oauth::state_dir;
use ivagent::server::{self, Host, Hosted, Login, MemoryWork, Mode, WorkStore};
use ivagent::{
    AgentEvent, ConversationStore, FactoryBinding, Image, MemoryStore, Registry, Runtime, Services,
};
use ivconfig::{Config, RunnerConfig};
use ivcore::{HarnessHandle, TreeStore};
use ivstore::{PgStore, Place, SqliteStore};
use tokio::sync::broadcast;

/// How long an exit waits for instances to be cleaned up.
pub const CLOSING: Duration = Duration::from_secs(30);

/// The most time a detached instance gets, unless the server says otherwise.
pub const LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long the server keeps what a client whose connection dropped was
/// running, for it to connect again.
pub const GRACE: Duration = Duration::from_secs(60);

/// How many agent events a slow reader may fall behind by.
const EVENTS: usize = 1024;

/// Where a harness runs.
#[derive(Args, Clone, Debug)]
pub struct Deployed {
    /// Where the harness runs: providers for its slots, and the database.
    #[arg(long, short, env = "IV_RUNNER", default_value = "runner.kdl")]
    pub runner: PathBuf,
    /// Overrides the runner's `database_url`.
    #[arg(long, env = "DATABASE_URL")]
    pub database_url: Option<String>,
}

impl Deployed {
    /// Reads the runner.
    pub fn runner(&self) -> anyhow::Result<RunnerConfig> {
        let runner = RunnerConfig::load_for(&self.runner, ivtui::INTERFACES)?;
        anyhow::ensure!(
            runner.lends.is_empty(),
            "`{}` has a `lend`, but only a client lends: it belongs in tui.kdl",
            self.runner.display()
        );
        Ok(runner)
    }

    /// Connects to the Postgres database where `runner`'s servers keep
    /// everything.
    pub async fn connect(&self, runner: &RunnerConfig) -> anyhow::Result<PgStore> {
        let url = self
            .database_url
            .as_ref()
            .or(runner.database_url.as_ref())
            .context(
                "no database configured, and servers share a Postgres one: set `database_url` in \
                 the runner, DATABASE_URL, or --memory",
            )?;
        anyhow::ensure!(
            SqliteStore::path(url).is_none(),
            "a server can't keep things in SQLite, only ivcli can; use a Postgres URL, or --memory"
        );
        let store = PgStore::connect(url)
            .await
            .context("connecting to postgres (is it running? try `just setup`, or --memory)")?;
        store.migrate().await.context("migrating the database")?;
        Ok(store)
    }

    /// Returns the SQLite file ivcli keeps everything in, unless a Postgres
    /// database is configured.
    fn file(&self, runner: &RunnerConfig) -> Option<PathBuf> {
        match &self.database_url {
            // It's relative to where it was typed.
            Some(url) => SqliteStore::path(url).map(Path::to_owned),
            None => file(runner),
        }
    }
}

/// Returns the SQLite file `runner` names, or iv's own if it names no database.
/// Returns `None` if it names another kind.
fn file(runner: &RunnerConfig) -> Option<PathBuf> {
    match &runner.database_url {
        Some(url) => SqliteStore::path(url).map(|path| runner.root.join(path)),
        None => Some(state_dir().join("iv.db")),
    }
}

/// Opens `file`, in a directory that may not be there yet.
fn open(file: &Path) -> anyhow::Result<Arc<SqliteStore>> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("making `{}`", dir.display()))?;
    }
    Ok(Arc::new(SqliteStore::open(file)?))
}

/// What to run, and where.
#[derive(Args, Clone, Debug)]
pub struct Source {
    /// The harness source, built in memory unless `--image` is given.
    #[arg(long, short, env = "IV_CONFIG", default_value = "iv.kdl")]
    pub config: PathBuf,
    /// Runs a built image instead of building `--config`.
    #[arg(long, env = "IV_IMAGE", conflicts_with = "config")]
    pub image: Option<PathBuf>,
    #[command(flatten)]
    pub deployed: Deployed,
    /// Keeps conversations in memory, for as long as it runs, instead of in a
    /// database.
    #[arg(long)]
    pub memory: bool,
}

impl Source {
    /// Reads the image, or builds it.
    pub fn image(&self) -> anyhow::Result<Image> {
        match &self.image {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .with_context(|| format!("reading image `{}`", path.display()))?;
                Image::from_json(&text).with_context(|| format!("loading `{}`", path.display()))
            }
            None => {
                let config = Config::load_for(&self.config, ivtui::INTERFACES)?;
                Ok(ivconfig::build(&config)?)
            }
        }
    }

    /// Reads the runner.
    pub fn runner(&self) -> anyhow::Result<RunnerConfig> {
        self.deployed.runner()
    }

    /// Links `image` with where `runner` keeps conversations: a SQLite file,
    /// unless it has a Postgres database.
    pub async fn load(&self, image: &Image, runner: RunnerConfig) -> anyhow::Result<Harness> {
        match self.deployed.file(&runner) {
            Some(file) if !self.memory => {
                let store = open(&file)?;
                Harness::link(image, runner, store.clone(), Some(store))
            }
            _ => self.load_served(image, runner).await,
        }
    }

    /// Connects to the Postgres database that `runner`'s servers share, and links
    /// `image` with it.
    pub async fn load_served(
        &self,
        image: &Image,
        runner: RunnerConfig,
    ) -> anyhow::Result<Harness> {
        if self.memory {
            return Harness::link(image, runner, Arc::new(MemoryStore::default()), None);
        }
        let database = self.database(&runner).await?;
        let (store, tree) = (Arc::new(database.clone()), Arc::new(database.clone()));
        let mut harness = Harness::link(image, runner, store, Some(tree))?;
        harness.database = Some(database);
        Ok(harness)
    }

    async fn database(&self, runner: &RunnerConfig) -> anyhow::Result<PgStore> {
        let store = self.deployed.connect(runner).await?;
        match store.settle().await? {
            Some(settled) => tracing::info!(
                abandoned = settled.abandoned,
                conversations = settled.conversations,
                "cleaned up after previous runs"
            ),
            None => tracing::info!("another harness is using the database"),
        }
        Ok(store)
    }
}

/// A linked image, and what it runs on.
pub struct Harness {
    pub handle: HarnessHandle,
    pub runtime: Runtime,
    pub store: Arc<dyn ConversationStore>,
    pub events: broadcast::Sender<AgentEvent>,
    runner: RunnerConfig,
    factories: IndexMap<String, FactoryBinding>,
    /// Where it keeps everything, if that outlasts the process.
    database: Option<PgStore>,
}

impl Harness {
    /// Links `image` against `runner`, keeping conversations in `store` and
    /// the Activation Tree in `tree`, if anywhere.
    pub fn link(
        image: &Image,
        runner: RunnerConfig,
        store: Arc<dyn ConversationStore>,
        tree: Option<Arc<dyn TreeStore>>,
    ) -> anyhow::Result<Self> {
        let (events, _) = broadcast::channel(EVENTS);
        let services = Services {
            store: store.clone(),
            events: events.clone(),
            middleware: runner.middleware.clone().into(),
        };
        let factories = runner.factories();
        let mut builtin = Registry::builtin();
        ivscript::register(&mut builtin);
        // They act where the harness runs: only a client could reach another
        // machine's editor.
        ivtui::register(&mut builtin);
        let runtime = runner.link(image, &services, &builtin, &factories)?;
        tracing::info!(image = %runtime.image, "linked");
        Ok(Self {
            handle: ivcore::spawn(tree),
            runtime,
            store,
            events,
            runner,
            factories,
            database: None,
        })
    }

    /// Links only the patches `runner` declares, for its triggers to call: a
    /// frontend's own harness. It keeps what they do in a SQLite file,
    /// unless it's to do so in `memory`.
    pub fn own(runner: RunnerConfig, memory: bool) -> anyhow::Result<Self> {
        anyhow::ensure!(
            runner.hosted.is_none(),
            "a frontend's harness is its own; remove `serve`"
        );
        let file = file(&runner).context(
            "a frontend's harness keeps what it does in a file: set `database_url` to \
             \"sqlite:<path>\", or remove it",
        )?;
        if memory {
            let store = Arc::new(MemoryStore::default());
            return Self::link(&Image::default(), runner, store, None);
        }
        let store = open(&file)?;
        Self::link(&Image::default(), runner, store.clone(), Some(store))
    }

    /// Checks each factory, so one that can't make instances is known
    /// before an agent needs one.
    pub async fn check(&self) -> anyhow::Result<()> {
        let checks = self.factories.iter().map(|(name, binding)| async move {
            let factory = &binding.factory;
            factory
                .check()
                .await
                .with_context(|| format!("factory `{name}`, {}, isn't ready", factory.describe()))
        });
        futures::future::try_join_all(checks).await?;
        Ok(())
    }

    /// Returns where the runner says it's hosted, if it is.
    pub fn hosted(&self) -> Option<&Hosted> {
        self.runner.hosted.as_ref()
    }

    /// Returns how clients are let in: as the local user, unless the runner says
    /// where it's hosted.
    pub async fn mode(&self) -> anyhow::Result<Mode> {
        let Some(hosted) = self.runner.hosted.clone() else {
            return Ok(Mode::Local);
        };
        let database = self.database.clone().context(
            "a hosted harness needs a database, which has who's allowed; remove --memory, or \
             `serve` from the runner",
        )?;
        let login = Login::new(hosted, Arc::new(database))?;
        if let Err(error) = login.check().await {
            // What was running can still go on.
            tracing::warn!("nobody can log in yet: {error:#}");
        }
        Ok(Mode::Hosted(Arc::new(login)))
    }

    /// Checks its factories and triggers, and serves it to clients, giving a
    /// detached instance no more time than `limit`.
    pub async fn host(self, limit: Duration) -> anyhow::Result<Arc<Host>> {
        self.check().await?;
        self.keeping(limit, Arc::new(MemoryWork::new(GRACE))).await
    }

    /// Hosts it as [`Harness::host`] does, as a server of `pool` listening at
    /// `address`. With a database, the pool's servers go on with each other's
    /// instances. Returns it before it's resumed what the last one here left.
    pub async fn host_at(
        self,
        address: SocketAddr,
        pool: Option<String>,
        limit: Duration,
    ) -> anyhow::Result<Arc<Host>> {
        self.check().await?;
        let Some(database) = &self.database else {
            anyhow::ensure!(pool.is_none(), "a pool's servers share a database");
            return self.keeping(limit, Arc::new(MemoryWork::new(GRACE))).await;
        };
        let address = address.to_string();
        let place = Place {
            pool: pool.unwrap_or_else(|| address.clone()),
            address,
            image: self.runtime.image.to_string(),
            grace: GRACE,
        };
        let work = database.join(place).await?;
        self.keeping(limit, Arc::new(work)).await
    }

    async fn keeping(self, limit: Duration, work: Arc<dyn WorkStore>) -> anyhow::Result<Arc<Host>> {
        let triggers = self.runner.triggers(&self.runtime)?;
        Ok(Host::new(server::Options {
            harness: self.handle,
            runtime: self.runtime,
            store: self.store,
            events: self.events,
            triggers,
            limit,
            work,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ivcore::{CallOptions, Principal};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn test_own_refuses_postgres() {
        let path = Path::new("tui.kdl");
        let runner = RunnerConfig::parse(r#"database_url "postgres://localhost/iv""#, path);
        let error = Harness::own(runner.unwrap(), false).err().unwrap();
        assert_eq!(
            error.to_string(),
            "a frontend's harness keeps what it does in a file: set `database_url` to \
             \"sqlite:<path>\", or remove it"
        );
    }

    #[tokio::test]
    async fn test_own_keeps_what_it_does_beside_its_runner() {
        let dir = std::env::temp_dir().join(format!("iv-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let text = r#"
database_url "sqlite:tui.db"
patch tidy {
    hook start {
        param text "string"
        out "say"
    }
    render say {
        field text "tidied {{text}}"
        out "reply"
    }
    terminal reply { param text "string" }
}
"#;
        let runner = RunnerConfig::parse(text, &dir.join("tui.kdl")).unwrap();
        let harness = Harness::own(runner, false).unwrap();
        let owner = Principal::local();
        let export = harness.runtime.instantiate_minting(&harness.handle, owner);
        let export = export.unwrap();
        let input = json!({"text": "this"});
        let call = export
            .runner()
            .unwrap()
            .call("tidy", "start", input, CallOptions::default());
        let outcome = json!(call.unwrap().outcome().await);
        harness.handle.flush().await;

        let database = rusqlite::Connection::open(dir.join("tui.db")).unwrap();
        let logged: (String, String) = database
            .query_row(
                "select made.detail ->> '$.input.text', ended.detail ->> 'outcome' \
                 from activation_events made join activation_events ended using (record_id) \
                 where made.detail ->> 'hook' = 'start' and ended.kind = 'returned'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(logged.0, "this");
        let logged: serde_json::Value = serde_json::from_str(&logged.1).unwrap();
        assert_eq!(logged, outcome);
        assert_eq!(logged["data"], json!({"text": "tidied this"}));
        let left: u32 = database
            .query_row("select count(*) from activation_records", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(left, 0);
    }
}
