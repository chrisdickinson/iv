//! The iv command line.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use ivagent::mcp::McpServer;
use ivagent::mcp::oauth::SystemBrowser;
use ivagent::server::Identity;
use ivagent::server::protocol::{InstanceRef, Lifetime};
use ivagent::{AgentEvent, ExportInstance, Image, PATCH_INTERFACE, Remote, Runtime, Scope};
use ivconfig::RunnerConfig;
use ivcore::{Authority, CallOptions, HarnessHandle, Principal, SessionId};
use ivllm::Message;
use ivsrv::{CLOSING, LIMIT, Source};
use tokio::sync::broadcast;

use crate::remote::Using;

mod loans;
mod nvim;
mod own;
mod remote;

#[derive(Parser)]
#[command(version, about = "An agent harness.")]
struct Cli {
    #[command(flatten)]
    source: Source,
    /// Where logs go; the TUI owns the terminal.
    #[arg(long, env = "IV_LOG", default_value = "iv.log")]
    log: PathBuf,
    /// Opens the TUI here rather than in Neovim. Started outside Neovim on
    /// a terminal, the TUI opens in a new `nvim`, in a terminal window, so
    /// the `nvim` tools have an editor to drive. With `--server`, that's only
    /// if `tui.kdl` lends it a Neovim.
    #[arg(long, env = "IV_NO_NVIM", value_parser = clap::builder::FalseyValueParser::new())]
    no_nvim: bool,
    /// The TUI's own harness: a runner of patches that work on the prompt, run
    /// here even with `--server`. By default, `tui.kdl` beside `--runner`, if
    /// it's there.
    #[arg(long, env = "IV_TUI", value_name = "PATH")]
    tui: Option<PathBuf>,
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
        /// Connects to the harness `ivsrv serve` runs at this address rather
        /// than running one, e.g. `http://127.0.0.1:4100`, or `https://` if it's
        /// on another machine.
        #[arg(long, env = "IV_SERVER", value_name = "URL")]
        server: Option<String>,
        /// Leaves work running on the server after quitting, for up to this
        /// many hours or the server's own limit. Quitting says how to return
        /// to it.
        #[arg(long, value_name = "HOURS", requires = "server")]
        detach: Option<u64>,
        /// Returns to an instance left running on the server.
        #[arg(
            long,
            value_name = "INSTANCE",
            requires = "server",
            conflicts_with = "detach"
        )]
        attach: Option<String>,
    },
    /// Lists your instances on a server, with what's running in them.
    Instances {
        /// The address `ivsrv serve` runs at.
        #[arg(long, env = "IV_SERVER", value_name = "URL")]
        server: String,
        /// Closes this one instead, cancelling what's running in it.
        #[arg(long, value_name = "INSTANCE")]
        close: Option<String>,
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
    /// OAuth, rather than when an agent first uses them. With `--server`, logs
    /// in to that harness instead.
    Login {
        /// Only servers implementing this interface, or the profile at this
        /// address, `<instance>/<profile>`, or making this world's instances.
        name: Option<String>,
        /// The address of a harness people log in to, e.g.
        /// `https://iv.example.com`.
        #[arg(long, value_name = "URL", conflicts_with = "name")]
        server: Option<String>,
        /// What the harness's login provider calls ivcli, if the harness
        /// doesn't say.
        #[arg(long, value_name = "ID", requires = "server")]
        client_id: Option<String>,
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
        server: std::env::var("IV_SERVER")
            .ok()
            .filter(|url| !url.is_empty()),
        detach: None,
        attach: None,
    });
    let own = own::Source::new(cli.tui, &cli.source.deployed.runner, cli.source.memory);
    let drives_nvim = match &command {
        Command::Tui { server: None, .. } => true,
        // A server's own tools drive the Neovim it runs in, if any, not this one.
        Command::Tui {
            server: Some(server),
            ..
        } => own.lends_nvim(server),
        _ => false,
    };
    if drives_nvim && !cli.no_nvim {
        nvim::exec();
    }
    let command = match command {
        Command::Tui {
            profile,
            server: Some(server),
            detach,
            attach,
        } => {
            let using = match (attach, detach) {
                (Some(instance), _) => Using::Existing(instance.into()),
                (None, Some(hours)) => Using::New(Lifetime::Detached {
                    seconds: Some(hours.saturating_mul(3600)),
                }),
                (None, None) => Using::New(Lifetime::Connection),
            };
            return own
                .with(async |own| remote::tui(&server, own, profile, using).await)
                .await;
        }
        Command::Instances { server, close } => {
            return remote::instances(&server, close.map(InstanceRef::from)).await;
        }
        Command::Login {
            server: Some(server),
            client_id,
            ..
        } => return remote::login(&server, client_id).await,
        command => command,
    };
    // Before building, since the source may not build until the interface
    // is there.
    if let Command::Import {
        name,
        interface,
        tools,
        dry_run,
    } = &command
    {
        let mut runner = cli.source.runner()?;
        runner.browser = Arc::new(SystemBrowser { announce: true });
        let interface = interface
            .as_deref()
            .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name));
        return import(
            &runner,
            &cli.source.config,
            name,
            interface,
            tools,
            *dry_run,
        )
        .await;
    }
    let image = cli.source.image()?;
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

    let mut runner = cli.source.runner()?;
    if let Command::Login { name, .. } = &command {
        runner.browser = Arc::new(SystemBrowser { announce: true });
        return login(&runner, &image, name.as_deref()).await;
    }
    let loaded = cli.source.load(&image, runner).await?;

    match command {
        Command::Build { .. }
        | Command::Login { .. }
        | Command::Import { .. }
        | Command::Instances { .. } => {
            unreachable!("handled before loading")
        }
        Command::Tui { profile, .. } => {
            let host = loaded.host(LIMIT).await?;
            let connected = host.connect(Identity::local(), "ivtui").await?;
            let using = Using::New(Lifetime::Connection);
            let result = own
                .with(async |own| remote::run(connected, own, profile, using, None).await)
                .await;
            if !host.shutdown(CLOSING).await {
                eprintln!("some instances weren't cleaned up within {CLOSING:?}");
            }
            result.map(drop)
        }
        Command::Call {
            profile: name,
            input,
            hook,
            session,
            new_session,
        } => {
            loaded.check().await?;
            let ivsrv::Harness {
                handle: harness,
                runtime,
                store,
                events,
                ..
            } = loaded;
            let own = name.strip_prefix(PATCH_INTERFACE);
            let (world, name) = match own {
                Some(patch) => (runtime.exports.runner(), patch),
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
                    let owner = Principal::local();
                    Some(store.create_session(&owner, name, &title).await?.id)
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
                authority: Authority {
                    actor: Principal::local(),
                    ..Authority::default()
                },
            };
            // A fresh instance of the exported world for each call.
            let export = runtime.instantiate_minting(&harness, Principal::local())?;
            let call = match own {
                // It has one, as the runner declares the patch.
                Some(_) => export
                    .runner()
                    .context("the runner declares no patches")?
                    .call(name, hook, input, options)?,
                None => export.call(name, hook, input, options)?,
            };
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
            let runtime = loaded.runtime;
            println!("image {}", runtime.image);
            let exported = runtime.exports.profiles().iter();
            let own = runtime.exports.runner().into_iter();
            let own = own.flat_map(|own| own.profiles());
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

/// Closes `export` and every instance made for it, then saves what's left
/// to save. Cleaning up may call patches (a lifecycle's `dispose`), so an exit waits
/// [`CLOSING`] for it, and no longer.
async fn close(export: Arc<ExportInstance>, runtime: &Runtime, harness: &HarnessHandle) {
    let closing = async {
        export.close().await;
        runtime.close().await;
    };
    if tokio::time::timeout(CLOSING, closing).await.is_err() {
        eprintln!("some instances weren't cleaned up within {CLOSING:?}");
    }
    harness.flush().await;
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
        match remote.connect(&Scope::Owner(Principal::local())).await {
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
        .connect(&Scope::Owner(Principal::local()))
        .await
        .with_context(|| format!("connecting to {origin}"))?
        .tools()
        .await
        .with_context(|| format!("listing the tools of {origin}"))?;
    let text = std::fs::read_to_string(config)
        .with_context(|| format!("reading `{}`", config.display()))?;
    let imported = ivconfig::import(
        &text,
        config,
        ivtui::INTERFACES,
        interface,
        &origin,
        &offers,
        tools,
    )?;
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
