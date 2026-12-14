//! The iv command line.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ivagent::mcp::McpServer;
use ivagent::mcp::oauth::SystemBrowser;
use ivagent::{
    AgentEvent, ConversationStore, Deployment, Image, MemoryStore, Registry, Remote, START, Scope,
    Services,
};
use ivconfig::{Config, RunnerConfig};
use ivcore::{CallOptions, SessionId, TreeStore};
use ivllm::Message;
use ivstore::PgStore;
use tokio::sync::broadcast;

mod nvim;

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
    /// Opens the TUI here rather than in Neovim. Started outside Neovim on
    /// a terminal, the TUI opens in a new `nvim`, in a terminal window, so
    /// the `nvim` tools have an editor to drive.
    #[arg(long, env = "IV_NO_NVIM", value_parser = clap::builder::FalseyValueParser::new())]
    no_nvim: bool,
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
    /// Calls an agent or a patch once and prints the outcome as JSON.
    /// Messages are echoed to stderr as they arrive.
    Call {
        /// An agent or patch.
        agent: String,
        /// The hook input, as JSON.
        input: String,
        /// The hook to enter a patch through; a patch's only hook, or an
        /// agent's `start`, by default.
        #[arg(long)]
        hook: Option<String>,
        /// Continues a session, resuming its inactive conversation with
        /// `agent`.
        #[arg(long, conflicts_with = "new_session")]
        session: Option<SessionId>,
        /// Starts a session, so later calls can continue it with
        /// `--session`. Sessions appear in the TUI.
        #[arg(long)]
        new_session: bool,
    },
    /// Lists agents and patches with their input and output interfaces.
    Agents,
    /// Connects to the runner's MCP servers now, authorizing any that use
    /// OAuth, rather than when an agent first uses them.
    Login {
        /// Only servers implementing this interface, or this
        /// `instance/profile`.
        name: Option<String>,
    },
    /// Connects to an MCP server the runner names and writes an interface
    /// for its tools into `--config`, or updates the one already there.
    Import {
        /// An interface the runner implements, or an `instance/profile`.
        name: String,
        /// The interface to write; `name`, or the profile's name, by
        /// default.
        #[arg(long)]
        interface: Option<String>,
        /// Prints the interface instead of writing it.
        #[arg(long)]
        dry_run: bool,
    },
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
    if matches!(command, Command::Tui { .. }) && !cli.no_nvim {
        nvim::exec();
    }
    // Before building, since the source may not build until the interface
    // is there.
    if let Command::Import {
        name,
        interface,
        dry_run,
    } = &command
    {
        let mut runner = RunnerConfig::load(&cli.runner)?;
        runner.browser = Arc::new(SystemBrowser { announce: true });
        let interface = interface.as_deref().unwrap_or_else(|| {
            name.split_once('/')
                .map_or(name.as_str(), |(_, profile)| profile)
        });
        return import(&runner, &cli.config, name, interface, *dry_run).await;
    }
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

    let mut runner = RunnerConfig::load(&cli.runner)?;
    if let Command::Login { name } = &command {
        runner.browser = Arc::new(SystemBrowser { announce: true });
        return login(&runner, &image, name.as_deref()).await;
    }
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
        middleware: runner.middleware.clone().into(),
    };
    let providers = runner.providers()?;
    let instances = runner.instance_config(&image)?;
    let mut builtin = Registry::builtin();
    ivscript::register(&mut builtin);
    let registry = runner.registry(&builtin);
    let runtime = image.link(Deployment {
        registry: &registry,
        services: &services,
        providers: &providers,
        instances: &instances,
        root: &runner.root,
    })?;
    tracing::info!(image = %runtime.image, "linked");

    match command {
        Command::Build { .. } | Command::Login { .. } | Command::Import { .. } => {
            unreachable!("handled before connecting")
        }
        Command::Tui { agent } => {
            let triggers = runner.triggers(&runtime)?;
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
                capabilities: runtime.capabilities,
                triggers,
            })
            .await;
            harness.flush().await;
            result
        }
        Command::Call {
            agent,
            input,
            hook,
            session,
            new_session,
        } => {
            let patch = runtime
                .agents
                .get(&agent)
                .or_else(|| runtime.patches.get(&agent))
                .with_context(|| format!("unknown agent or patch `{agent}`"))?;
            let hook: ivcore::NodeId = match hook {
                Some(hook) => hook.as_str().into(),
                None if runtime.agents.contains_key(&agent) => START.into(),
                None => {
                    let hooks: Vec<_> = patch.hooks().map(|(hook, _)| hook.clone()).collect();
                    match hooks.as_slice() {
                        [hook] => hook.clone(),
                        _ => anyhow::bail!(
                            "patch `{agent}` has {} hooks; choose one with `--hook`",
                            hooks.len()
                        ),
                    }
                }
            };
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
            let outcome = harness.call(patch, hook, input, options)?.outcome().await;
            harness.flush().await;
            println!("{}", serde_json::to_string_pretty(&outcome)?);
            Ok(())
        }
        Command::Agents => {
            println!("image {}", runtime.image);
            let patches = runtime
                .patches
                .iter()
                .map(|(name, patch)| (format!("patch {name}"), patch));
            for (name, patch) in runtime
                .agents
                .iter()
                .map(|(name, patch)| (name.clone(), patch))
                .chain(patches)
            {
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

/// Connects to each MCP server the runner names, or only `name`'s.
async fn login(runner: &RunnerConfig, image: &Image, name: Option<&str>) -> anyhow::Result<()> {
    let mut remotes: Vec<(String, Arc<dyn Remote>)> = runner
        .implementations
        .iter()
        .map(|(interface, transport)| {
            let server = McpServer::new(transport.clone()).with_browser(runner.browser.clone());
            (interface.clone(), Arc::new(server) as Arc<dyn Remote>)
        })
        .collect();
    for (instance, config) in runner.instance_config(image)? {
        for (profile, remote) in config.implementations {
            remotes.push((format!("{instance}/{profile}"), remote));
        }
    }
    remotes.retain(|(label, _)| name.is_none_or(|name| name == label));
    anyhow::ensure!(
        !remotes.is_empty(),
        "the runner implements no {} with an MCP server",
        name.map_or_else(|| "interface".to_owned(), |name| format!("`{name}`"))
    );
    let mut failed = 0;
    for (label, remote) in remotes {
        match remote.connect(&Scope::Runner).await {
            Ok(_) => eprintln!("{label}: connected to {}", remote.describe()),
            Err(error) => {
                failed += 1;
                eprintln!("{label}: {}: {error:#}", remote.describe());
            }
        }
    }
    anyhow::ensure!(failed == 0, "{failed} server(s) failed");
    Ok(())
}

/// Writes `interface` into the source at `config`, for the tools of the
/// server implementing `name`.
async fn import(
    runner: &RunnerConfig,
    config: &std::path::Path,
    name: &str,
    interface: &str,
    dry_run: bool,
) -> anyhow::Result<()> {
    let transport = runner
        .implementation(name)
        .with_context(|| format!("the runner implements no `{name}` with an MCP server"))?;
    let server = McpServer::new(transport).with_browser(runner.browser.clone());
    let origin = server.describe();
    let offers = server
        .connect(&Scope::Runner)
        .await
        .with_context(|| format!("connecting to {origin}"))?
        .tools()
        .await
        .with_context(|| format!("listing the tools of {origin}"))?;
    let text = std::fs::read_to_string(config)
        .with_context(|| format!("reading `{}`", config.display()))?;
    let imported = ivconfig::import(&text, config, interface, &origin, &offers)?;
    for note in &imported.notes {
        eprintln!("{note}");
    }
    if dry_run {
        println!("{}", imported.interface);
        return Ok(());
    }
    std::fs::write(config, &imported.text)
        .with_context(|| format!("writing `{}`", config.display()))?;
    eprintln!(
        "{} interface `{interface}` in `{}` ({} of {} tools)",
        if imported.created { "added" } else { "updated" },
        config.display(),
        imported.tools,
        offers.len(),
    );
    Ok(())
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
            Message::User { content, images } => {
                eprintln!("[{agent}] user: {content}");
                for image in images {
                    eprintln!("[{agent}] user: [{image:?}]");
                }
            }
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
