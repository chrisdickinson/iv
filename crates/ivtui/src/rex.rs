//! The `Rex` and `RexCommand` interfaces' implementations: drive the Rex
//! session the harness runs in, over its server's socket. (Rex is a terminal
//! and multiplexer; it sets `$REX_BLOCK` and `$REX_SERVER` in each pane.)
//!
//! Rex calls a tab a window and a pane a block. Panes are named to the model
//! by the end of their block's id, which is looked up among the session's own
//! panes at each call, so no tool reaches another session.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use ivagent::interface::{Provided, Request};
use ivagent::{Registry, ToolImpl};
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};

use self::socket::Connection;

mod socket;

/// How many lines of a pane are read by default, and at most.
const LINES: usize = 100;
const MAX_LINES: usize = 2000;

/// The most bytes of the end of a pane's output that lines are taken from.
const TAIL_BYTES: u64 = 256 * 1024;

/// How many characters of a block's id name its pane.
const ID: usize = 8;

/// How long `stop` waits after Ctrl+C before it closes the pane.
const GRACE: Duration = Duration::from_secs(2);

/// What Rex makes a terminal with.
const SHELL: &str = "com.superlogical.terminal.shell";

/// Both interfaces' configuration; `Rex` has only `block` and `server`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The harness's pane, whose session the tools are confined to;
    /// `$REX_BLOCK` if unset, read at each call.
    #[serde(default)]
    block: Option<String>,
    /// The server's address; `$REX_SERVER` if unset, read at each call.
    #[serde(default)]
    server: Option<String>,
    #[serde(default = "crate::here")]
    root: PathBuf,
    /// The prefixes a command must start with, as in `Command`.
    #[serde(default)]
    allow: Vec<String>,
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
        server: settings.server,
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
    server: Option<String>,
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
        let mut session = rex.session().await?;
        let pane = arguments["pane"].as_str().unwrap_or_default();
        let lines = arguments["lines"]
            .as_u64()
            .map_or(LINES, |lines| (lines as usize).min(MAX_LINES));
        match self.kind {
            Kind::Panes => session.describe().await,
            Kind::Read => {
                let block = session.find(pane)?;
                session.read(&block, lines).await
            }
            Kind::Focus => {
                let block = session.find(pane)?;
                session
                    .call("session.focus_block", json!({"block_id": block}))
                    .await?;
                Ok(json!({"focused": pane}))
            }
            Kind::Start => rex.start(&mut session, &arguments).await,
            Kind::Output => {
                let block = rex.started(&session, pane)?;
                session.read(&block, lines).await
            }
            Kind::Stop => {
                let block = rex.started(&session, pane)?;
                session.stop(&block).await
            }
        }
    }
}

impl Rex {
    async fn session(&self) -> anyhow::Result<Session> {
        let setting = |setting: &Option<String>, variable: &str| match setting {
            Some(value) => Ok(value.clone()),
            None => std::env::var(variable).map_err(|_| {
                anyhow::anyhow!(
                    "not running inside Rex: `${variable}` is unset, so there are no panes to use"
                )
            }),
        };
        let own = setting(&self.block, "REX_BLOCK")?;
        let mut rex = Connection::open(&setting(&self.server, "REX_SERVER")?).await?;
        // Looked up each time: its tab may have moved to another session.
        let found = rex
            .call(
                "target.resolve",
                json!({"kinds": ["block"], "queries": [own]}),
            )
            .await?;
        let id = found["results"][0]["target"]["session_id"]
            .as_str()
            .with_context(|| format!("Rex has no pane `{own}`, where the harness should be"))?
            .to_owned();
        // A connection acts on a session only while it's attached to it.
        let mut attached = rex
            .call("session.attach", json!({"session_id": id}))
            .await?;
        let view = attached["view"].take();
        Ok(Session { rex, own, id, view })
    }

    /// The block of `pane`, if `start` opened it.
    fn started(&self, session: &Session, pane: &str) -> anyhow::Result<String> {
        let block = session.find(pane)?;
        anyhow::ensure!(
            self.started.lock().unwrap().contains(&block),
            "pane `{pane}` wasn't opened by `start`, so it's not yours to use"
        );
        Ok(block)
    }

    async fn start(&self, session: &mut Session, arguments: &Value) -> anyhow::Result<Value> {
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
        let label = arguments["label"].as_str().unwrap_or(&args[0]);
        let layout = json!({"block": {
            "flavor": SHELL,
            "label": label,
            "options": {
                "command": args,
                "cwd": root,
                "exit": {"on_completion": false},
            },
        }});
        let split = |direction| {
            json!({
                "anchor_id": session.own,
                "direction": direction,
                "side": "after",
                "layout": layout,
                "focus": false,
            })
        };
        let (method, payload) = match arguments["split"].as_str().unwrap_or("right") {
            "right" => ("session.new_split", split("horizontal")),
            "below" => ("session.new_split", split("vertical")),
            "tab" => (
                "session.new_window",
                json!({"window_label": label, "layout": layout, "focus": false}),
            ),
            other => anyhow::bail!("`split` is `right`, `below` or `tab`, not `{other}`"),
        };
        let created = session.call(method, payload).await?;
        let block = created["block_ids"][0]
            .as_str()
            .with_context(|| format!("Rex's `{method}` returned no pane"))?;
        self.started.lock().unwrap().insert(block.to_owned());
        Ok(json!({"pane": short(block)}))
    }
}

/// The session the harness is in, as `session.attach` gives it, on a
/// connection of its own.
struct Session {
    rex: Connection,
    /// The harness's own block.
    own: String,
    id: String,
    view: Value,
}

impl Session {
    /// The block `pane` names. The harness's own isn't one: reading it
    /// repeats the conversation.
    fn find(&self, pane: &str) -> anyhow::Result<String> {
        named(&self.view, &self.own, pane)
    }

    /// Calls a method on this session.
    async fn call(&mut self, method: &str, mut payload: Value) -> anyhow::Result<Value> {
        payload["session_id"] = json!(self.id);
        self.rex.call(method, payload).await
    }

    /// Calls a terminal's own method.
    async fn terminal(&mut self, block: &str, method: &str, args: Value) -> anyhow::Result<Value> {
        let payload = json!({"block_id": block, "method": method, "args": args});
        self.call("block.method", payload).await
    }

    async fn describe(&mut self) -> anyhow::Result<Value> {
        let view = self.view.take();
        let mut tabs = Vec::new();
        for window in items(&view["windows"]) {
            let mut panes = Vec::new();
            for block in blocks(window) {
                let id = block["block_id"].as_str().unwrap_or_default();
                let mut pane = json!({"pane": short(id), "label": block["label"]});
                if window["focused_block_id"] == block["block_id"] {
                    pane["focused"] = json!(true);
                }
                if id == self.own {
                    pane["harness"] = json!(true);
                } else if let Ok(state) = self.process(id).await {
                    merge(&mut pane, state);
                }
                panes.push(pane);
            }
            tabs.push(json!({
                "tab": window["label"],
                "active": window["window_id"] == view["active_window_id"],
                "panes": panes,
            }));
        }
        Ok(Value::Array(tabs))
    }

    /// The end of a pane's screen and scrollback, and whether it's running.
    async fn read(&mut self, block: &str, lines: usize) -> anyhow::Result<Value> {
        let args = json!({"trim": true, "unwrap": true, "max_bytes": TAIL_BYTES});
        let screen = self.terminal(block, "format", args).await?;
        // Long output comes from its start, so its end is asked for apart.
        let (text, whole) = match (screen["id"].as_u64(), screen["total"].as_u64()) {
            (Some(id), Some(total)) => {
                let text = self.tail(block, id, total).await?;
                (text, false)
            }
            _ => (
                screen["content"].as_str().unwrap_or_default().to_owned(),
                true,
            ),
        };
        let mut result = tail(&text, whole, lines);
        merge(&mut result, self.process(block).await?);
        Ok(result)
    }

    /// The last [`TAIL_BYTES`] of result `id`, which has `total` bytes.
    async fn tail(&mut self, block: &str, id: u64, total: u64) -> anyhow::Result<String> {
        let mut offset = total.saturating_sub(TAIL_BYTES);
        let mut bytes = Vec::new();
        while offset < total {
            let args = json!({"id": id, "offset": offset, "max_bytes": TAIL_BYTES});
            let part = self.terminal(block, "blob_read", args).await?;
            let data = part["data"].as_str().unwrap_or_default();
            anyhow::ensure!(
                !data.is_empty(),
                "Rex returned no more of the pane's output"
            );
            offset += data.len() as u64;
            bytes.push(data.to_owned());
        }
        Ok(bytes.concat())
    }

    /// What a pane is running, or how what it ran ended.
    async fn process(&mut self, block: &str) -> anyhow::Result<Value> {
        let state = self.terminal(block, "process", json!({})).await?;
        if let Some(exit) = state["last_exit"].as_object() {
            return Ok(json!({"exit_status": exit.get("exit_code")}));
        }
        let foreground = &state["foreground"];
        Ok(json!({"running": foreground["name"], "cwd": foreground["cwd"]}))
    }

    /// Interrupts a pane's program, then closes the pane.
    async fn stop(&mut self, block: &str) -> anyhow::Result<Value> {
        let mut state = self.process(block).await?;
        if state.get("exit_status").is_none() {
            // Ctrl+C.
            self.terminal(block, "write", json!({"data": "\u{3}"}))
                .await?;
            let deadline = tokio::time::Instant::now() + GRACE;
            while state.get("exit_status").is_none() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
                state = self.process(block).await?;
            }
        }
        self.call("block.close", json!({"block_id": block})).await?;
        Ok(json!({"closed": true, "exit_status": state["exit_status"]}))
    }
}

// MARK: Views

/// Every block of a window.
fn blocks(window: &Value) -> impl Iterator<Item = &Value> {
    items(&window["layers"]).flat_map(|layer| items(&layer["blocks"]))
}

/// The block of `view` that `pane` names, unless it's `own`, the harness's:
/// reading that repeats the conversation.
fn named(view: &Value, own: &str, pane: &str) -> anyhow::Result<String> {
    let block = items(&view["windows"])
        .flat_map(blocks)
        .filter_map(|block| block["block_id"].as_str())
        .find(|block| short(block) == pane)
        .with_context(|| format!("no pane `{pane}` in this session; it may have closed"))?;
    anyhow::ensure!(block != own, "pane `{pane}` is the one you run in");
    Ok(block.to_owned())
}

/// The last `lines` lines of `text`, which is the `whole` of a pane's output
/// or starts partway through a line.
fn tail(text: &str, whole: bool, lines: usize) -> Value {
    let mut all: Vec<_> = text.trim_end().lines().collect();
    if !whole && !all.is_empty() {
        all.remove(0);
    }
    let skipped = all.len().saturating_sub(lines);
    let mut result = json!({"output": all[skipped..].join("\n")});
    if skipped > 0 || !whole {
        result["earlier_output"] = json!(true);
    }
    result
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

    const OWN: &str = "block:0000-aaaaaaaa";

    #[test]
    fn test_panes_are_the_sessions_and_not_the_harness() {
        let view = json!({"windows": [{"layers": [{"blocks": [
            {"block_id": OWN},
            {"block_id": "block:0000-bbbbbbbb"},
        ]}]}]});
        assert_eq!(
            named(&view, OWN, "bbbbbbbb").unwrap(),
            "block:0000-bbbbbbbb"
        );
        let own = named(&view, OWN, "aaaaaaaa").unwrap_err().to_string();
        assert!(own.contains("the one you run in"), "{own}");
        let other = named(&view, OWN, "cccccccc").unwrap_err().to_string();
        assert!(other.contains("no pane"), "{other}");
    }

    #[test]
    fn test_tail_drops_a_partial_line_and_says_there_is_more() {
        assert_eq!(tail("a\nb\n\n", true, 5), json!({"output": "a\nb"}));
        let more = json!({"output": "b", "earlier_output": true});
        assert_eq!(tail("a\nb", true, 1), more);
        assert_eq!(tail("artial\nb", false, 5), more);
    }
}
