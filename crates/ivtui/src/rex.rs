//! The `Rex` and `RexCommand` interfaces' implementations: drive the Rex
//! session the harness runs in, through the `rex` CLI. (Rex is a terminal
//! and multiplexer; it sets `$REX_BLOCK` in each pane.)
//!
//! A sketch. Rex calls a tab a window and a pane a block. Panes are named to
//! the model by the end of their block's id, which is looked up among the
//! session's own panes at each call, so no tool reaches another session.

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use futures::future::join_all;
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use ivagent::interface::{Provided, Request};
use ivagent::{Registry, ToolImpl};

/// How long one `rex` command may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How many lines of a pane are read by default, and at most.
const LINES: usize = 100;
const MAX_LINES: usize = 2000;

/// How many characters of a block's id name its pane.
const ID: usize = 8;

/// How long `stop` waits after Ctrl+C before it closes the pane.
const GRACE: Duration = Duration::from_secs(2);

/// Both interfaces' bindings and configuration; `Rex` has only `block`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The harness's pane, whose session the tools are confined to;
    /// `$REX_BLOCK` if unset, read at each call.
    #[serde(default)]
    block: Option<String>,
    #[serde(default = "here")]
    root: PathBuf,
    /// The prefixes a command must start with, as in `Command`.
    #[serde(default)]
    allow: Vec<String>,
}

fn here() -> PathBuf {
    PathBuf::from(".")
}

/// Registers the implementations with `registry`.
pub(crate) fn register(registry: &mut Registry) {
    registry
        .register("Rex", provide)
        .register("RexCommand", provide);
}

fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let rex = Arc::new(Rex {
        block: settings.block,
        root: request.resolve(&settings.root),
        allow: settings
            .allow
            .iter()
            .map(|prefix| prefix.split_whitespace().map(str::to_owned).collect())
            .collect(),
        started: Mutex::default(),
    });
    anyhow::ensure!(
        rex.allow.iter().all(|prefix| !prefix.is_empty()),
        "`allow` has an empty prefix, which would allow every command"
    );
    Ok(request
        .tools
        .iter()
        .filter_map(|&tool| {
            let (kind, parameters) = spec(tool)?;
            Some(Provided {
                name: tool.to_owned(),
                parameters,
                returns: Schema::any(),
                implementation: Arc::new(Tool {
                    rex: rex.clone(),
                    kind,
                }),
            })
        })
        .collect())
}

#[derive(Clone, Copy)]
enum Kind {
    Panes,
    Read,
    Focus,
    Start,
    Output,
    Stop,
}

fn spec(tool: &str) -> Option<(Kind, Schema)> {
    let object = |properties: Value, required: &[&str]| {
        Schema::try_from(json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }))
        .expect("rex tool schemas are valid")
    };
    let string = json!({"type": "string"});
    let integer = json!({"type": "integer"});
    let read = json!({"pane": string, "lines": integer});
    Some(match tool {
        "panes" => (Kind::Panes, Schema::object([])),
        "read" => (Kind::Read, object(read, &["pane"])),
        "focus" => (Kind::Focus, object(json!({"pane": string}), &["pane"])),
        "start" => (
            Kind::Start,
            object(
                json!({
                    "args": {"type": "array", "items": {"type": "string"}},
                    "label": string,
                    "split": string,
                }),
                &["args"],
            ),
        ),
        "output" => (Kind::Output, object(read, &["pane"])),
        "stop" => (Kind::Stop, object(json!({"pane": string}), &["pane"])),
        _ => return None,
    })
}

struct Rex {
    block: Option<String>,
    root: PathBuf,
    allow: Vec<Vec<String>>,
    /// The blocks `start` opened: the only ones `output` and `stop` take.
    started: Mutex<HashSet<String>>,
}

struct Tool {
    rex: Arc<Rex>,
    kind: Kind,
}

#[async_trait]
impl ToolImpl for Tool {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let rex = &self.rex;
        let session = rex.session().await?;
        let pane = arguments["pane"].as_str().unwrap_or_default();
        let lines = arguments["lines"]
            .as_u64()
            .map_or(LINES, |lines| (lines as usize).min(MAX_LINES));
        match self.kind {
            Kind::Panes => session.describe().await,
            Kind::Read => read(session.find(pane)?, lines).await,
            Kind::Focus => {
                let block = session.find(pane)?;
                run(&["focus", block]).await?;
                Ok(json!({"focused": pane}))
            }
            Kind::Start => rex.start(&session, &arguments).await,
            Kind::Output => read(rex.started(&session, pane)?, lines).await,
            Kind::Stop => stop(rex.started(&session, pane)?).await,
        }
    }
}

impl Rex {
    async fn session(&self) -> anyhow::Result<Session> {
        let own = match &self.block {
            Some(block) => block.clone(),
            None => std::env::var("REX_BLOCK").map_err(|_| {
                anyhow::anyhow!(
                    "not running inside Rex: `$REX_BLOCK` is unset, so there are no panes to use"
                )
            })?,
        };
        // Asks for the block first: its tab may have moved to another
        // session, and `rex` given a dead `$REX_BLOCK` falls back to
        // whichever session it likes.
        let block = json(&["block", "inspect", &own, "--json"])
            .await
            .context("finding the harness's own pane")?;
        let id = block["session_id"]
            .as_str()
            .context("`rex block inspect` named no session")?
            .to_owned();
        let view = json(&["session", "inspect", &id, "--json"]).await?;
        Ok(Session { own, id, view })
    }

    /// The block of `pane`, if `start` opened it.
    fn started<'s>(&self, session: &'s Session, pane: &str) -> anyhow::Result<&'s str> {
        let block = session.find(pane)?;
        anyhow::ensure!(
            self.started.lock().unwrap().contains(block),
            "pane `{pane}` wasn't opened by `start`, so it's not yours to use"
        );
        Ok(block)
    }

    async fn start(&self, session: &Session, arguments: &Value) -> anyhow::Result<Value> {
        let args: Vec<String> = serde_json::from_value(arguments["args"].clone())?;
        anyhow::ensure!(!args.is_empty(), "`args` is empty");
        if !self.allow.iter().any(|prefix| args.starts_with(prefix)) {
            let allowed: Vec<_> = self
                .allow
                .iter()
                .map(|prefix| format!("`{}`", prefix.join(" ")))
                .collect();
            anyhow::bail!(
                "refused, nothing ran: commands must start with one of: {}",
                allowed.join(", ")
            );
        }
        // Rex starts in the home directory, without an error, if it can't use
        // the one it's given, as with a relative path.
        let root = self
            .root
            .canonicalize()
            .with_context(|| format!("opening `{}`", self.root.display()))?;
        let root = root.to_string_lossy();
        let label = arguments["label"].as_str().unwrap_or(&args[0]);
        let mut command = vec!["run", "-s", &session.id, "-c", &root, "--label", label];
        command.extend(["--keep-open", "--focus=false", "--json"]);
        match arguments["split"].as_str().unwrap_or("right") {
            "tab" => {}
            split @ ("right" | "below") => {
                command.extend(["-b", &session.own, "--split", split]);
            }
            other => anyhow::bail!("`split` is `right`, `below` or `tab`, not `{other}`"),
        }
        command.push("--");
        command.extend(args.iter().map(String::as_str));
        let created = json(&command).await?;
        // A split also returns the pane it split.
        let block = created["block_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|&block| block != session.own)
            .context("`rex run` returned no new pane")?;
        self.started.lock().unwrap().insert(block.to_owned());
        Ok(json!({"pane": short(block)}))
    }
}

/// The session the harness is in, as `rex session inspect` gives it.
struct Session {
    /// The harness's own block.
    own: String,
    id: String,
    view: Value,
}

impl Session {
    /// Each window and its blocks.
    fn windows(&self) -> impl Iterator<Item = (&Value, Vec<&Value>)> {
        items(&self.view["windows"]).map(|window| {
            let blocks = items(&window["layers"])
                .flat_map(|layer| items(&layer["blocks"]))
                .collect();
            (window, blocks)
        })
    }

    /// The block `pane` names. The harness's own isn't one: reading it
    /// repeats the conversation.
    fn find(&self, pane: &str) -> anyhow::Result<&str> {
        let block = self
            .windows()
            .flat_map(|(_, blocks)| blocks)
            .filter_map(|block| block["block_id"].as_str())
            .find(|block| short(block) == pane)
            .with_context(|| format!("no pane `{pane}` in this session; it may have closed"))?;
        anyhow::ensure!(block != self.own, "pane `{pane}` is the one you run in");
        Ok(block)
    }

    async fn describe(&self) -> anyhow::Result<Value> {
        let tabs = self.windows().map(|(window, blocks)| async move {
            let panes = join_all(blocks.into_iter().map(|block| async move {
                let id = block["block_id"].as_str().unwrap_or_default();
                let mut pane = json!({"pane": short(id), "label": block["label"]});
                if window["focused_block_id"] == block["block_id"] {
                    pane["focused"] = json!(true);
                }
                if id == self.own {
                    pane["harness"] = json!(true);
                } else if let Ok(state) = process(id).await {
                    merge(&mut pane, state);
                }
                pane
            }))
            .await;
            json!({
                "tab": window["label"],
                "active": window["window_id"] == self.view["active_window_id"],
                "panes": panes,
            })
        });
        Ok(Value::Array(join_all(tabs).await))
    }
}

// MARK: Panes

/// The end of a pane's screen and scrollback, and whether it's running.
async fn read(block: &str, lines: usize) -> anyhow::Result<Value> {
    let text = run(&["capture", "-b", block, "--trim", "--unwrap"]).await?;
    let all: Vec<_> = text.trim_end().lines().collect();
    let skipped = all.len().saturating_sub(lines);
    let mut result = json!({"output": all[skipped..].join("\n")});
    if skipped > 0 {
        result["earlier_lines"] = json!(skipped);
    }
    merge(&mut result, process(block).await?);
    Ok(result)
}

/// What a pane is running, or how what it ran ended.
async fn process(block: &str) -> anyhow::Result<Value> {
    let state = json(&["block", "call", "-b", block, "process"]).await?;
    if let Some(exit) = state["last_exit"].as_object() {
        return Ok(json!({"exit_status": exit.get("exit_code")}));
    }
    let foreground = &state["foreground"];
    Ok(json!({"running": foreground["name"], "cwd": foreground["cwd"]}))
}

/// Interrupts a pane's program, then closes the pane.
async fn stop(block: &str) -> anyhow::Result<Value> {
    let mut state = process(block).await?;
    if state.get("exit_status").is_none() {
        run(&["send-key", "-b", block, "ctrl+c"]).await?;
        let deadline = tokio::time::Instant::now() + GRACE;
        while state.get("exit_status").is_none() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            state = process(block).await?;
        }
    }
    run(&["block", "close", block]).await?;
    Ok(json!({"closed": true, "exit_status": state["exit_status"]}))
}

// MARK: The CLI

async fn json(args: &[&str]) -> anyhow::Result<Value> {
    serde_json::from_str(&run(args).await?)
        .with_context(|| format!("`rex {}` returned something other than JSON", args[0]))
}

async fn run(args: &[&str]) -> anyhow::Result<String> {
    // Rex puts its CLI on its terminals' `PATH`, and its directory here.
    let program = std::env::var_os("REX_BIN_DIR").map_or_else(
        || PathBuf::from("rex"),
        |dir| PathBuf::from(dir).join("rex"),
    );
    let output = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(TIMEOUT, output)
        .await
        .map_err(|_| anyhow::anyhow!("`rex {}` didn't answer within {TIMEOUT:?}", args[0]))?
        .context("running `rex`")?;
    anyhow::ensure!(
        output.status.success(),
        "`rex {}` failed: {}",
        args[0],
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The end of a block's id; the start is a timestamp its neighbors share.
fn short(block: &str) -> &str {
    &block[block.len().saturating_sub(ID)..]
}

fn merge(into: &mut Value, from: Value) {
    if let (Value::Object(into), Value::Object(from)) = (into, from) {
        into.extend(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session {
            own: "block:0000-aaaaaaaa".into(),
            id: "session:1".into(),
            view: json!({"windows": [{"layers": [{"blocks": [
                {"block_id": "block:0000-aaaaaaaa"},
                {"block_id": "block:0000-bbbbbbbb"},
            ]}]}]}),
        }
    }

    #[test]
    fn test_panes_are_the_sessions_and_not_the_harness() {
        let session = session();
        assert_eq!(session.find("bbbbbbbb").unwrap(), "block:0000-bbbbbbbb");
        let own = session.find("aaaaaaaa").unwrap_err().to_string();
        assert!(own.contains("the one you run in"), "{own}");
        let other = session.find("cccccccc").unwrap_err().to_string();
        assert!(other.contains("no pane"), "{other}");
    }

    #[test]
    fn test_only_started_panes_can_be_stopped() {
        let rex = Rex {
            block: None,
            root: PathBuf::new(),
            allow: Vec::new(),
            started: Mutex::default(),
        };
        let session = session();
        assert!(rex.started(&session, "bbbbbbbb").is_err());
        rex.started
            .lock()
            .unwrap()
            .insert("block:0000-bbbbbbbb".into());
        assert!(rex.started(&session, "bbbbbbbb").is_ok());
    }
}
