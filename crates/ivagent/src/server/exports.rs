//! An image's exports as an MCP server's tools, for other harnesses and other
//! MCP clients.
//!
//! It's a client of the [`Host`] like any other, so what holds for one holds
//! here: whose instances and sessions a request can reach is up to its
//! [`Identity`]. Each `tools/call` makes an export instance and calls into it,
//! and the instance closes once the call is answered or given up on.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use ivcore::{NodeId, RecordId, Schema};
use ivllm::{ConversationId, Message, Part};
use serde_json::{Value, json};

use crate::address::Side;
use crate::mcp::RpcError;
use crate::mcp::server::{Handler, Progress, tool_result};
use crate::tools::patch::returned;

use super::protocol::{CreateInstance, Lifetime, Notice, Profile, StartCall, Welcome};
use super::{Client, Host, Identity, Notices};

/// What the connection to the host, and the calls it makes, are named.
const NAME: &str = "mcp";

/// How much of what a model has written a progress notification's `message`
/// shows, in bytes. It's sent again each time there's more.
const SHOWN: usize = 1000;

/// The image's exports, for whoever a request is from.
pub(super) struct Exports {
    host: Arc<Host>,
    identity: Identity,
}

/// A hook of an exported profile, as a tool.
struct Tool<'a> {
    name: String,
    profile: &'a str,
    hook: &'a NodeId,
    patch: &'a Profile,
}

/// Returns a tool for each hook of each exported profile: the profile's
/// name, with the hook's if it has several.
fn tools(welcome: &Welcome) -> impl Iterator<Item = Tool<'_>> {
    welcome.image_profiles.iter().flat_map(|(profile, patch)| {
        patch.hooks.keys().map(move |hook| Tool {
            name: match patch.hooks.len() {
                1 => profile.clone(),
                _ => format!("{profile}_{hook}"),
            },
            profile,
            hook,
            patch,
        })
    })
}

impl Tool<'_> {
    /// Returns the tool as `tools/list` has it. It returns what a patch tool
    /// does (see [`crate::agent::returns`]), with the terminals named.
    fn list(&self) -> Value {
        let Self {
            name,
            profile,
            hook,
            patch,
        } = self;
        let mut tool = json!({
            "name": name,
            "description": patch.descriptions.get(*hook).cloned().unwrap_or_else(|| {
                format!("Calls `{profile}` through its `{hook}` hook.")
            }),
            "inputSchema": patch.hooks[*hook],
        });
        // One without terminals returns nothing.
        if !patch.terminals.is_empty() {
            let terminals = patch.terminals.keys().map(|id| json!(id)).collect();
            let outputs = patch.terminals.values().cloned().collect();
            let returns = Schema::object([
                ("terminal", ivcore::schema::Kind::Enum(terminals).into()),
                ("output", Schema::any_of(outputs)),
            ]);
            tool["outputSchema"] = json!(returns);
        }
        tool
    }
}

impl Exports {
    pub(super) fn new(host: Arc<Host>, identity: Identity) -> Self {
        Self { host, identity }
    }

    async fn connect(&self) -> anyhow::Result<(Client, Notices)> {
        self.host.connect(self.identity.clone(), NAME).await
    }

    async fn run(&self, mut params: Value, progress: Option<Progress>) -> anyhow::Result<Value> {
        // Dropping the client, once it's answered or when whoever asked hangs
        // up, closes the instance and cancels what's running in it.
        let (client, mut notices) = self.connect().await?;
        let name = params["name"].as_str().unwrap_or_default();
        let tool = tools(client.welcome())
            .find(|tool| tool.name == name)
            .ok_or_else(|| RpcError {
                code: -32602,
                message: format!("there's no tool `{name}`"),
            })?;
        let (profile, hook) = (tool.profile.to_owned(), tool.hook.clone());
        let lifetime = Lifetime::Connection;
        let instance = client.request(CreateInstance { lifetime }).await?;
        let call = StartCall {
            instance: instance.info.instance,
            side: Side::Image,
            profile: profile.clone(),
            hook,
            input: match params.get_mut("arguments") {
                Some(arguments) => arguments.take(),
                None => json!({}),
            },
            session: None,
            caller: Some(NAME.to_owned()),
        };
        let root = match client.request(call).await {
            Ok(root) => root,
            // Arguments that don't fit are for the model that wrote them to see.
            Err(error) => {
                let error = match error.downcast::<RpcError>() {
                    Ok(error) => anyhow::anyhow!(error.message),
                    Err(error) => error,
                };
                return Ok(tool_result(Err(error)));
            }
        };
        let mut telling = progress.map(|progress| Telling::new(progress, root));
        loop {
            let notice = notices.recv().await.context("the harness stopped")?;
            match notice {
                Notice::Ended {
                    root: ended,
                    outcome,
                    ..
                } if ended == root => return Ok(tool_result(returned(profile, outcome))),
                notice => {
                    if let Some(telling) = &mut telling {
                        telling.hear(notice);
                    }
                }
            }
        }
    }
}

#[async_trait]
impl Handler for Exports {
    fn name(&self) -> &str {
        "iv"
    }

    async fn list(&self, _params: Value) -> anyhow::Result<Value> {
        let (client, _notices) = self.connect().await?;
        let tools: Vec<_> = tools(client.welcome()).map(|tool| tool.list()).collect();
        Ok(json!({"tools": tools}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        self.run(params, None).await
    }

    async fn call_telling(&self, params: Value, progress: Progress) -> anyhow::Result<Value> {
        self.run(params, Some(progress)).await
    }
}

// MARK: Progress

/// Tells a client what models write while its call runs.
struct Telling {
    progress: Progress,
    /// The call's Root Frame.
    root: RecordId,
    /// Each part of the message each conversation's model is writing.
    writing: HashMap<(ConversationId, Part), Written>,
    /// How many bytes it has told of, which only grows.
    told: usize,
}

/// Part of a message being written.
#[derive(Default)]
struct Written {
    /// How long it is.
    len: usize,
    /// The end of it, at most [`SHOWN`] bytes.
    shown: String,
}

impl Written {
    fn push(&mut self, text: &str) {
        self.len += text.len();
        self.shown.push_str(text);
        let excess = self.shown.len().saturating_sub(SHOWN);
        self.shown.drain(..self.shown.ceil_char_boundary(excess));
    }
}

impl Telling {
    fn new(progress: Progress, root: RecordId) -> Self {
        Self {
            progress,
            root,
            writing: HashMap::new(),
            told: 0,
        }
    }

    fn hear(&mut self, notice: Notice) {
        match notice {
            Notice::Delta {
                conversation,
                root,
                agent,
                part,
                at,
                text,
                ..
            } => self.tell((conversation, part), root, &agent, at, &text),
            // Deltas stop short of a message's end, and a provider that doesn't
            // stream sends none.
            Notice::Message {
                conversation,
                root,
                agent,
                message:
                    Message::Assistant {
                        content, reasoning, ..
                    },
                ..
            } => {
                let reasoning = reasoning.unwrap_or_default();
                for (part, text) in [(Part::Reasoning, reasoning), (Part::Content, content)] {
                    let key = (conversation, part);
                    let at = self.writing.get(&key).map_or(0, |written| written.len);
                    if let Some(rest) = text.get(at..) {
                        self.tell(key, root, &agent, at, rest);
                    }
                    self.writing.remove(&key);
                }
            }
            _ => {}
        }
    }

    /// Tells the client that `text` comes `at` bytes into what's being
    /// written: `message` shows a person where it's got to, and `_meta` has just
    /// what's new, to put together.
    fn tell(
        &mut self,
        key: (ConversationId, Part),
        root: RecordId,
        agent: &str,
        at: usize,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        let written = self.writing.entry(key).or_default();
        // Another message, or it missed some.
        if at != written.len {
            *written = Written {
                len: at,
                shown: String::new(),
            };
        }
        written.push(text);
        let cut = if written.len > written.shown.len() {
            "…"
        } else {
            ""
        };
        let shown = &written.shown;
        let message = if root == self.root {
            format!("{cut}{shown}")
        } else {
            format!("{agent}: {cut}{shown}")
        };
        self.told += text.len();
        let (conversation, part) = key;
        let delta = json!({
            "agent": agent,
            "conversation": conversation,
            "part": part,
            "at": at,
            "text": text,
        });
        self.progress
            .tell(self.told, &message, json!({"iv/delta": delta}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_what_was_written_shows_its_end_in_whole_characters() {
        let mut written = Written::default();
        written.push("start");
        assert_eq!((written.len, written.shown.as_str()), (5, "start"));
        written.push(&"é".repeat(SHOWN));
        assert_eq!(written.len, 5 + 2 * SHOWN);
        assert_eq!(written.shown, "é".repeat(SHOWN / 2));
        written.push("x");
        assert_eq!(written.shown, format!("{}x", "é".repeat(SHOWN / 2 - 1)));
    }
}
