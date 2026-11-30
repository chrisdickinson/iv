//! A profile that runs allowlisted commands in a workspace directory, e.g. so
//! an agent can check that its edits build.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::world::{Tool, ToolImpl, ToolProfile};

/// The most bytes of each output stream `run` returns, split between the
/// stream's start and end, where compilers and test runners put the details
/// and the summary.
const OUTPUT_LIMIT: usize = 24 * 1024;

#[derive(Clone, Debug)]
pub struct CommandConfig {
    /// The directory commands run in.
    pub root: PathBuf,
    /// The argument prefixes a command must start with, e.g.
    /// `["cargo", "check"]`.
    pub allow: Vec<Vec<String>>,
    pub timeout: Duration,
}

pub fn profile(name: &str, config: CommandConfig) -> ToolProfile {
    let allowed = config
        .allow
        .iter()
        .map(|prefix| format!("`{}`", prefix.join(" ")))
        .collect::<Vec<_>>()
        .join(", ");
    ToolProfile {
        name: name.to_owned(),
        instructions: Some(format!(
            "`run` runs a command in the workspace root. Commands must start with one of: \
             {allowed}."
        )),
        tools: vec![Tool {
            definition: ToolDefinition {
                name: "run".to_owned(),
                description: format!(
                    "Runs a command without a shell and returns its exit status and output. \
                     Allowed prefixes: {allowed}."
                ),
                parameters: Schema::object([(
                    "args",
                    Schema::array(Schema::string()).describe(
                        "The program and its arguments, one per item, e.g. \
                         [\"cargo\", \"check\", \"--workspace\"].",
                    ),
                )]),
            },
            implementation: Arc::new(Run(config)),
        }],
    }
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
        let child = tokio::process::Command::new(program)
            .args(rest)
            .current_dir(&self.0.root)
            .env("CARGO_TERM_COLOR", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = tokio::time::timeout(self.0.timeout, child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {:?}", self.0.timeout))??;
        Ok(json!({
            "status": output.status.code(),
            "stdout": clip(&output.stdout),
            "stderr": clip(&output.stderr),
        }))
    }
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
fn clip(bytes: &[u8]) -> String {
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
