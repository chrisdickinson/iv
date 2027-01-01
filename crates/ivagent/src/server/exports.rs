//! Patches as an MCP server's tools: an image's exports, for ivtui, other
//! harnesses and other MCP clients.
//!
//! Each `tools/call` has an export instance of its own, and what's left of it is
//! the session, which the client is given the id of, to continue.
//!
//! For a client that declares MCP's Tasks, a call is a task, which outlasts the
//! connection and the server: the client is given its id at once, and asks how
//! it went. For any other, the call is over once it's answered or given up on.

use std::collections::HashMap;

use anyhow::Context;
use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::schema::Kind;
use ivcore::{CallOutcome, NodeId, RecordId, Schema, SessionId};
use ivllm::{ConversationId, Message, Part};
use serde_json::{Value, json};

use crate::address::Side;
use crate::mcp::RpcError;
use crate::mcp::server::{Handler, Progress, TASKS, declares, tool_result, undeclared};
use crate::tools::patch::returned;

use super::access::{Access, whole};
use super::host::{failed, invalid};
use super::protocol::{
    CallInfo, Closed, CreateSession, InstanceRef, Notice, Profile, SessionRef, Welcome, meta,
};
use super::tasks::{Task, TaskId};
use super::work::AskedCall;

/// What the calls it makes are named, unless the client says.
const NAME: &str = "mcp";

/// How much of what a model has written a progress notification's `message`
/// shows, in bytes. It's sent again each time there's more.
const SHOWN: usize = 1000;

/// The argument that names a session to continue, and what a result names its
/// session as.
const SESSION: &str = "session_id";

/// How much of a call's input its session is titled with, in characters.
const TITLE: usize = 48;

/// The patches on one side, for whoever a request is from.
pub(super) struct Exports {
    access: Access,
    side: Side,
}

/// A hook of a profile, as a tool.
struct Tool<'a> {
    name: String,
    profile: &'a str,
    hook: &'a NodeId,
    patch: &'a Profile,
}

/// Returns a tool for each hook of each of `profiles`.
fn tools(profiles: &IndexMap<String, Profile>) -> impl Iterator<Item = Tool<'_>> {
    profiles.iter().flat_map(|(profile, patch)| {
        patch.hooks.keys().map(move |hook| Tool {
            name: tool_name(profile, patch, hook),
            profile,
            hook,
            patch,
        })
    })
}

/// Returns what a hook's tool is called: the profile's name, with the hook's if
/// it has several.
pub(super) fn tool_name(profile: &str, patch: &Profile, hook: &NodeId) -> String {
    match patch.hooks.len() {
        1 => profile.to_owned(),
        _ => format!("{profile}_{hook}"),
    }
}

/// Returns whether calls to `patch` through `hook` say which session they're
/// in, for later ones to continue. A patch that takes a `session_id` of its own
/// keeps it.
pub(super) fn continues(patch: &Profile, hook: &NodeId) -> bool {
    patch.continues
        && matches!(patch.hooks.get(hook).map(|input| &input.kind), Some(Kind::Object(object))
            if !object.properties.contains_key(SESSION))
}

/// Returns a call's result as `tools/call` has it.
pub(super) fn answer(profile: &str, outcome: CallOutcome, session: Option<SessionRef>) -> Value {
    let mut result = returned(profile, outcome);
    if let (Ok(result), Some(session)) = (&mut result, session) {
        result[SESSION] = json!(session);
    }
    tool_result(result)
}

/// A call a client asked for, before it's known that it can start.
struct Asked {
    call: AskedCall,
    /// The instance it's into, if not one of its own.
    instance: Option<InstanceRef>,
    /// Whether its result says which session it was in.
    continues: bool,
}

impl Tool<'_> {
    fn continues(&self) -> bool {
        continues(self.patch, self.hook)
    }

    /// Returns what the tool takes: what the hook does, and a session.
    fn input(&self) -> Schema {
        let mut input = self.patch.hooks[self.hook].clone();
        if self.continues()
            && let Kind::Object(object) = &mut input.kind
        {
            let session = Schema::string().describe(
                "Continues the conversation of an earlier call, which returned this. Leave it out \
                 to start a new one.",
            );
            object.properties.insert(SESSION.to_owned(), session);
        }
        input
    }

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
            "inputSchema": self.input(),
        });
        // One without terminals returns nothing.
        if !patch.terminals.is_empty() {
            let terminals = patch.terminals.keys().map(|id| json!(id)).collect();
            let outputs = patch.terminals.values().cloned().collect();
            let mut returns = vec![
                ("terminal", Kind::Enum(terminals).into()),
                ("output", Schema::any_of(outputs)),
            ];
            if self.continues() {
                let session = "Continues this conversation, given to another call.";
                returns.push((SESSION, Schema::string().describe(session)));
            }
            tool["outputSchema"] = json!(Schema::object(returns));
        }
        tool
    }
}

/// Why a call didn't start.
enum Unstarted {
    /// The request was wrong.
    Refused(RpcError),
    /// Its arguments were, which is for the model that wrote them to see.
    Told(anyhow::Error),
}

impl From<RpcError> for Unstarted {
    fn from(error: RpcError) -> Self {
        Self::Refused(error)
    }
}

impl Unstarted {
    /// Returns the answer to the call: a tool's error, if it's for the model.
    fn answer(self) -> anyhow::Result<Value> {
        match self {
            Self::Refused(error) => Err(error.into()),
            Self::Told(error) => Ok(tool_result(Err(error))),
        }
    }

    /// Has arguments that don't fit told to the model.
    fn of(error: RpcError) -> Self {
        match error.code {
            -32602 => Self::Told(anyhow::anyhow!(error.message)),
            _ => Self::Refused(error),
        }
    }
}

impl Exports {
    pub(super) fn new(access: Access, side: Side) -> Self {
        Self { access, side }
    }

    /// Returns the tools, as `tools/list` has them, each name after `prefix`.
    pub(super) fn listed(&self, prefix: &str) -> Vec<Value> {
        let welcome = self.access.describe();
        let tools = tools(welcome.profiles(self.side)).map(|tool| {
            let mut listed = tool.list();
            listed["name"] = json!(format!("{prefix}{}", tool.name));
            listed
        });
        tools.collect()
    }

    /// Calls the tool `params` name.
    pub(super) async fn run(
        &self,
        params: Value,
        progress: Option<Progress>,
    ) -> anyhow::Result<Value> {
        let task = declares(&params, TASKS);
        let asked = match self.read(params).await {
            Ok(asked) => asked,
            Err(unstarted) => return unstarted.answer(),
        };
        if task {
            // No progress: a task's client reads that elsewhere, or not at all.
            let access = self.access.clone();
            let started = whole(async move { Ok(start(access, asked).await) }).await?;
            return started.or_else(Unstarted::answer);
        }
        if asked.instance.is_some() {
            return Err(undeclared(TASKS).into());
        }
        self.wait(asked, progress).await
    }

    /// Reads which call `params` ask for. It's put in its session, which is a new
    /// one if it names none.
    async fn read(&self, mut params: Value) -> Result<Asked, Unstarted> {
        let welcome: Welcome = self.access.describe();
        let name = params["name"].as_str().unwrap_or_default();
        let tool = tools(welcome.profiles(self.side))
            .find(|tool| tool.name == name)
            .ok_or_else(|| invalid(format!("there's no tool `{name}`")))?;
        let said = |key: &str| {
            let value = params.get("_meta")?.get(key)?.as_str()?;
            Some(value.to_owned())
        };
        let instance = said(meta::INSTANCE).map(InstanceRef::from);
        if let Some(instance) = &instance {
            // Before there's a session for a call that can't start.
            self.access.find(instance).await?;
        }
        let caller = said(meta::CALLER).unwrap_or_else(|| NAME.to_owned());
        let named = params["_meta"].get(meta::SESSION).cloned();
        let (profile, hook) = (tool.profile.to_owned(), tool.hook.clone());
        let mut input = match params.get_mut("arguments") {
            Some(arguments) => arguments.take(),
            None => json!({}),
        };
        let continues = self.side == Side::Image && tool.continues();
        let session = match named {
            Some(Value::Null) => None,
            Some(signed) if self.side == Side::Image => {
                let signed = signed.as_str().unwrap_or_default().to_owned().into();
                Some(self.access.session(&signed).await?.id)
            }
            None if continues => {
                let schema = &tool.patch.hooks[tool.hook];
                let session = self.session(&profile, schema, &mut input).await;
                session.map_err(Unstarted::Told)?
            }
            _ => None,
        };
        let call = AskedCall {
            info: CallInfo {
                root: RecordId::generate(),
                side: self.side,
                profile,
                session,
                outcome: None,
            },
            hook,
            input,
            caller: Some(caller),
            actor: self.access.identity.actor.clone(),
        };
        Ok(Asked {
            call,
            instance,
            continues,
        })
    }

    async fn continued(&self, signed: &str, profile: &str) -> anyhow::Result<SessionId> {
        let owner = self.access.owner();
        self.access.host.continued(signed, owner, profile).await
    }

    /// Returns the session a call to `profile` is in: the one its `input`
    /// names, taking that out of it, or else a new one. A call whose input
    /// doesn't fit `schema` won't start, so it gets none.
    async fn session(
        &self,
        profile: &str,
        schema: &Schema,
        input: &mut Value,
    ) -> anyhow::Result<Option<SessionId>> {
        let named = input
            .as_object_mut()
            .and_then(|input| input.shift_remove(SESSION));
        if let Some(named) = named {
            let signed = named
                .as_str()
                .with_context(|| format!("`{SESSION}` must be a string"))?;
            return self.continued(signed, profile).await.map(Some);
        }
        if schema.validate(input).is_err() {
            return Ok(None);
        }
        let texts = input
            .as_object()
            .into_iter()
            .flat_map(|input| input.values());
        let title = texts.filter_map(Value::as_str).next().unwrap_or(profile);
        let create = CreateSession {
            profile: profile.to_owned(),
            title: title.chars().take(TITLE).collect(),
        };
        let created = self.access.create_session(create).await?;
        Ok(Some(created.session.id))
    }

    /// Makes a call, and waits for it. Hanging up cancels it.
    async fn wait(&self, asked: Asked, progress: Option<Progress>) -> anyhow::Result<Value> {
        let Asked {
            call, continues, ..
        } = asked;
        let CallInfo {
            root,
            session,
            profile,
            ..
        } = call.info.clone();
        let access = self.access.clone();
        // The instance closes once it's let go of, which cancels what's running
        // in it.
        let begun = whole(async move {
            let (kept, holding) = access.borrow().await?;
            let (_, listening) = access.attach(&kept.instance, false).await?;
            let called = access.call(&kept.instance, call).await;
            Ok((called, listening, holding))
        });
        let (called, mut listening, _holding) = begun.await?;
        if let Err(error) = called {
            return Unstarted::of(error).answer();
        }
        let mut telling = progress.map(|progress| Telling::new(progress, root));
        loop {
            let notice = listening.next().await.context("the harness stopped")?;
            match serde_json::from_value(notice)? {
                Notice::Ended {
                    root: ended,
                    outcome,
                    ..
                } if ended == root => {
                    let session = match session.filter(|_| continues) {
                        Some(session) => Some(self.access.sign(session).await?),
                        None => None,
                    };
                    return Ok(answer(&profile, outcome, session));
                }
                notice => {
                    if let Some(telling) = &mut telling {
                        telling.hear(notice);
                    }
                }
            }
        }
    }
}

/// Starts a call as a task, and returns that.
async fn start(access: Access, asked: Asked) -> Result<Value, Unstarted> {
    let Asked { call, instance, .. } = asked;
    let root = call.info.root;
    let (kept, own) = match instance {
        Some(instance) => (access.find(&instance).await?, false),
        None => (access.single().await?, true),
    };
    if let Err(error) = access.call(&kept.instance, call).await {
        if own {
            let work = &access.host.options.work;
            let closed = work.close(&kept.instance, Closed::Asked).await;
            closed.map_err(failed)?;
            access.host.poke.notify_one();
        }
        return Err(Unstarted::of(error));
    }
    let id = TaskId {
        instance: kept.instance.clone(),
        root,
    };
    let mut task = Task::working(&id, &kept);
    task["resultType"] = json!("task");
    Ok(task)
}

#[async_trait]
impl Handler for Exports {
    fn name(&self) -> &str {
        "iv"
    }

    async fn list(&self, _params: Value) -> anyhow::Result<Value> {
        Ok(json!({"tools": self.listed("")}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        self.run(params, None).await
    }

    async fn call_telling(&self, params: Value, progress: Progress) -> anyhow::Result<Value> {
        self.run(params, Some(progress)).await
    }

    fn extensions(&self) -> Value {
        json!({TASKS: {}})
    }

    async fn extended(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        Ok(self.access.task_request(method, &params).await?)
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
