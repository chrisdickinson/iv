//! The iv command line.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ivagent::{
    AgentEvent, AllowAll, ConversationStore, Deployment, Image, MemoryStore, Registry, START,
    Services,
};
use ivconfig::{Config, RunnerConfig};
use ivcore::{CallOptions, SessionId, TreeStore};
use ivllm::Message;
use ivstore::PgStore;
use tokio::sync::broadcast;

#[derive(Parser)]
#[command(version, about = "An agent harness.")]
struct Cli {
    /// The harness source, built in memory unless `--image` is given.
    #[arg(long, short, env = "IV_CONFIG", default_value = "iv.kdl")]
    config: PathBuf,
    /// Runs a built image instead of building `--config`.
    #[arg(long, env = "IV_IMAGE", conflicts_with = "config")]
    image: Option<PathBuf>,
    /// Where the harness runs: providers for its slots, and the database.
    #[arg(long, short, env = "IV_RUNNER", default_value = "runner.kdl")]
    runner: PathBuf,
    /// Overrides the runner's `database_url`.
    #[arg(long, env = "DATABASE_URL")]
    database_url: Option<String>,
    /// Keeps conversations in memory instead of Postgres.
    #[arg(long)]
    memory: bool,
    /// Where logs go; the TUI owns the terminal.
    #[arg(long, env = "IV_LOG", default_value = "iv.log")]
    log: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Builds `--config` into an image, printing its hash to stderr.
    Build {
        /// Where to write the image; stdout by default.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Opens the TUI (the default).
    Tui {
        /// The agent new sessions talk to.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Calls an agent once and prints the outcome as JSON. Messages are
    /// echoed to stderr as they arrive.
    Call {
        agent: String,
        /// The hook input, as JSON.
        input: String,
        /// Continues a session, resuming its inactive conversation with
        /// `agent`.
        #[arg(long, conflicts_with = "new_session")]
        session: Option<SessionId>,
        /// Starts a session, so later calls can continue it with
        /// `--session`. Sessions appear in the TUI.
        #[arg(long)]
        new_session: bool,
    },
    /// Lists agents with their input and output interfaces.
    Agents,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Appends, so a failed run's log survives the next start.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cli.log)
        .with_context(|| format!("opening log file `{}`", cli.log.display()))?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("IV_LOG_LEVEL")
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with_writer(std::sync::Mutex::new(log))
        .with_ansi(false)
        .init();

    let command = cli.command.unwrap_or(Command::Tui { agent: None });
    let image = match &cli.image {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading image `{}`", path.display()))?;
            Image::from_json(&text).with_context(|| format!("loading `{}`", path.display()))?
        }
        None => ivconfig::build(&Config::load(&cli.config)?)?,
    };
    if let Command::Build { output } = &command {
        let json = image.to_json();
        match output {
            Some(path) => std::fs::write(path, json + "\n")
                .with_context(|| format!("writing `{}`", path.display()))?,
            None => println!("{json}"),
        }
        eprintln!("{}", image.hash());
        return Ok(());
    }

    let runner = RunnerConfig::load(&cli.runner)?;
    let (store, tree): (Arc<dyn ConversationStore>, Option<Arc<dyn TreeStore>>) = if cli.memory {
        (Arc::new(MemoryStore::default()), None)
    } else {
        let url = cli
            .database_url
            .or_else(|| runner.database_url.clone())
            .context(
                "no database configured: set `database_url` in the runner, DATABASE_URL, or \
                 --memory",
            )?;
        let store = PgStore::connect(&url)
            .await
            .context("connecting to postgres (is it running? try `just setup`, or --memory)")?;
        store.migrate().await.context("migrating the database")?;
        let abandoned = store.abandon_stale_records().await?;
        if abandoned > 0 {
            tracing::info!(abandoned, "removed activation records from a previous run");
        }
        let settled = store.settle_stale_conversations().await?;
        if settled > 0 {
            tracing::info!(settled, "settled conversations from a previous run");
        }
        let store = Arc::new(store);
        (store.clone(), Some(store))
    };

    let harness = ivcore::spawn(tree);
    let (events, _) = broadcast::channel(1024);
    let services = Services {
        store: store.clone(),
        events: events.clone(),
        proxy: Arc::new(AllowAll),
    };
    let providers = runner.providers()?;
    let profile_config = runner.profile_config(&image)?;
    let registry = runner.registry(&Registry::builtin());
    let runtime = image.link(Deployment {
        registry: &registry,
        services: &services,
        providers: &providers,
        config: &profile_config,
        root: &runner.root,
    })?;
    tracing::info!(image = %runtime.image, "linked");

    match command {
        Command::Build { .. } => unreachable!("handled before connecting"),
        Command::Tui { agent } => {
            let agent = agent.unwrap_or(runtime.default_agent);
            anyhow::ensure!(
                runtime.agents.contains_key(&agent),
                "unknown agent `{agent}`"
            );
            let result = ivtui::run(ivtui::Options {
                harness: harness.clone(),
                store,
                events: events.subscribe(),
                agents: runtime.agents,
                agent,
            })
            .await;
            harness.flush().await;
            result
        }
        Command::Call {
            agent,
            input,
            session,
            new_session,
        } => {
            let patch = runtime
                .agents
                .get(&agent)
                .with_context(|| format!("unknown agent `{agent}`"))?;
            let input: serde_json::Value =
                serde_json::from_str(&input).context("parsing input as JSON")?;
            let session = match session {
                Some(session) => Some(session),
                None if new_session => {
                    let title = title(&input);
                    Some(store.create_session(&agent, &title).await?)
                }
                None => None,
            };
            if let Some(session) = session {
                eprintln!("session {session}");
            }
            tokio::spawn(echo(events.subscribe()));
            let options = CallOptions {
                session,
                caller: None,
            };
            let outcome = harness.call(patch, START, input, options)?.outcome().await;
            harness.flush().await;
            println!("{}", serde_json::to_string_pretty(&outcome)?);
            Ok(())
        }
        Command::Agents => {
            println!("image {}", runtime.image);
            for (name, patch) in &runtime.agents {
                println!("{name}");
                for (hook, schema) in patch.hooks() {
                    println!("  in  {hook}: {schema}");
                }
                for (terminal, schema) in patch.terminals() {
                    println!("  out {terminal}: {schema}");
                }
            }
            Ok(())
        }
    }
}

/// Returns a session title for `input`: the start of its first string.
fn title(input: &serde_json::Value) -> String {
    let text = match input {
        serde_json::Value::String(text) => Some(text.as_str()),
        serde_json::Value::Object(map) => map.values().find_map(serde_json::Value::as_str),
        _ => None,
    };
    text.unwrap_or("untitled").chars().take(48).collect()
}

/// The most characters of a tool result `echo` prints.
const ECHO_LIMIT: usize = 400;

/// Echoes agent messages to stderr.
async fn echo(mut events: broadcast::Receiver<AgentEvent>) {
    while let Ok(event) = events.recv().await {
        let AgentEvent::Message { agent, message, .. } = event else {
            continue;
        };
        match message {
            Message::System { .. } => {}
            Message::User { content } => eprintln!("[{agent}] user: {content}"),
            Message::Assistant {
                content,
                reasoning,
                tool_calls,
                ..
            } => {
                if let Some(reasoning) = reasoning {
                    eprintln!("[{agent}] thinking: {reasoning}");
                }
                if !content.is_empty() {
                    eprintln!("[{agent}] assistant: {content}");
                }
                for call in tool_calls {
                    eprintln!("[{agent}] → {}({})", call.name, call.arguments);
                }
            }
            Message::Tool {
                name,
                content,
                error,
                ..
            } => {
                let marker = if error { "✗" } else { "←" };
                let clipped: String = content.chars().take(ECHO_LIMIT).collect();
                let more = content.chars().count().saturating_sub(ECHO_LIMIT);
                if more > 0 {
                    eprintln!("[{agent}] {marker} {name}: {clipped}… [{more} more chars]");
                } else {
                    eprintln!("[{agent}] {marker} {name}: {content}");
                }
            }
        }
    }
}
