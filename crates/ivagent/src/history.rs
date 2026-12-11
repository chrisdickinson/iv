//! The `history` interface: reads and searches the transcript a tool call
//! was made in.
//!
//! Inside a patch an intercept calls, that's the transcript of the
//! intercepted call, so a classifier can judge a call against what led up to
//! it; elsewhere it's the caller's own. A transcript is its session's, every
//! conversation in it, if the call has a session, and otherwise the
//! conversation of the agent that made the call. A call from a patch's Call
//! Action, outside any conversation, has an empty history.
//!
//! Entries are numbered from 0, oldest first. System prompts are left out.

use std::sync::Arc;

use async_trait::async_trait;
use ivcore::{ActionContext, Schema};
use ivllm::Message;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::interface::{Provided, Request};
use crate::link::WorldContext;
use crate::middleware;
use crate::store::ConversationStore;
use crate::tools::patch::Agents;
use crate::world::ToolImpl;

/// The interface's name.
pub const HISTORY_INTERFACE: &str = "history";

/// The most characters of one entry's text a result holds.
const ENTRY_LIMIT: usize = 4000;
/// How many entries `read` and `search` return by default, and at most.
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;

/// One entry of a transcript, as the tools return it.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    index: usize,
    agent: Option<String>,
    role: &'static str,
    text: String,
}

impl Line {
    fn to_json(&self, limit: usize) -> Value {
        let mut value = json!({
            "index": self.index,
            "role": self.role,
            "text": clip(&self.text, limit),
        });
        if let Some(agent) = &self.agent {
            value["agent"] = json!(agent);
        }
        value
    }
}

/// Renders `message` as one line of text: a reply with its tool calls, or a
/// tool's result under its name.
fn render(message: &Message) -> Option<(&'static str, String)> {
    let text = match message {
        Message::System { .. } => return None,
        Message::User { content, images } if images.is_empty() => content.clone(),
        Message::User { content, images } => format!("{content}\n[{} image(s)]", images.len()),
        Message::Assistant {
            content,
            tool_calls,
            ..
        } => {
            let mut text = content.clone();
            for call in tool_calls {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("→ {}({})", call.name, call.arguments));
            }
            text
        }
        Message::Tool {
            name,
            content,
            error,
            ..
        } => format!("{name} {}: {content}", if *error { "failed" } else { "→" }),
    };
    Some((message.role(), text))
}

/// Returns at most `limit` characters of `text`, marking what's cut.
fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}… [{} more bytes]", &text[..at], text.len() - at),
    }
}

/// Implements `history` against a runtime's agents and conversation store.
pub(crate) fn provide(
    request: &Request<'_>,
    runtime: WorldContext<'_>,
) -> anyhow::Result<Vec<Provided>> {
    let history = Arc::new(History {
        agents: runtime.agents.clone(),
        store: runtime.services.store.clone(),
    });
    let integer = || json!({"type": "integer"});
    let mut provided = Vec::new();
    for &tool in request.tools {
        let (parameters, implementation): (Value, Arc<dyn ToolImpl>) = match tool {
            "read" => (
                json!({
                    "type": "object",
                    "properties": {"offset": integer(), "limit": integer()},
                }),
                Arc::new(Read(history.clone())),
            ),
            "search" => (
                json!({
                    "type": "object",
                    "properties": {"pattern": {"type": "string"}, "limit": integer()},
                    "required": ["pattern"],
                }),
                Arc::new(Search(history.clone())),
            ),
            _ => continue,
        };
        provided.push(Provided {
            name: tool.to_owned(),
            parameters: Schema::try_from(parameters)?,
            returns: Schema::try_from(json!({
                "type": "object",
                "properties": {
                    "total": {"type": "integer"},
                    "entries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "index": {"type": "integer"},
                                "role": {"type": "string"},
                                "text": {"type": "string"},
                                "agent": {"type": "string"},
                            },
                            "required": ["index", "role", "text"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["total", "entries"],
                "additionalProperties": false,
            }))?,
            implementation,
        });
    }
    Ok(provided)
}

struct History {
    agents: Arc<Agents>,
    store: Arc<dyn ConversationStore>,
}

impl History {
    /// Returns the transcript `ctx`'s call is about.
    async fn lines(&self, ctx: &ActionContext) -> anyhow::Result<Vec<Line>> {
        let ctx = middleware::intercepted_context(&self.agents, ctx).unwrap_or_else(|| ctx.clone());
        let messages: Vec<(Option<String>, Message)> = match ctx.session {
            Some(session) => self
                .store
                .transcript(session)
                .await?
                .into_iter()
                .map(|entry| (Some(entry.agent), entry.message))
                .collect(),
            None => match self.store.started_by(ctx.record).await? {
                Some(conversation) => self
                    .store
                    .messages(conversation)
                    .await?
                    .into_iter()
                    .map(|message| (None, message))
                    .collect(),
                None => Vec::new(),
            },
        };
        Ok(messages
            .iter()
            .filter_map(|(agent, message)| {
                let (role, text) = render(message)?;
                Some((agent.clone(), role, text))
            })
            .enumerate()
            .map(|(index, (agent, role, text))| Line {
                index,
                agent,
                role,
                text,
            })
            .collect())
    }
}

#[derive(Deserialize)]
struct ReadArgs {
    offset: Option<usize>,
    limit: Option<usize>,
}

/// `read`: entries from `offset`, or the newest ones without it.
struct Read(Arc<History>);

#[async_trait]
impl ToolImpl for Read {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let args: ReadArgs = serde_json::from_value(arguments)?;
        let lines = self.0.lines(ctx).await?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let start = args
            .offset
            .unwrap_or_else(|| lines.len().saturating_sub(limit))
            .min(lines.len());
        let entries: Vec<Value> = lines[start..]
            .iter()
            .take(limit)
            .map(|line| line.to_json(ENTRY_LIMIT))
            .collect();
        Ok(json!({"total": lines.len(), "entries": entries}))
    }
}

#[derive(Deserialize)]
struct SearchArgs {
    pattern: String,
    limit: Option<usize>,
}

/// `search`: the newest entries matching a regular expression, oldest
/// first.
struct Search(Arc<History>);

#[async_trait]
impl ToolImpl for Search {
    async fn invoke(&self, ctx: &ActionContext, arguments: Value) -> anyhow::Result<Value> {
        let args: SearchArgs = serde_json::from_value(arguments)?;
        let pattern = Regex::new(&args.pattern)?;
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let lines = self.0.lines(ctx).await?;
        let matched: Vec<&Line> = lines
            .iter()
            .filter(|line| pattern.is_match(&line.text))
            .collect();
        let entries: Vec<Value> = matched[matched.len().saturating_sub(limit)..]
            .iter()
            .map(|line| line.to_json(ENTRY_LIMIT))
            .collect();
        Ok(json!({"total": matched.len(), "entries": entries}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ivllm::ToolCall;

    #[test]
    fn test_render_shows_calls_and_results() {
        let call = Message::Assistant {
            content: "Cleaning up.".into(),
            reasoning: None,
            tool_calls: vec![ToolCall {
                id: "1".into(),
                name: "bash".into(),
                arguments: json!({"command": "rm -rf target"}),
            }],
            native: None,
        };
        assert_eq!(
            render(&call).unwrap().1,
            r#"Cleaning up.
→ bash({"command":"rm -rf target"})"#
        );
        let result = Message::Tool {
            call_id: "1".into(),
            name: "bash".into(),
            content: "denied".into(),
            error: true,
        };
        assert_eq!(
            render(&result).unwrap(),
            ("tool", "bash failed: denied".into())
        );
        assert!(render(&Message::system("hi")).is_none());
    }

    #[test]
    fn test_clip_counts_characters() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert_eq!(clip("héllo", 2), "hé… [3 more bytes]");
    }
}
