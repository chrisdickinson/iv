//! The `Command` interface's implementation: runs allowlisted commands in a
//! workspace directory, e.g. so an agent can check that its edits build.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::group::Group;
use crate::interface::{Provided, Request};
use crate::jobs;
use crate::world::ToolImpl;

/// The most bytes of each output stream `run` returns, split between the
/// stream's start and end, where compilers and test runners put the details
/// and the summary.
const OUTPUT_LIMIT: usize = 24 * 1024;

/// The `Command` interface's binding and configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The directory commands run in; the runner's root by default.
    #[serde(default = "crate::tools::here")]
    root: PathBuf,
    /// The prefixes a command must start with, e.g. `"cargo check"`.
    allow: Vec<String>,
    #[serde(default = "default_timeout_secs")]
    timeout_secs: u64,
}

fn default_timeout_secs() -> u64 {
    300
}

#[derive(Clone, Debug)]
struct CommandConfig {
    root: PathBuf,
    /// The argument prefixes a command must start with, e.g.
    /// `["cargo", "check"]`.
    allow: Vec<Vec<String>>,
    timeout: Duration,
}

pub fn provide(request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
    let settings: Settings = request.config()?;
    let config = CommandConfig {
        root: request.resolve(&settings.root),
        allow: settings
            .allow
            .iter()
            .map(|prefix| prefix.split_whitespace().map(str::to_owned).collect())
            .collect(),
        timeout: Duration::from_secs(settings.timeout_secs),
    };
    anyhow::ensure!(
        config.allow.iter().all(|prefix| !prefix.is_empty()),
        "`allow` has an empty prefix, which would allow every command"
    );
    let run = Arc::new(Run(config));
    Ok(request
        .tools
        .iter()
        .filter(|&&tool| tool == "run")
        .map(|&tool| Provided {
            name: tool.to_owned(),
            parameters: Schema::object([("args", Schema::array(Schema::string()))]),
            returns: returns(),
            implementation: run.clone(),
        })
        .collect())
}

struct Run(CommandConfig);

#[async_trait]
impl ToolImpl for Run {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let args: Vec<String> = serde_json::from_value(arguments["args"].clone())?;
        let Some((program, rest)) = args.split_first() else {
            anyhow::bail!("`args` is empty");
        };
        if !self.0.allow.iter().any(|prefix| args.starts_with(prefix)) {
            // The verdict comes first: echoing a long command (e.g. a
            // heredoc) buries it, and models then assume the command ran.
            let allowed = self
                .0
                .allow
                .iter()
                .map(|prefix| format!("`{}`", prefix.join(" ")))
                .collect::<Vec<_>>()
                .join(", ");
            let instead = instead(program, rest);
            anyhow::bail!(
                "refused, nothing ran: `{program}` with these arguments is not an allowed \
                 command. Commands must start with one of: {allowed}. {instead}"
            );
        }
        let (mut child, mut group) = Group::spawn(
            tokio::process::Command::new(program)
                .args(rest)
                .current_dir(&self.0.root)
                .env("CARGO_TERM_COLOR", "never")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;
        // Both streams also go to the job's output as they arrive, so a
        // detached run's progress can be read before it ends.
        let sink = jobs::output();
        let stdout = drain(child.stdout.take(), sink.clone());
        let stderr = drain(child.stderr.take(), sink);
        let run = async {
            let (stdout, stderr) = tokio::try_join!(stdout, stderr)?;
            anyhow::Ok((child.wait().await?, stdout, stderr))
        };
        let (status, stdout, stderr) = tokio::time::timeout(self.0.timeout, run)
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {:?}", self.0.timeout))??;
        group.exited();
        let mut result = json!({
            "stdout": clip(&stdout),
            "stderr": clip(&stderr),
        });
        // A process killed by a signal has no status.
        if let Some(status) = status.code() {
            result["status"] = json!(status);
        }
        Ok(result)
    }
}

/// Reads `stream` to its end, copying each chunk to `sink`.
pub(crate) async fn drain(
    stream: Option<impl AsyncRead + Unpin>,
    sink: Option<Arc<jobs::Output>>,
) -> std::io::Result<Vec<u8>> {
    let mut all = Vec::new();
    let Some(mut stream) = stream else {
        return Ok(all);
    };
    let mut chunk = [0; 8192];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(all);
        }
        if let Some(sink) = &sink {
            sink.write(&chunk[..read]);
        }
        all.extend_from_slice(&chunk[..read]);
    }
}

/// What `run` returns, and `Shell`'s `bash`.
pub(crate) fn returns() -> Schema {
    Schema::try_from(json!({
        "type": "object",
        "properties": {
            "status": {"type": "integer"},
            "stdout": {"type": "string"},
            "stderr": {"type": "string"},
        },
        "required": ["stdout", "stderr"],
        "additionalProperties": false,
    }))
    .expect("the run result schema is valid")
}

/// Names the tool that does what a refused shell `program` was likely for:
/// models reach for shell tools out of habit, and naming the replacement
/// saves a turn of guessing.
fn instead(program: &str, args: &[String]) -> &'static str {
    match program {
        "grep" | "rg" | "ag" | "ack" => "To search files, use `search`.",
        "cat" | "head" | "tail" | "less" | "wc" => {
            "To read files, use `read_file` (with `offset` and `limit` for part of one)."
        }
        "sed" | "awk" | "perl" | "python" | "python3" if !args.iter().any(|arg| arg == "-i") => {
            "To read part of a file, use `read_file` with `offset` and `limit`; to change \
             one, use `edit_file`."
        }
        "sed" | "awk" | "perl" | "python" | "python3" | "tee" => {
            "To change files, use `edit_file` or `write_file`."
        }
        "ls" | "find" | "tree" | "fd" => "To list files, use `list_dir` or `search`.",
        "rm" | "mv" | "cp" | "mkdir" | "touch" => {
            "Use `write_file` and `delete_file` to create and remove files."
        }
        _ => "Use the file tools for anything involving files.",
    }
}

/// Returns `bytes` as text, eliding its middle if it exceeds `OUTPUT_LIMIT`.
pub(crate) fn clip(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= OUTPUT_LIMIT {
        return text.into_owned();
    }
    let half = OUTPUT_LIMIT / 2;
    let head = text.floor_char_boundary(half);
    let tail = text.ceil_char_boundary(text.len() - half);
    format!(
        "{}\n[… {} bytes elided …]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_instead_names_the_file_tool() {
        let args = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(instead("grep", &args(&["-n", "x"])).contains("`search`"));
        assert!(instead("sed", &args(&["-n", "1,5p", "f"])).contains("`read_file`"));
        assert!(instead("sed", &args(&["-i", "", "s/a/b/", "f"])).contains("`edit_file`"));
        assert!(instead("make", &args(&[])).contains("file tools"));
    }
}
