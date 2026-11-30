//! A file system profile, confined to one directory: the profile's substrate.
//! It reads and searches; given `write`, it also creates and edits files.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use ivllm::ToolDefinition;
use serde_json::{Value, json};

use crate::world::{Tool, ToolImpl, ToolProfile};

/// The most bytes `read_file` returns.
const READ_LIMIT: usize = 256 * 1024;
/// The most entries `list_dir` returns.
const LIST_LIMIT: usize = 500;
/// The most matching lines `search` returns.
const MATCH_LIMIT: usize = 200;
/// The longest matching line `search` returns, in characters.
const LINE_LIMIT: usize = 240;

#[derive(Clone, Debug, Default)]
pub struct FsConfig {
    /// The directory the tools are confined to.
    pub root: PathBuf,
    /// Whether to offer `write_file` and `edit_file`.
    pub write: bool,
    /// Prepended to each tool's name, so profiles over different roots can
    /// share a world.
    pub prefix: String,
}

pub fn profile(name: &str, config: FsConfig) -> ToolProfile {
    let FsConfig {
        root,
        write,
        prefix,
    } = config;
    let tool = |name: &str| format!("{prefix}{name}");
    let substrate = Arc::new(Substrate { root });
    let path = || {
        Schema::object([(
            "path",
            Schema::string().describe("A path relative to the workspace root; `.` is the root."),
        )])
    };
    let mut tools = vec![
        Tool {
            definition: ToolDefinition {
                name: tool("list_dir"),
                description: "Lists a workspace directory. Directories end in `/`.".to_owned(),
                parameters: path(),
            },
            implementation: Arc::new(ListDir(substrate.clone())),
        },
        Tool {
            definition: ToolDefinition {
                name: tool("read_file"),
                description: "Reads a UTF-8 file from the workspace, or a range of its lines."
                    .to_owned(),
                parameters: Schema::try_from(json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "A path relative to the workspace root.",
                        },
                        "offset": {
                            "type": "integer",
                            "description": "The first line to read, counting from 1.",
                        },
                        "limit": {
                            "type": "integer",
                            "description": "How many lines to read.",
                        },
                    },
                    "required": ["path"],
                }))
                .expect("the read_file schema is valid"),
            },
            implementation: Arc::new(ReadFile(substrate.clone())),
        },
        Tool {
            definition: ToolDefinition {
                name: tool("search"),
                description: "Searches workspace files for lines matching a regular expression, \
                              skipping files ignored by git. Returns `path:line: text` for each \
                              match."
                    .to_owned(),
                parameters: Schema::try_from(json!({
                    "type": "object",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "A regular expression (Rust syntax), e.g. `fn \\w+_status`.",
                        },
                        "path": {
                            "type": "string",
                            "description": "A file or directory to search; defaults to the root.",
                        },
                    },
                    "required": ["pattern"],
                }))
                .expect("the search schema is valid"),
            },
            implementation: Arc::new(Search(substrate.clone())),
        },
    ];
    let mut instructions = format!(
        "`{}`, `{}`, and `{}` read a directory. Paths are relative to its root. Prefer `{}` to \
         find code over reading files one by one.",
        tool("list_dir"),
        tool("read_file"),
        tool("search"),
        tool("search"),
    );
    if write {
        instructions.push_str(&format!(
            " `{}` replaces exact text in a file; `{}` creates or overwrites one; `{}` removes \
             one. Read a file before editing it.",
            tool("edit_file"),
            tool("write_file"),
            tool("delete_file"),
        ));
        tools.extend([
            Tool {
                definition: ToolDefinition {
                    name: tool("write_file"),
                    description: "Creates or overwrites a workspace file, creating parent \
                                  directories as needed."
                        .to_owned(),
                    parameters: Schema::object([
                        (
                            "path",
                            Schema::string().describe("A path relative to the workspace root."),
                        ),
                        (
                            "content",
                            Schema::string().describe("The file's complete new contents."),
                        ),
                    ]),
                },
                implementation: Arc::new(WriteFile(substrate.clone())),
            },
            Tool {
                definition: ToolDefinition {
                    name: tool("edit_file"),
                    description: "Replaces `old_text` with `new_text` in a workspace file. \
                                  `old_text` must appear exactly once, matching the file \
                                  character for character, including indentation."
                        .to_owned(),
                    parameters: Schema::object([
                        (
                            "path",
                            Schema::string().describe("A path relative to the workspace root."),
                        ),
                        (
                            "old_text",
                            Schema::string().describe(
                                "Text copied exactly from the file, with enough surrounding \
                                 lines to be unique.",
                            ),
                        ),
                        (
                            "new_text",
                            Schema::string().describe("The replacement; empty deletes it."),
                        ),
                    ]),
                },
                implementation: Arc::new(EditFile(substrate.clone())),
            },
            Tool {
                definition: ToolDefinition {
                    name: tool("delete_file"),
                    description: "Deletes a workspace file. Directories are left alone.".to_owned(),
                    parameters: Schema::object([(
                        "path",
                        Schema::string().describe("A path relative to the workspace root."),
                    )]),
                },
                implementation: Arc::new(DeleteFile(substrate)),
            },
        ]);
    }
    ToolProfile {
        name: name.to_owned(),
        instructions: Some(instructions),
        tools,
    }
}

struct Substrate {
    root: PathBuf,
}

impl Substrate {
    async fn root(&self) -> anyhow::Result<PathBuf> {
        tokio::fs::canonicalize(&self.root)
            .await
            .with_context(|| format!("workspace root `{}` is unavailable", self.root.display()))
    }

    /// Resolves an existing `path` against the root, rejecting paths that
    /// escape it.
    async fn resolve(&self, path: &str) -> anyhow::Result<PathBuf> {
        let root = self.root().await?;
        let Ok(candidate) = tokio::fs::canonicalize(root.join(path.trim_start_matches('/'))).await
        else {
            let (root, missing) = (root.clone(), path.to_owned());
            let similar = tokio::task::spawn_blocking(move || similar(&root, &missing))
                .await
                .unwrap_or_default();
            if similar.is_empty() {
                anyhow::bail!("no such path `{path}`");
            }
            anyhow::bail!("no such path `{path}`; similar: `{}`", similar.join("`, `"));
        };
        anyhow::ensure!(
            candidate.starts_with(&root),
            "`{path}` is outside the workspace"
        );
        Ok(candidate)
    }

    /// Resolves a `path` that may not exist yet, creating its parent
    /// directories. Rejects `..` and paths whose parent escapes the root
    /// (e.g. through a symlink).
    async fn resolve_new(&self, path: &str) -> anyhow::Result<PathBuf> {
        let relative = Path::new(path.trim_start_matches('/'));
        anyhow::ensure!(
            relative
                .components()
                .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
            "`{path}` must be relative to the workspace root, without `..`"
        );
        let file_name = relative
            .file_name()
            .with_context(|| format!("`{path}` does not name a file"))?;
        let root = self.root().await?;
        let parent = root.join(relative.parent().unwrap_or(Path::new("")));
        tokio::fs::create_dir_all(&parent).await?;
        let parent = tokio::fs::canonicalize(&parent).await?;
        anyhow::ensure!(
            parent.starts_with(&root),
            "`{path}` is outside the workspace"
        );
        Ok(parent.join(file_name))
    }
}

fn str_argument<'v>(arguments: &'v Value, name: &str) -> &'v str {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn path_argument(arguments: &Value) -> &str {
    arguments.get("path").and_then(Value::as_str).unwrap_or(".")
}

struct ListDir(Arc<Substrate>);

#[async_trait]
impl ToolImpl for ListDir {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = self.0.resolve(path_argument(&arguments)).await?;
        let mut reader = tokio::fs::read_dir(&path).await?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.next_entry().await? {
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().await?.is_dir() {
                name.push('/');
            }
            entries.push(name);
        }
        entries.sort();
        let truncated = entries.len() > LIST_LIMIT;
        entries.truncate(LIST_LIMIT);
        Ok(json!({"entries": entries, "truncated": truncated}))
    }
}

struct ReadFile(Arc<Substrate>);

#[async_trait]
impl ToolImpl for ReadFile {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = self.0.resolve(path_argument(&arguments)).await?;
        let mut bytes = tokio::fs::read(&path).await?;
        let truncated = bytes.len() > READ_LIMIT;
        bytes.truncate(READ_LIMIT);
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            // Truncation may split a character; keep the valid prefix.
            Err(error) if truncated => {
                let valid = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes)?
            }
            Err(_) => anyhow::bail!("`{}` is not UTF-8 text", display(&path)),
        };
        let offset = arguments.get("offset").and_then(Value::as_u64);
        let limit = arguments.get("limit").and_then(Value::as_u64);
        if offset.is_some() || limit.is_some() {
            let total = text.lines().count();
            let start = usize::try_from(offset.unwrap_or(1).max(1))? - 1;
            let count = limit.map_or(Ok(usize::MAX), usize::try_from)?;
            let lines: Vec<&str> = text.lines().skip(start).take(count).collect();
            let end = start + lines.len();
            return Ok(Value::String(format!(
                "[lines {}-{end} of {total}]\n{}",
                start + 1,
                lines.join("\n")
            )));
        }
        if truncated {
            Ok(Value::String(format!(
                "{text}\n[truncated at {READ_LIMIT} bytes]"
            )))
        } else {
            Ok(Value::String(text))
        }
    }
}

struct Search(Arc<Substrate>);

#[async_trait]
impl ToolImpl for Search {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let pattern = regex::Regex::new(str_argument(&arguments, "pattern"))?;
        let root = self.0.root().await?;
        let start = self.0.resolve(path_argument(&arguments)).await?;
        // Walking and reading are blocking; keep them off the runtime.
        let matches = tokio::task::spawn_blocking(move || search(&root, &start, &pattern)).await?;
        if matches.is_empty() {
            return Ok(Value::String("no matches".to_owned()));
        }
        let mut text = matches.join("\n");
        if matches.len() == MATCH_LIMIT {
            text.push_str(&format!(
                "\n[stopped at {MATCH_LIMIT} matches; narrow the pattern or path]"
            ));
        }
        Ok(Value::String(text))
    }
}

/// Returns up to `MATCH_LIMIT` lines under `start` matching `pattern`, as
/// `path:line: text` with paths relative to `root`.
fn search(root: &Path, start: &Path, pattern: &regex::Regex) -> Vec<String> {
    let mut matches = Vec::new();
    let walk = ignore::WalkBuilder::new(start)
        .sort_by_file_path(Path::cmp)
        .build();
    for entry in walk.flatten() {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        // Binary and non-UTF-8 files are skipped.
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
        for (index, line) in text.lines().enumerate() {
            if !pattern.is_match(line) {
                continue;
            }
            let line = match line.char_indices().nth(LINE_LIMIT) {
                Some((end, _)) => format!("{}…", &line[..end]),
                None => line.to_owned(),
            };
            matches.push(format!(
                "{}:{}: {}",
                relative.display(),
                index + 1,
                line.trim()
            ));
            if matches.len() == MATCH_LIMIT {
                return matches;
            }
        }
    }
    matches
}

struct WriteFile(Arc<Substrate>);

#[async_trait]
impl ToolImpl for WriteFile {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = str_argument(&arguments, "path");
        let content = str_argument(&arguments, "content");
        let resolved = self.0.resolve_new(path).await?;
        tokio::fs::write(&resolved, content).await?;
        Ok(Value::String(format!(
            "wrote {} bytes to `{path}`",
            content.len()
        )))
    }
}

struct EditFile(Arc<Substrate>);

#[async_trait]
impl ToolImpl for EditFile {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = str_argument(&arguments, "path");
        let old = str_argument(&arguments, "old_text");
        let new = str_argument(&arguments, "new_text");
        anyhow::ensure!(!old.is_empty(), "`old_text` is empty");
        let resolved = self.0.resolve(path).await?;
        let text = tokio::fs::read_to_string(&resolved).await?;
        match text.matches(old).count() {
            0 => anyhow::bail!(
                "`old_text` does not appear in `{path}`; read the file and copy the text exactly"
            ),
            1 => {}
            count => anyhow::bail!(
                "`old_text` appears {count} times in `{path}`; include more surrounding lines"
            ),
        }
        tokio::fs::write(&resolved, text.replacen(old, new, 1)).await?;
        Ok(Value::String(format!("edited `{path}`")))
    }
}

struct DeleteFile(Arc<Substrate>);

#[async_trait]
impl ToolImpl for DeleteFile {
    async fn invoke(&self, _ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let path = str_argument(&arguments, "path");
        let resolved = self.0.resolve(path).await?;
        anyhow::ensure!(
            !tokio::fs::metadata(&resolved).await?.is_dir(),
            "`{path}` is a directory"
        );
        tokio::fs::remove_file(&resolved).await?;
        Ok(Value::String(format!("deleted `{path}`")))
    }
}

fn display(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The most suggestions a missing path's error lists.
const SIMILAR_LIMIT: usize = 5;

/// Returns existing paths like `path`, which doesn't exist: models misremember
/// a path's version suffix or skip a directory (e.g. `kdl-4.0.0/src` for
/// `index.crates.io-…/kdl-6.7.1/src`). Candidates share the first missing
/// component's name up to its first digit and sit in the deepest existing
/// directory or one level below it; each keeps the rest of `path` if that
/// exists under it.
fn similar(root: &Path, path: &str) -> Vec<String> {
    let components: Vec<_> = Path::new(path.trim_start_matches('/'))
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    let Some(found) = (0..components.len()).find(|&depth| {
        !root
            .join(components[..=depth].iter().collect::<PathBuf>())
            .exists()
    }) else {
        return Vec::new();
    };
    let dir: PathBuf = root.join(components[..found].iter().collect::<PathBuf>());
    let stem = components[found]
        .split(|c: char| c.is_ascii_digit())
        .next()
        .unwrap_or_default()
        .trim_end_matches(['-', '_', '.'])
        .to_lowercase();
    if stem.len() < 2 {
        return Vec::new();
    }
    let rest: PathBuf = components[found + 1..].iter().collect();
    let entries = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    let mut candidates = entries(&dir);
    let below: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.is_dir())
        .flat_map(|candidate| entries(candidate))
        .collect();
    candidates.extend(below);
    let mut similar: Vec<String> = candidates
        .into_iter()
        .filter(|candidate| {
            candidate
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.to_lowercase().starts_with(&stem))
        })
        .map(|candidate| {
            let full = candidate.join(&rest);
            let shown = if full.exists() { full } else { candidate };
            shown
                .strip_prefix(root)
                .unwrap_or(&shown)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    similar.sort();
    similar.truncate(SIMILAR_LIMIT);
    similar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_similar_finds_other_versions_one_level_down() {
        let root = std::env::temp_dir().join(format!("iv-fs-similar-{}", std::process::id()));
        std::fs::create_dir_all(root.join("index/kdl-6.7.1/src")).unwrap();
        std::fs::create_dir_all(root.join("index/serde-1.0.0")).unwrap();
        assert_eq!(similar(&root, "kdl-4.0.0/src"), ["index/kdl-6.7.1/src"]);
        assert_eq!(similar(&root, "index/kdl-4.0.0"), ["index/kdl-6.7.1"]);
        assert!(similar(&root, "index/zstd-1.0.0").is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
