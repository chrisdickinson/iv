//! The `Neovim` interface's implementation: drives the Neovim the harness runs
//! inside, over its RPC socket (`$NVIM`, which Neovim sets in its
//! terminals). Each tool is a Lua chunk run with `nvim_exec_lua`, taking its
//! arguments and returning its result as JSON, so the only MessagePack
//! spoken here is one request and its response.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use rmpv::Value as Pack;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use ivagent::interface::{Provided, Request};
use ivagent::{Registry, ToolImpl};

/// How long a call may take, connecting included. Neovim answers between
/// its own work, which is quick unless it's blocked on the user (e.g. at a
/// prompt), and then it shouldn't hold the agent up.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The `Neovim` interface's binding and configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The directory relative paths resolve against; the runner's root by
    /// default.
    #[serde(default = "crate::here")]
    root: PathBuf,
    /// Neovim's RPC address: a socket path, or `host:port`. `$NVIM` if
    /// unset, read at each call.
    #[serde(default)]
    socket: Option<String>,
}

/// Registers the implementation with `registry`.
pub(crate) fn register(registry: &mut Registry) {
    registry.register("Neovim", provide);
}

fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let nvim = Arc::new(Nvim::new(request.resolve(&settings.root), settings.socket));
    let mut provided = Vec::with_capacity(request.tools.len());
    for &tool in request.tools {
        let Some((lua, parameters)) = spec(tool) else {
            continue;
        };
        provided.push(Provided {
            name: tool.to_owned(),
            parameters,
            // Each tool returns what its Lua does.
            returns: Schema::any(),
            implementation: Arc::new(Tool {
                nvim: nvim.clone(),
                lua,
            }),
        });
    }
    Ok(provided)
}

/// A tool's Lua and parameters.
fn spec(tool: &str) -> Option<(&'static str, Schema)> {
    let object = |properties: Value, required: &[&str]| {
        Schema::try_from(json!({
            "type": "object",
            "properties": properties,
            "required": required,
        }))
        .expect("nvim tool schemas are valid")
    };
    let (string, integer, boolean) = (
        json!({"type": "string"}),
        json!({"type": "integer"}),
        json!({"type": "boolean"}),
    );
    Some(match tool {
        "windows" => (WINDOWS, Schema::object([])),
        "open" => (
            OPEN,
            object(
                json!({
                    "path": string, "line": integer, "split": string,
                    "window": integer, "focus": boolean,
                }),
                &["path"],
            ),
        ),
        "focus" => (
            FOCUS,
            object(json!({"window": integer, "tab": integer}), &[]),
        ),
        "move_tab" => (
            MOVE_TAB,
            object(json!({"tab": integer, "to": integer}), &["tab", "to"]),
        ),
        "close" => (CLOSE, object(json!({"window": integer}), &["window"])),
        "read" => (
            READ,
            object(
                json!({
                    "path": string, "window": integer,
                    "offset": integer, "limit": integer,
                }),
                &[],
            ),
        ),
        "annotate" => (
            ANNOTATE,
            object(
                json!({
                    "path": string, "line": integer, "end_line": integer,
                    "message": string, "severity": string,
                }),
                &["path", "line", "message"],
            ),
        ),
        "clear_annotations" => (CLEAR, object(json!({"path": string}), &[])),
        _ => return None,
    })
}

struct Nvim {
    root: PathBuf,
    socket: Option<String>,
}

impl Nvim {
    fn new(root: PathBuf, socket: Option<String>) -> Self {
        // Neovim names buffers by their resolved paths (e.g. `/private/var`
        // for `/var` on macOS), so `relativize` compares against the same.
        let root = root.canonicalize().unwrap_or(root);
        Self { root, socket }
    }
}

struct Tool {
    nvim: Arc<Nvim>,
    lua: &'static str,
}

#[async_trait]
impl ToolImpl for Tool {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        self.call(arguments).await
    }
}

impl Tool {
    async fn call(&self, mut arguments: Value) -> anyhow::Result<Value> {
        let nvim = &self.nvim;
        let address = match &nvim.socket {
            Some(socket) => socket.clone(),
            None => std::env::var("NVIM").map_err(|_| {
                anyhow::anyhow!(
                    "not running inside Neovim: `$NVIM` is unset, so there's no editor to drive"
                )
            })?,
        };
        if let Some(path) = arguments.get_mut("path")
            && let Some(relative) = path.as_str()
        {
            *path = Value::String(nvim.root.join(relative).to_string_lossy().into_owned());
        }
        // Lets `windows` find the terminal this process runs in, which is the
        // harness's when it's one the harness spawned.
        arguments["pid"] = json!(std::process::id());
        let code = format!("{PRELUDE}\n{}", self.lua);
        let arguments = arguments.to_string();
        let call = exec_lua(&address, &code, &arguments);
        let result = tokio::time::timeout(TIMEOUT, call)
            .await
            .map_err(|_| anyhow::anyhow!("Neovim didn't answer within {TIMEOUT:?}"))??;
        let mut result: Value =
            serde_json::from_str(&result).context("Neovim returned something other than JSON")?;
        relativize(&mut result, &nvim.root);
        Ok(result)
    }
}

/// Shortens every `path` under `root` to one relative to it, as the other
/// tools write paths.
fn relativize(value: &mut Value, root: &Path) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match value {
                    Value::String(path) if key == "path" => {
                        if let Ok(relative) = Path::new(path.as_str()).strip_prefix(root) {
                            *path = relative.to_string_lossy().into_owned();
                        }
                    }
                    value => relativize(value, root),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| relativize(item, root)),
        _ => {}
    }
}

// MARK: RPC

/// Runs `code` in the Neovim at `address` with `args` as its one argument,
/// returning the string it returns.
async fn exec_lua(address: &str, code: &str, args: &str) -> anyhow::Result<String> {
    // `nvim --listen` takes a socket path or `host:port`.
    #[cfg(unix)]
    if address.contains('/') || address.parse::<std::net::SocketAddr>().is_err() {
        let stream = tokio::net::UnixStream::connect(address)
            .await
            .with_context(|| format!("connecting to Neovim at `{address}`"))?;
        return request(stream, code, args).await;
    }
    let stream = tokio::net::TcpStream::connect(address)
        .await
        .with_context(|| format!("connecting to Neovim at `{address}`"))?;
    request(stream, code, args).await
}

async fn request<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    code: &str,
    args: &str,
) -> anyhow::Result<String> {
    const MSGID: u32 = 1;
    let message = Pack::Array(vec![
        0.into(),
        MSGID.into(),
        "nvim_exec_lua".into(),
        Pack::Array(vec![code.into(), Pack::Array(vec![args.into()])]),
    ]);
    let mut bytes = Vec::new();
    rmpv::encode::write_value(&mut bytes, &message)?;
    stream.write_all(&bytes).await?;

    // Reads until the response decodes, passing over any notifications.
    let mut buffer = Vec::new();
    let mut start = 0;
    loop {
        let mut cursor = &buffer[start..];
        match rmpv::decode::read_value(&mut cursor) {
            Ok(value) => {
                start = buffer.len() - cursor.len();
                if let Some(result) = response(value, MSGID)? {
                    return Ok(result);
                }
            }
            // Incomplete: read more.
            Err(_) => {
                let mut chunk = [0; 8192];
                let read = stream.read(&mut chunk).await?;
                anyhow::ensure!(read > 0, "Neovim closed the connection without answering");
                buffer.extend_from_slice(&chunk[..read]);
            }
        }
    }
}

/// The result of response `msgid`, or `None` for any other message.
fn response(value: Pack, msgid: u32) -> anyhow::Result<Option<String>> {
    let Pack::Array(parts) = value else {
        anyhow::bail!("Neovim sent a malformed message");
    };
    match parts.as_slice() {
        [kind, id, error, result]
            if kind.as_u64() == Some(1) && id.as_u64() == Some(msgid.into()) =>
        {
            if !error.is_nil() {
                // `[type, message]`.
                let message = match error {
                    Pack::Array(error) => error.get(1).and_then(Pack::as_str).map(str::to_owned),
                    _ => None,
                };
                anyhow::bail!("{}", message.unwrap_or_else(|| error.to_string()));
            }
            Ok(Some(result.as_str().unwrap_or("null").to_owned()))
        }
        _ => Ok(None),
    }
}

// MARK: Lua

/// Decodes the arguments into `a`, with JSON nulls as `nil`, and defines
/// helpers. Each tool returns a table, encoded as JSON for the reply.
const PRELUDE: &str = r#"
local a = vim.json.decode(..., { luanil = { object = true, array = true } })
local api = vim.api
local function fail(message) error(message, 0) end
local function buffer(path)
  local buf = vim.fn.bufadd(path)
  vim.fn.bufload(buf)
  vim.bo[buf].buflisted = true
  return buf
end
local function window(id)
  if not api.nvim_win_is_valid(id) then fail('no window ' .. id .. '; `windows` lists them') end
  return id
end
local function tab(number)
  local handle = api.nvim_list_tabpages()[number]
  if not handle then fail('no tab ' .. number .. '; `windows` lists them') end
  return handle
end
local function target(a)
  if a.window then return api.nvim_win_get_buf(window(a.window)) end
  if a.path then return buffer(a.path) end
  return nil
end
local function run(body) return vim.json.encode(body() or vim.empty_dict()) end
"#;

const WINDOWS: &str = r#"
-- Whether `pid` is `target` or one of its ancestors.
local function holds(pid, target, depth)
  if pid == target then return true end
  if depth > 8 then return false end
  for _, child in ipairs(api.nvim_get_proc_children(pid)) do
    if holds(child, target, depth + 1) then return true end
  end
  return false
end
return run(function()
  local cur_win, cur_tab = api.nvim_get_current_win(), api.nvim_get_current_tabpage()
  local tabs = {}
  for number, handle in ipairs(api.nvim_list_tabpages()) do
    local windows = {}
    for _, win in ipairs(api.nvim_tabpage_list_wins(handle)) do
      if api.nvim_win_get_config(win).relative == '' then
        local buf = api.nvim_win_get_buf(win)
        local kind, name = vim.bo[buf].buftype, api.nvim_buf_get_name(buf)
        local job = vim.b[buf].terminal_job_pid
        windows[#windows + 1] = {
          window = win,
          path = kind == '' and name ~= '' and name or nil,
          kind = kind ~= '' and kind or nil,
          name = kind ~= '' and name ~= '' and name or nil,
          line = api.nvim_win_get_cursor(win)[1],
          modified = vim.bo[buf].modified or nil,
          focused = win == cur_win or nil,
          harness = job and holds(job, a.pid, 0) or nil,
        }
      end
    end
    tabs[#tabs + 1] = { tab = number, current = handle == cur_tab or nil, windows = windows }
  end
  return { tabs = tabs }
end)
"#;

const OPEN: &str = r#"
return run(function()
  local buf = buffer(a.path)
  local from_tab, from_win = api.nvim_get_current_tabpage(), api.nvim_get_current_win()
  local win
  if a.window then
    win = window(a.window)
    api.nvim_win_set_buf(win, buf)
  elseif a.split == 'tab' then
    vim.cmd('tab split')
    win = api.nvim_get_current_win()
    api.nvim_win_set_buf(win, buf)
  elseif a.split == nil or a.split == 'right' or a.split == 'below' then
    win = api.nvim_open_win(buf, false, { split = a.split or 'right', win = from_win })
  else
    fail('`split` is `right`, `below`, or `tab`, not `' .. a.split .. '`')
  end
  if a.line then
    local line = math.max(1, math.min(a.line, api.nvim_buf_line_count(buf)))
    api.nvim_win_set_cursor(win, { line, 0 })
    api.nvim_win_call(win, function() vim.cmd('normal! zz') end)
  end
  if a.focus then
    api.nvim_set_current_win(win)
  elseif a.split ~= 'tab' and api.nvim_get_current_win() ~= from_win then
    api.nvim_set_current_win(from_win)
  end
  return { window = win, tab = api.nvim_tabpage_get_number(api.nvim_win_get_tabpage(win)) }
end)
"#;

const FOCUS: &str = r#"
return run(function()
  if a.window then
    api.nvim_set_current_win(window(a.window))
  elseif a.tab then
    api.nvim_set_current_tabpage(tab(a.tab))
  else
    fail('give `window` or `tab`')
  end
end)
"#;

const MOVE_TAB: &str = r#"
return run(function()
  local current, moving = api.nvim_get_current_tabpage(), tab(a.tab)
  local count = #api.nvim_list_tabpages()
  local to = math.max(1, math.min(a.to, count))
  api.nvim_set_current_tabpage(moving)
  -- `:tabmove N` puts the tab after tab N, counting it where it was.
  vim.cmd('tabmove ' .. (to > a.tab and to or to - 1))
  api.nvim_set_current_tabpage(current)
  return { tab = api.nvim_tabpage_get_number(moving) }
end)
"#;

const CLOSE: &str = r#"
return run(function()
  local win = window(a.window)
  if vim.bo[api.nvim_win_get_buf(win)].modified and #vim.fn.win_findbuf(api.nvim_win_get_buf(win)) == 1 then
    fail('window ' .. a.window .. ' has unsaved changes; leaving it open')
  end
  api.nvim_win_close(win, false)
end)
"#;

const READ: &str = r#"
return run(function()
  local buf = target(a) or api.nvim_get_current_buf()
  local count = api.nvim_buf_line_count(buf)
  local first = math.max(1, a.offset or 1)
  local last = math.min(count, first - 1 + math.min(a.limit or 2000, 2000))
  local numbered = {}
  for i, text in ipairs(api.nvim_buf_get_lines(buf, first - 1, last, false)) do
    numbered[i] = (first - 1 + i) .. ': ' .. text
  end
  local result = {
    path = api.nvim_buf_get_name(buf),
    lines = table.concat(numbered, '\n'),
    total_lines = count,
    modified = vim.bo[buf].modified or nil,
  }
  local from, to = api.nvim_buf_get_mark(buf, '<'), api.nvim_buf_get_mark(buf, '>')
  if from[1] > 0 then result.selection = { from = from[1], to = to[1] } end
  local win = a.window or vim.fn.bufwinid(buf)
  if win > 0 then result.cursor = api.nvim_win_get_cursor(win)[1] end
  return result
end)
"#;

const ANNOTATE: &str = r#"
return run(function()
  local buf = buffer(a.path)
  local ns = api.nvim_create_namespace('iv')
  local severity = vim.diagnostic.severity[(a.severity or 'info'):upper()]
  if not severity then fail('`severity` is `error`, `warn`, `info`, or `hint`') end
  local count = api.nvim_buf_line_count(buf)
  local line = math.max(1, math.min(a.line, count))
  local diagnostics = vim.diagnostic.get(buf, { namespace = ns })
  diagnostics[#diagnostics + 1] = {
    lnum = line - 1,
    end_lnum = math.max(line, math.min(a.end_line or line, count)) - 1,
    col = 0,
    message = a.message,
    severity = severity,
    source = 'iv',
  }
  vim.diagnostic.set(ns, buf, diagnostics)
  return { annotations = #diagnostics }
end)
"#;

const CLEAR: &str = r#"
return run(function()
  local ns = api.nvim_create_namespace('iv')
  vim.diagnostic.reset(ns, a.path and buffer(a.path) or nil)
end)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// A headless Neovim listening on a socket, killed on drop.
    struct Headless {
        child: std::process::Child,
        dir: PathBuf,
    }

    impl Headless {
        /// Starts one, or returns `None` if `nvim` isn't installed.
        fn start() -> Option<Self> {
            let dir = std::env::temp_dir().join(format!("iv-nvim-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let socket = dir.join("sock");
            let child = std::process::Command::new("nvim")
                .args(["--headless", "--clean", "--listen"])
                .arg(&socket)
                .stdin(std::process::Stdio::null())
                .spawn()
                .ok()?;
            for _ in 0..100 {
                if socket.exists() {
                    return Some(Self { child, dir });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("nvim didn't listen");
        }

        fn tool(&self, name: &str) -> Tool {
            Tool {
                nvim: Arc::new(Nvim::new(
                    self.dir.clone(),
                    Some(self.dir.join("sock").to_string_lossy().into_owned()),
                )),
                lua: spec(name).unwrap().0,
            }
        }

        async fn call(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
            self.tool(name).call(arguments).await
        }
    }

    impl Drop for Headless {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn tools_drive_a_headless_neovim() {
        let Some(nvim) = Headless::start() else {
            eprintln!("skipped: nvim isn't installed");
            return;
        };
        std::fs::write(nvim.dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();

        let opened = nvim
            .call("open", json!({"path": "a.txt", "line": 2}))
            .await
            .unwrap();
        let window = opened["window"].as_i64().unwrap();
        let listed = nvim.call("windows", json!({})).await.unwrap();
        let windows = &listed["tabs"][0]["windows"];
        let shown = windows
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["window"] == window)
            .unwrap();
        assert_eq!(shown["path"], "a.txt");
        assert_eq!(shown["line"], 2);
        // Focus stayed where it was.
        assert_eq!(shown.get("focused"), None);

        nvim.call(
            "annotate",
            json!({"path": "a.txt", "line": 3, "message": "hm"}),
        )
        .await
        .unwrap();
        let count = nvim
            .call(
                "annotate",
                json!({"path": "a.txt", "line": 1, "message": "ok", "severity": "warn"}),
            )
            .await
            .unwrap();
        assert_eq!(count, json!({"annotations": 2}));
        let bad = nvim
            .call(
                "annotate",
                json!({"path": "a.txt", "line": 1, "message": "x", "severity": "loud"}),
            )
            .await
            .unwrap_err();
        assert!(bad.to_string().contains("`severity`"), "{bad}");
        nvim.call("clear_annotations", json!({})).await.unwrap();

        let read = nvim
            .call("read", json!({"window": window, "offset": 2, "limit": 1}))
            .await
            .unwrap();
        assert_eq!(read["lines"], "2: two");
        assert_eq!(read["path"], "a.txt");
        assert_eq!(read["total_lines"], 3);
        assert_eq!(read["cursor"], 2);

        nvim.call("open", json!({"path": "a.txt", "split": "tab"}))
            .await
            .unwrap();
        nvim.call("move_tab", json!({"tab": 2, "to": 1}))
            .await
            .unwrap();
        nvim.call("focus", json!({"tab": 1})).await.unwrap();
        let listed = nvim.call("windows", json!({})).await.unwrap();
        assert_eq!(listed["tabs"][0]["current"], true);
        assert_eq!(listed["tabs"][0]["windows"].as_array().unwrap().len(), 1);

        nvim.call("close", json!({"window": window})).await.unwrap();
        let gone = nvim
            .call("focus", json!({"window": window}))
            .await
            .unwrap_err();
        assert!(gone.to_string().contains("no window"), "{gone}");
    }

    #[test]
    fn relativize_shortens_paths_under_the_root() {
        let mut value = json!({
            "path": "/work/src/lib.rs",
            "tabs": [{"windows": [{"path": "/elsewhere/x.rs"}, {"path": "/work/a.rs"}]}],
            "name": "/work/not-a-path-key",
        });
        relativize(&mut value, Path::new("/work"));
        assert_eq!(
            value,
            json!({
                "path": "src/lib.rs",
                "tabs": [{"windows": [{"path": "/elsewhere/x.rs"}, {"path": "a.rs"}]}],
                "name": "/work/not-a-path-key",
            })
        );
    }

    #[test]
    fn every_tool_has_a_spec() {
        for tool in [
            "windows",
            "open",
            "focus",
            "move_tab",
            "close",
            "read",
            "annotate",
            "clear_annotations",
        ] {
            assert!(spec(tool).is_some(), "{tool}");
        }
    }
}
