//! The iv command line.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand};
use indexmap::IndexMap;
use ivagent::mcp::McpServer;
use ivagent::mcp::oauth::SystemBrowser;
use ivagent::{
    AgentEvent, ConversationStore, ExportInstance, FactoryBinding, Image, MemoryStore,
    PATCH_INTERFACE, Registry, Remote, Runtime, Scope, Services,
};
use ivconfig::{Config, RunnerConfig};
use ivcore::{CallOptions, HarnessHandle, SessionId, TreeStore};
use ivllm::Message;
use ivstore::PgStore;
use tokio::sync::broadcast;

mod nvim;
mod serve;

/// How long an exit waits for instances to be cleaned up.
const CLOSING: Duration = Duration::from_secs(30);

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
        /// The exported profile new sessions talk to.
        #[arg(long, default_value = "chat")]
        profile: String,
    },
    /// Calls an exported profile's patch once and prints the outcome as
    /// JSON. Messages are echoed to stderr as they arrive.
    Call {
        /// The profile, or `patch:<name>` for one of the runner's patches.
        profile: String,
        /// The hook input, as JSON.
        input: String,
        /// The hook to enter through; the patch's only hook by default.
        #[arg(long)]
        hook: Option<String>,
        /// Continues a session, resuming its agents' inactive conversations.
        #[arg(long, conflicts_with = "new_session")]
        session: Option<SessionId>,
        /// Starts a session, so later calls can continue it with
        /// `--session`. Sessions appear in the TUI.
        #[arg(long)]
        new_session: bool,
    },
    /// Lists the image's exported profiles, and the runner's own patches
    /// (`patch:<name>`), with their input and output interfaces.
    Patches,
    /// Connects to the runner's MCP servers now, authorizing any that use
    /// OAuth, rather than when an agent first uses them.
    Login {
        /// Only servers implementing this interface, or the profile at this
        /// address, `<instance>/<profile>`, or making this world's instances.
        name: Option<String>,
    },
    /// Connects to an MCP server the runner names and writes an interface
    /// for its tools into `--config`, or updates the one already there.
    Import {
        /// An interface the runner implements, or a profile's address,
        /// `<instance>/<profile>`.
        name: String,
        /// The interface to write; `name`, or the profile's name, by
        /// default.
        #[arg(long)]
        interface: Option<String>,
        /// Adds this tool; may be given more than once. Otherwise an
        /// interface that lists tools keeps to those, and one that doesn't
        /// gets every tool the server offers.
        #[arg(long = "tool")]
        tools: Vec<String>,
        /// Prints the interface instead of writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Serves the built-in tools of a directory (`ReadFs`, `WriteFs`,
    /// `Command`, `Shell`) over MCP, from inside a VM a factory made. It
    /// takes no harness or runner. Whoever can reach it can run anything.
    Serve {
        /// The directory the tools work in.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Serves streamable HTTP at `/mcp` on this address, rather than
        /// stdio, e.g. `0.0.0.0:8080`.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Runs this with `sh` in `--root` when AWS validates a new MicroVM
        /// image, which it does in a VM of its own. AWS then has what the
        /// command read at hand when a VM starts, rather than fetching it on
        /// first use. The image fails to build if the command does.
        #[arg(long, requires = "listen")]
        warm: Option<String>,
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

    let command = cli.command.unwrap_or(Command::Tui {
        profile: "chat".to_owned(),
    });
    if matches!(command, Command::Tui { .. }) && !cli.no_nvim {
        nvim::exec();
    }
    if let Command::Serve { root, listen, warm } = command {
        return serve::run(root, listen, warm).await;
    }
    // Before building, since the source may not build until the interface
    // is there.
    if let Command::Import {
        name,
        interface,
        tools,
        dry_run,
    } = &command
    {
        let mut runner = RunnerConfig::load_for(&cli.runner, ivtui::INTERFACES)?;
        runner.browser = Arc::new(SystemBrowser { announce: true });
        let interface = interface
            .as_deref()
            .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name));
        return import(&runner, &cli.config, name, interface, tools, *dry_run).await;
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

    let mut runner = RunnerConfig::load_for(&cli.runner, ivtui::INTERFACES)?;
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
    let factories = runner.factories();
    let mut builtin = Registry::builtin();
    ivscript::register(&mut builtin);
    let runtime = runner.link(&image, &services, &builtin, &factories)?;
    tracing::info!(image = %runtime.image, "linked");

    match command {
        Command::Build { .. }
        | Command::Login { .. }
        | Command::Import { .. }
        | Command::Serve { .. } => {
            unreachable!("handled before connecting")
        }
        Command::Tui { profile: patch } => {
            check(&factories).await?;
            let triggers = runner.triggers(&runtime)?;
            anyhow::ensure!(
                runtime.exports.profiles().contains_key(&patch),
                "the image exports no profile `{patch}` for the TUI to talk to; add one, \
                 e.g. `export {{ profile {patch} \"patch:assistant\" }}`"
            );
            // One instance of the exported world for the TUI's run.
            let export = runtime.instantiate(&harness);
            let own = runtime.runner.as_ref();
            let own = own.map(|patches| patches.instantiate(&harness));
            let result = ivtui::run(ivtui::Options {
                harness: harness.clone(),
                store,
                events: events.subscribe(),
                export: export.clone(),
                runner: own.clone(),
                patch,
                triggers,
            })
            .await;
            if let Some(own) = own {
                own.dispose();
            }
            close(export, &runtime, &harness).await;
            result
        }
        Command::Call {
            profile: name,
            input,
            hook,
            session,
            new_session,
        } => {
            let own = name.strip_prefix(PATCH_INTERFACE);
            let (world, name) = match own {
                Some(patch) => (runtime.runner.as_ref(), patch),
                None => (Some(&runtime.exports), name.as_str()),
            };
            let world = world.context("the runner declares no patches")?;
            let patch = world.profiles().get(name).with_context(|| match own {
                Some(_) => format!("the runner declares no patch `{name}`"),
                None => format!("the image exports no profile `{name}`"),
            })?;
            let hook: ivcore::NodeId = match hook {
                Some(hook) => hook.as_str().into(),
                None => {
                    let hooks: Vec<_> = patch.hooks().map(|(hook, _)| hook.clone()).collect();
                    match hooks.as_slice() {
                        [hook] => hook.clone(),
                        _ => anyhow::bail!(
                            "profile `{name}`'s patch has {} hooks; choose one with `--hook`",
                            hooks.len()
                        ),
                    }
                }
            };
            let input: serde_json::Value =
                serde_json::from_str(&input).context("parsing input as JSON")?;
            anyhow::ensure!(
                own.is_none() || (session.is_none() && !new_session),
                "a session talks to a profile the image exports, not to a patch of the runner's"
            );
            let session = match session {
                Some(session) => Some(session),
                None if new_session => {
                    let title = title(&input);
                    Some(store.create_session(name, &title).await?)
                }
                None => None,
            };
            if let Some(session) = session {
                eprintln!("session {session}");
            }
            check(&factories).await?;
            tokio::spawn(echo(events.subscribe()));
            let options = CallOptions {
                session,
                caller: None,
            };
            // A fresh instance of the exported world for each call.
            let export = world.instantiate(&harness);
            let call = export.call(name, hook, input, options)?;
            let root = call.root();
            let mut outcome = std::pin::pin!(call.outcome());
            // Tools are in process groups of their own, so ctrl-c at the
            // terminal reaches only ivcli.
            let (outcome, interrupted) = tokio::select! {
                outcome = &mut outcome => (outcome, false),
                _ = tokio::signal::ctrl_c() => {
                    harness.cancel(root);
                    (outcome.await, true)
                }
            };
            close(export, &runtime, &harness).await;
            println!("{}", serde_json::to_string_pretty(&outcome)?);
            anyhow::ensure!(!interrupted, "interrupted");
            Ok(())
        }
        Command::Patches => {
            println!("image {}", runtime.image);
            let exported = runtime.exports.profiles().iter();
            let own = runtime.runner.iter().flat_map(|own| own.profiles());
            let exported = exported.map(|(name, patch)| (name.clone(), patch));
            let own = own.map(|(name, patch)| (format!("{PATCH_INTERFACE}{name}"), patch));
            for (name, patch) in exported.chain(own) {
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

/// Disposes `export` and every instance made for it, then saves what's left
/// to save. Cleaning up may call patches (a lifecycle's `dispose`), so an exit waits
/// [`CLOSING`] for it, and no longer.
async fn close(export: Arc<ExportInstance>, runtime: &Runtime, harness: &HarnessHandle) {
    export.dispose();
    // It holds the instances it was passed, which the runtime waits for.
    drop(export);
    if tokio::time::timeout(CLOSING, runtime.close())
        .await
        .is_err()
    {
        eprintln!("some instances weren't cleaned up within {CLOSING:?}");
    }
    harness.flush().await;
}

/// Checks each factory, so one that can't make instances is known
/// before an agent needs one.
async fn check(factories: &IndexMap<String, FactoryBinding>) -> anyhow::Result<()> {
    let checks = factories.iter().map(|(name, binding)| async move {
        let factory = &binding.factory;
        factory
            .check()
            .await
            .with_context(|| format!("factory `{name}`, {}, isn't ready", factory.describe()))
    });
    futures::future::try_join_all(checks).await?;
    Ok(())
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
    let mut instances = runner.instance_config(image)?;
    if let Some(own) = runner.image()? {
        instances.extend(runner.own_instance_config(&own)?);
    }
    for (instance, config) in instances {
        for (profile, remote) in config.implementations {
            remotes.push((format!("{instance}/{profile}"), remote));
        }
    }
    remotes.retain(|(label, _)| name.is_none_or(|name| name == label));
    let mut factories = runner.factories();
    factories.retain(|factory, _| name.is_none_or(|name| name == factory));
    anyhow::ensure!(
        !remotes.is_empty() || !factories.is_empty(),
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
    for (name, binding) in &factories {
        let factory = &binding.factory;
        match factory.check().await {
            Ok(()) => eprintln!("{name}: {} is ready", factory.describe()),
            Err(error) => {
                failed += 1;
                eprintln!("{name}: {}: {error:#}", factory.describe());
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
    tools: &[String],
    dry_run: bool,
) -> anyhow::Result<()> {
    let transport = runner
        .implementation(name)?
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
    let imported = ivconfig::import(&text, config, interface, &origin, &offers, tools)?;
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
