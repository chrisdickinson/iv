//! The Facilitator: drives a conversation with a provider, handling tool use.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use async_trait::async_trait;
use ivcore::schema::Kind;
use ivcore::{
    ActionContext, Authority, Behavior, Emission, INTERRUPTED, Intrinsic, RecordId, Schema,
    SessionId, Signature,
};
use ivllm::{
    ConversationId, ConversationStatus, Delta, FinishReason, Image, Message, Part, Provider,
    Request, Response, ToolCall, ToolChoice, ToolDefinition,
};
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;

use crate::Services;
use crate::agent::AgentError;
use crate::attach::{AttachFailure, Scope};
use crate::inbox::Heard;
use crate::jobs::{self, Jobs, Ran};
use crate::store::{AgentEvent, NewConversation};
use crate::world::{World, WorldBinding, WorldSpec};

/// The output of an agent without an exit requirement.
pub const REPLY: &str = "reply";

/// The key of the images an agent's input may carry beside its prompt's
/// variables, each `{"media_type": "image/png", "data": "<base64>"}`. They
/// follow the prompt in its user message.
pub const IMAGES: &str = "images";

/// An image in an agent's input.
pub fn image_schema() -> Schema {
    Schema::object([
        ("media_type", Schema::string()),
        ("data", Schema::string().describe("Standard base64.")),
    ])
}

/// How often what a model is writing is published. Every token would crowd
/// other events off the channel they share.
const DELTAS: Duration = Duration::from_millis(50);

/// How many times the model may fail to satisfy an exit requirement.
const EXIT_ATTEMPTS: usize = 3;

/// An action that starts (or resumes) a conversation from a prompt, invokes
/// tools until the conversation quiesces, then satisfies the agent's exit
/// requirement.
///
/// Exits are never part of the world spec. Once the conversation has
/// quiesced, the model concludes with a reply constrained to name one, so it
/// can't exit early.
pub struct Facilitator {
    pub(crate) agent: Arc<str>,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) system: String,
    pub(crate) spec: WorldSpec,
    pub(crate) binding: WorldBinding,
    pub(crate) exits: Vec<ToolDefinition>,
    /// Accepts `{"<exit>": <arguments>}` for each exit.
    pub(crate) conclusion: Schema,
    /// How many turns the conversation may take; unlimited when `None`.
    pub(crate) max_turns: Option<usize>,
    /// Whether the provider takes images in user messages.
    pub(crate) images: bool,
    pub(crate) services: Services,
}

/// What a facilitator is built from: everything about an agent but its
/// prompt, which Render handles.
pub struct FacilitatorParts<'a> {
    pub agent: &'a str,
    pub provider: Arc<dyn Provider>,
    pub system: &'a str,
    pub world: &'a World,
    pub exits: Vec<ToolDefinition>,
    pub max_turns: Option<usize>,
    /// Whether the provider takes images, so a prompt may carry them.
    pub images: bool,
}

impl Facilitator {
    /// Binds the world in `parts`, whose profiles' instructions follow the
    /// system prompt. Fails if two profiles define the same tool or an exit
    /// shadows a tool.
    pub fn new(parts: FacilitatorParts<'_>, services: Services) -> Result<Self, AgentError> {
        let (mut spec, binding) = parts.world.bind()?;
        if binding.yields() {
            for tool in jobs::definitions() {
                if spec.find(&tool.name).is_some() {
                    return Err(AgentError::ShadowedJobTool(tool.name));
                }
                spec.tools.push(tool);
            }
        }
        if let Some(exit) = parts
            .exits
            .iter()
            .find(|exit| spec.find(&exit.name).is_some())
        {
            return Err(AgentError::ShadowedExit(exit.name.clone()));
        }
        let system = std::iter::once(parts.system)
            .chain(spec.instructions.iter().map(String::as_str))
            .map(str::trim)
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let conclusion = Schema::any_of(
            parts
                .exits
                .iter()
                .map(|exit| {
                    Schema::object([(exit.name.as_str(), exit.parameters.clone())])
                        .describe(&exit.description)
                })
                .collect(),
        );
        Ok(Self {
            agent: parts.agent.into(),
            provider: parts.provider,
            system,
            spec,
            binding,
            conclusion,
            exits: parts.exits,
            max_turns: parts.max_turns,
            images: parts.images,
            services,
        })
    }

    /// Returns the schema of a facilitator's input: a rendered prompt, and
    /// any images that go with it.
    pub fn input_schema() -> Schema {
        let Kind::Object(mut object) = Schema::object([
            ("prompt", Schema::string()),
            (IMAGES, Schema::array(image_schema())),
        ])
        .kind
        else {
            unreachable!("`Schema::object` builds an object")
        };
        object.required.shift_remove(IMAGES);
        Kind::Object(object).into()
    }

    /// Returns the schema of the `reply` output.
    pub fn reply_schema() -> Schema {
        Schema::object([(
            "text",
            Schema::string().describe("The final assistant message."),
        )])
    }
}

#[async_trait]
impl Intrinsic for Facilitator {
    fn signature(&self) -> Signature {
        if self.exits.is_empty() {
            return Signature {
                input: Self::input_schema(),
                outputs: [(REPLY.into(), Self::reply_schema())].into_iter().collect(),
                behavior: Behavior::Direct,
            };
        }
        Signature {
            input: Self::input_schema(),
            outputs: self
                .exits
                .iter()
                .map(|tool| (tool.name.as_str().into(), tool.parameters.clone()))
                .collect(),
            behavior: Behavior::Router,
        }
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        self.hold(ctx, input, false).await
    }

    /// Picks the conversation up from its last whole message. A tool call that
    /// has no result isn't made again: the model hears it was interrupted, and
    /// decides.
    async fn resume(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        self.hold(ctx, input, true).await
    }
}

impl Facilitator {
    /// Holds a conversation about `input`, or the rest of the one `ctx`'s
    /// record was holding if it's `resumed`.
    async fn hold(
        &self,
        ctx: ActionContext,
        input: Value,
        resumed: bool,
    ) -> anyhow::Result<Vec<Emission>> {
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .context("facilitator input has no `prompt`")?;
        let images = self.images(&input)?;
        let scope = Scope::of(&ctx);
        self.binding
            .attach(&scope)
            .await
            .map_err(|problems| AttachFailure {
                agent: self.agent.to_string(),
                scope,
                problems,
            })?;
        let held = if resumed {
            self.reopen(&ctx).await?
        } else {
            None
        };
        // One stopped before it had a conversation starts from the beginning.
        let mut transcript = match held {
            Some(transcript) => transcript,
            None => self.open(&ctx).await?,
        };
        // Until the conversation settles, a failure or cancellation leaves it
        // inactive, so its session can pick it back up.
        let guard = SettleOnDrop {
            services: &self.services,
            conversation: Some(transcript.id),
        };
        let asked = |message: &Message| matches!(message, Message::User { content, .. } if content == prompt);
        let progress = match transcript.messages.iter().rposition(asked) {
            Some(at) if resumed => self.catch_up(&mut transcript, at).await?,
            _ => {
                transcript
                    .push(Message::User {
                        content: prompt.to_owned(),
                        images,
                    })
                    .await?;
                // Only now, so a record that holds a conversation has asked it
                // something. (One it starts, it holds from the start.)
                self.services.store.hold(transcript.id, ctx.record).await?;
                Progress::default()
            }
        };
        // Jobs live as long as this run: dropping them aborts what's left.
        let jobs = Arc::new(Jobs::default());
        // A UI posts what the user says meanwhile to the inbox.
        let _ = self.services.events.send(AgentEvent::Inbox {
            conversation: transcript.id,
            session: ctx.session,
            root: ctx.root,
            authority: ctx.authority.clone(),
            agent: self.agent.clone(),
            inbox: jobs.inbox().clone(),
        });
        if !progress.quiesced {
            self.converse(&ctx, &jobs, &mut transcript, progress.turns)
                .await?;
        }

        if self.exits.is_empty() {
            guard.disarm();
            transcript.set_status(ConversationStatus::Inactive).await?;
            let text = transcript
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::Assistant { content, .. } => Some(content.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            return Ok(vec![Emission::new(REPLY, json!({"text": text}))]);
        }

        let (exit, arguments) = self.conclude(&mut transcript).await?;
        guard.disarm();
        transcript.set_status(ConversationStatus::Concluded).await?;
        Ok(vec![Emission::new(exit, arguments)])
    }

    /// Returns the images the input carries, failing before the
    /// conversation starts if the provider doesn't take them.
    fn images(&self, input: &Value) -> anyhow::Result<Vec<Image>> {
        let Some(images) = input.get(IMAGES) else {
            return Ok(Vec::new());
        };
        let images: Vec<Image> =
            serde_json::from_value(images.clone()).context("facilitator input has bad `images`")?;
        if !images.is_empty() && !self.images {
            anyhow::bail!(
                "agent `{}`'s provider doesn't declare `image`, so its prompt can't carry images",
                self.agent
            );
        }
        if let Some(image) = images
            .iter()
            .find(|image| !Image::MEDIA_TYPES.contains(&image.media_type.as_str()))
        {
            anyhow::bail!(
                "images must be one of {}, not `{}`",
                Image::MEDIA_TYPES.join(", "),
                image.media_type
            );
        }
        Ok(images)
    }

    /// Resumes the session's inactive conversation, or starts a new one.
    async fn open(&self, ctx: &ActionContext) -> anyhow::Result<Transcript<'_>> {
        let store = &self.services.store;
        if let Some(session) = ctx.session
            && let Some(id) = store.resumable(session, &self.agent).await?
        {
            let mut transcript = Transcript {
                facilitator: self,
                id,
                session: Some(session),
                root: ctx.root,
                authority: ctx.authority.clone(),
                messages: store.messages(id).await?,
            };
            transcript.take_up("interrupted before completing").await?;
            return Ok(transcript);
        }

        let id = store
            .create_conversation(NewConversation {
                agent: &self.agent,
                session: ctx.session,
                record: ctx.record,
                provider: self.provider.name(),
                model: self.provider.model(),
            })
            .await?;
        let mut transcript = Transcript {
            facilitator: self,
            id,
            session: ctx.session,
            root: ctx.root,
            authority: ctx.authority.clone(),
            messages: Vec::new(),
        };
        if !self.system.is_empty() {
            transcript.push(Message::system(&self.system)).await?;
        }
        Ok(transcript)
    }

    /// Returns the conversation `ctx`'s record was holding, if it got that
    /// far.
    async fn reopen(&self, ctx: &ActionContext) -> anyhow::Result<Option<Transcript<'_>>> {
        let store = &self.services.store;
        let Some(id) = store.held_by(ctx.record).await? else {
            return Ok(None);
        };
        let mut transcript = Transcript {
            facilitator: self,
            id,
            session: ctx.session,
            root: ctx.root,
            authority: ctx.authority.clone(),
            messages: store.messages(id).await?,
        };
        transcript.take_up(INTERRUPTED).await?;
        Ok(Some(transcript))
    }

    /// Returns how far a resumed conversation got since its prompt, the message
    /// at `asked`, after telling the model of the jobs it lost.
    async fn catch_up(
        &self,
        transcript: &mut Transcript<'_>,
        asked: usize,
    ) -> anyhow::Result<Progress> {
        let since = &transcript.messages[asked + 1..];
        let turns = since
            .iter()
            .filter(|message| matches!(message, Message::Assistant { .. }))
            .count();
        // It was already told to conclude, or its last word was its reply.
        let concluding = !self.exits.is_empty() && {
            let conclude = Message::user(self.conclusion_prompt());
            since.contains(&conclude)
        };
        let replied = matches!(
            since.last(),
            Some(Message::Assistant { content, tool_calls, .. })
                if tool_calls.is_empty() && !(content.trim().is_empty() && self.exits.is_empty())
        );
        let lost = jobs::open(since);
        if !lost.is_empty() {
            let lost = lost.join(", ");
            transcript
                .push(Message::user(format!(
                    "The harness restarted, which ended these background jobs, finished or not: \
                     {lost}. Check what they did before repeating them."
                )))
                .await?;
            return Ok(Progress {
                turns,
                quiesced: concluding,
            });
        }
        Ok(Progress {
            turns,
            quiesced: concluding || replied,
        })
    }

    /// Exchanges messages with the provider until it stops calling tools. If
    /// it has a turn limit and is still calling tools past it, tells it to
    /// wrap up: an
    /// agent with exits proceeds to conclude; one without gets a final turn
    /// without tools. `spent` turns of the limit are gone already.
    async fn converse(
        &self,
        ctx: &ActionContext,
        jobs: &Arc<Jobs>,
        transcript: &mut Transcript<'_>,
        spent: usize,
    ) -> anyhow::Result<()> {
        let within = |turn: &usize| self.max_turns.is_none_or(|max| *turn < max);
        for _ in (spent..).take_while(within) {
            // What arrived while the model worked goes in at the turn
            // boundary.
            for heard in jobs.inbox().drain() {
                transcript.hear(heard).await?;
            }
            let response = self
                .complete(transcript, &self.spec.tools, ToolChoice::Auto, None)
                .await?;
            let calls = response.message.tool_calls().to_vec();
            let silent = matches!(
                &response.message,
                Message::Assistant { content, .. } if content.trim().is_empty()
            );
            transcript.push(response.message).await?;
            if calls.is_empty() {
                // Neither case is quiescence. A reasoning model can spend its
                // whole output budget deliberating, or put its answer in its
                // reasoning, which the caller never sees. (An agent with exits
                // replies through them, so its text doesn't matter.)
                let nudge = if response.finish == FinishReason::Length {
                    "Your last response hit the output limit before you replied or called a \
                     tool, and was lost. Deliberate less: state your decision in a sentence, \
                     then act."
                } else if silent && self.exits.is_empty() {
                    "Your last response had no message text; only your reasoning, which the \
                     user can't see. Write your reply as the message itself."
                } else if !jobs.running().is_empty() || !jobs.inbox().is_empty() {
                    // Open jobs and a nonempty inbox keep the conversation
                    // from quiescing: it idles until something arrives (a
                    // job's end, or the user), and the next turn opens with
                    // it.
                    jobs.inbox().arrival().await;
                    continue;
                } else {
                    return Ok(());
                };
                tracing::warn!(agent = %self.agent, nudge, "response was not a reply");
                transcript.push(Message::user(nudge)).await?;
                continue;
            }
            let results =
                futures::future::join_all(calls.iter().map(|call| self.invoke(ctx, jobs, call)))
                    .await;
            for (call, mut result) in calls.into_iter().zip(results) {
                // Small models fall into repeating a call (e.g. a formatter)
                // while saying they'll do something else, and an identical
                // result reads as "carry on".
                if repeats(&transcript.messages, &call, &result.content) {
                    tracing::warn!(agent = %self.agent, tool = %call.name, "repeated call");
                    result.content = format!(
                        "Same result as your earlier identical `{}` call (see that result). If \
                         you meant to take a different step, take it now.",
                        call.name
                    );
                }
                transcript.push(result.into_message(call)).await?;
            }
        }
        // Out of turns, open jobs are cancelled, and that ends them like any
        // other end: the model hears so before it concludes or replies.
        for job in jobs.running() {
            job.cancel();
        }
        for heard in jobs.inbox().drain() {
            transcript.hear(heard).await?;
        }
        let max = self
            .max_turns
            .expect("only a limited conversation runs out of turns");
        let budget =
            format!("You have used your budget of {max} turns; you can't call any more tools.");
        if !self.exits.is_empty() {
            // `conclude` follows with its own instruction.
            return transcript.push(Message::user(budget)).await;
        }
        transcript
            .push(Message::user(format!(
                "{budget} Reply now with what you have, noting what's unfinished."
            )))
            .await?;
        let response = self
            .complete(transcript, &self.spec.tools, ToolChoice::None, None)
            .await?;
        let calls = response.message.tool_calls().to_vec();
        transcript.push(response.message).await?;
        for call in calls {
            let result = ToolResult::error("the turn budget is exhausted".to_owned());
            transcript.push(result.into_message(call)).await?;
        }
        Ok(())
    }

    /// Asks the provider for the next message, publishing it as it's written
    /// and logging what it cost.
    async fn complete(
        &self,
        transcript: &Transcript<'_>,
        tools: &[ToolDefinition],
        tool_choice: ToolChoice,
        format: Option<&Schema>,
    ) -> anyhow::Result<Response> {
        let started = Instant::now();
        let request = Request {
            messages: &transcript.messages,
            tools,
            tool_choice,
            format,
        };
        let writing = Mutex::new(Writing::default());
        let deltas = |delta| Writing::lock(&writing).push(delta);
        let mut response = std::pin::pin!(self.provider.stream(request, &deltas));
        let mut ticks = tokio::time::interval(DELTAS);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let response = loop {
            tokio::select! {
                // What's left is in the message, which follows.
                biased;
                response = &mut response => break response?,
                _ = ticks.tick() => {
                    let written = Writing::lock(&writing).take();
                    for (at, delta) in written {
                        transcript.publish(at, delta);
                    }
                }
            }
        };
        tracing::info!(
            agent = %self.agent,
            input_tokens = response.usage.input_tokens,
            output_tokens = response.usage.output_tokens,
            finish = ?response.finish,
            elapsed = ?started.elapsed(),
            "completion"
        );
        Ok(response)
    }

    async fn invoke(&self, ctx: &ActionContext, jobs: &Arc<Jobs>, call: &ToolCall) -> ToolResult {
        let Some(definition) = self.spec.find(&call.name) else {
            return ToolResult::error(format!("unknown tool `{}`", call.name));
        };
        if let Err(error) = definition.parameters.validate(&call.arguments) {
            // Echo what was sent; models often misremember their own call.
            return ToolResult::error(format!(
                "invalid arguments {error}; you sent {}",
                clip(&call.arguments.to_string())
            ));
        }
        if let Some(result) = jobs::handle(jobs, &call.name, &call.arguments).await {
            return match result {
                Ok(value) => ToolResult::ok(value),
                Err(error) => ToolResult::error(format!("{error:#}")),
            };
        }
        let Some(implementation) = self.binding.get(&call.name) else {
            return ToolResult::error(format!("tool `{}` has no implementation", call.name));
        };
        // Intercepts are middleware, linked into the implementation.
        let result = match implementation.yield_after() {
            None => implementation.invoke(ctx, call.arguments.clone()).await,
            Some(yield_after) => {
                let ran = jobs
                    .run(
                        ctx,
                        &call.name,
                        implementation.clone(),
                        call.arguments.clone(),
                        yield_after,
                    )
                    .await;
                match ran {
                    Ran::Done(result) => result,
                    Ran::Detached(job) => Ok(jobs::placeholder(&job)),
                }
            }
        };
        match result {
            Ok(value) => ToolResult::ok(value),
            Err(error) => ToolResult::error(format!("{error:#}")),
        }
    }

    /// Asks for a reply naming an exit and its arguments, constrained to
    /// [`Self::conclusion`], until one is valid. That reply concludes the
    /// conversation.
    async fn conclude(&self, transcript: &mut Transcript<'_>) -> anyhow::Result<(String, Value)> {
        let conclude = Message::user(self.conclusion_prompt());
        // A resumed conversation may have been asked already.
        if transcript.messages.last() != Some(&conclude) {
            transcript.push(conclude).await?;
        }
        for _ in 0..EXIT_ATTEMPTS {
            // The world's tools stay declared, so the request extends the
            // last one and the provider's cache holds.
            let response = self
                .complete(
                    transcript,
                    &self.spec.tools,
                    ToolChoice::None,
                    Some(&self.conclusion),
                )
                .await?;
            let calls = response.message.tool_calls().to_vec();
            let text = match &response.message {
                Message::Assistant { content, .. } => content.clone(),
                _ => String::new(),
            };
            transcript.push(response.message).await?;
            for call in calls {
                let result = ToolResult::error("tools are unavailable while concluding".to_owned());
                transcript.push(result.into_message(call)).await?;
            }
            let problem = match self.exit(&text) {
                Ok(exit) => return Ok(exit),
                Err(problem) => problem,
            };
            transcript
                .push(Message::user(format!(
                    "That reply {problem}. Reply with only the JSON object."
                )))
                .await?;
        }
        anyhow::bail!(
            "`{}` did not satisfy its exit requirement in {EXIT_ATTEMPTS} attempts",
            self.agent
        )
    }

    /// Describes the exits and their arguments. Structured output constrains
    /// the reply, but not every provider shows the model the schema.
    fn conclusion_prompt(&self) -> String {
        let exits = self
            .exits
            .iter()
            .map(|exit| {
                let arguments = Value::from(exit.parameters.clone());
                match exit.description.trim() {
                    "" => format!("- `{}`, with arguments: {arguments}", exit.name),
                    description => {
                        format!("- `{}`: {description} Arguments: {arguments}", exit.name)
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Conclude: reply with only a JSON object whose one key names an exit below and \
             whose value is that exit's arguments.\n\n{exits}"
        )
    }

    /// Returns the exit `text` names and its arguments, or what's wrong
    /// with it.
    fn exit(&self, text: &str) -> Result<(String, Value), String> {
        let value: Value = serde_json::from_str(text.trim())
            .map_err(|error| format!("isn't a JSON object ({error})"))?;
        let Some((name, arguments)) = value
            .as_object()
            .filter(|object| object.len() == 1)
            .and_then(|object| object.iter().next())
        else {
            return Err(format!("isn't an object with one key: {}", clip(text)));
        };
        let exit = self
            .exits
            .iter()
            .find(|exit| &exit.name == name)
            .ok_or_else(|| format!("names `{name}`, which isn't an exit"))?;
        exit.parameters.validate(arguments).map_err(|error| {
            format!(
                "has invalid arguments for `{name}` {error}; you sent {}",
                clip(&arguments.to_string())
            )
        })?;
        Ok((name.clone(), arguments.clone()))
    }
}

/// How far a conversation got before a harness that stopped left it.
#[derive(Default)]
struct Progress {
    /// How many turns it took.
    turns: usize,
    /// Whether all that's left is to conclude or return its reply.
    quiesced: bool,
}

/// The most characters of a model's own arguments echoed back to it.
const ECHO_LIMIT: usize = 300;

/// Returns `text`, cut to `ECHO_LIMIT` characters.
fn clip(text: &str) -> String {
    match text.char_indices().nth(ECHO_LIMIT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Returns whether an earlier call in `messages` with `call`'s name and
/// arguments got back `content`.
fn repeats(messages: &[Message], call: &ToolCall, content: &str) -> bool {
    let mut calls = HashMap::new();
    messages.iter().any(|message| match message {
        Message::Assistant { tool_calls, .. } => {
            calls.extend(tool_calls.iter().map(|call| (call.id.as_str(), call)));
            false
        }
        Message::Tool {
            call_id,
            content: earlier,
            ..
        } => {
            earlier == content
                && calls
                    .get(call_id.as_str())
                    .is_some_and(|earlier: &&ToolCall| {
                        earlier.name == call.name && earlier.arguments == call.arguments
                    })
        }
        _ => false,
    })
}

/// Returns the tool calls in `messages` that have no result.
fn unanswered(messages: &[Message]) -> Vec<ToolCall> {
    let mut pending: Vec<ToolCall> = Vec::new();
    for message in messages {
        match message {
            Message::Assistant { tool_calls, .. } => pending.extend(tool_calls.iter().cloned()),
            Message::Tool { call_id, .. } => pending.retain(|call| &call.id != call_id),
            _ => {}
        }
    }
    pending
}

/// Marks a conversation inactive when dropped, unless disarmed.
struct SettleOnDrop<'s> {
    services: &'s Services,
    conversation: Option<ConversationId>,
}

impl SettleOnDrop<'_> {
    fn disarm(mut self) {
        self.conversation = None;
    }
}

impl Drop for SettleOnDrop<'_> {
    fn drop(&mut self) {
        let Some(conversation) = self.conversation else {
            return;
        };
        // Drop can't await, and a cancelled task is dropped mid-await.
        let store = self.services.store.clone();
        tokio::spawn(async move {
            if let Err(error) = store
                .set_status(conversation, ConversationStatus::Inactive)
                .await
            {
                tracing::warn!(%conversation, error = format!("{error:#}"), "settling conversation");
            }
        });
    }
}

struct ToolResult {
    content: String,
    error: bool,
}

impl ToolResult {
    /// A result that's only text, a string or `{text}` (as from a remote
    /// tool without an output schema), reaches the model as that text.
    fn ok(value: Value) -> Self {
        let content = match value {
            Value::String(text) => text,
            Value::Object(mut map)
                if map.len() == 1 && map.get("text").is_some_and(Value::is_string) =>
            {
                match map.remove("text") {
                    Some(Value::String(text)) => text,
                    _ => unreachable!("checked above"),
                }
            }
            other => other.to_string(),
        };
        Self {
            content,
            error: false,
        }
    }

    fn error(content: String) -> Self {
        Self {
            content,
            error: true,
        }
    }

    fn into_message(self, call: ToolCall) -> Message {
        Message::Tool {
            call_id: call.id,
            name: call.name,
            content: self.content,
            error: self.error,
        }
    }
}

/// What a model wrote of a message since it was last published.
#[derive(Default)]
struct Writing {
    reasoning: Unpublished,
    content: Unpublished,
}

#[derive(Default)]
struct Unpublished {
    /// How many bytes were published before.
    at: usize,
    text: String,
}

impl Writing {
    /// Locks `writing`, which a panic can't leave inconsistent.
    fn lock(writing: &Mutex<Self>) -> std::sync::MutexGuard<'_, Self> {
        writing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&mut self, delta: Delta) {
        let part = match delta.part {
            Part::Reasoning => &mut self.reasoning,
            Part::Content => &mut self.content,
        };
        part.text.push_str(&delta.text);
    }

    /// Takes what's unpublished, each part with where it goes.
    fn take(&mut self) -> impl Iterator<Item = (usize, Delta)> + use<> {
        [
            (Part::Reasoning, &mut self.reasoning),
            (Part::Content, &mut self.content),
        ]
        .map(|(part, unpublished)| {
            let at = unpublished.at;
            let text = std::mem::take(&mut unpublished.text);
            unpublished.at += text.len();
            (at, Delta { part, text })
        })
        .into_iter()
        .filter(|(_, delta)| !delta.text.is_empty())
    }
}

/// A conversation's messages, mirrored to the store and the event channel.
struct Transcript<'f> {
    facilitator: &'f Facilitator,
    id: ConversationId,
    session: Option<SessionId>,
    root: RecordId,
    authority: Authority,
    messages: Vec<Message>,
}

impl Transcript<'_> {
    /// Readies a stored conversation to go on, giving each tool call that has
    /// no result the error `interrupted`.
    async fn take_up(&mut self, interrupted: &str) -> anyhow::Result<()> {
        self.set_status(ConversationStatus::InProgress).await?;
        // The context reflects the agent as it is now, like the tools offered
        // with each request, not as it was when the conversation began. The
        // stored message is left as history.
        if let Some(Message::System { content }) = self.messages.first_mut() {
            content.clone_from(&self.facilitator.system);
        }
        // A conversation interrupted mid-turn may hold tool calls without
        // results, which providers reject.
        for call in unanswered(&self.messages) {
            let result = ToolResult::error(interrupted.to_owned());
            self.push(result.into_message(call)).await?;
        }
        Ok(())
    }

    async fn push(&mut self, message: Message) -> anyhow::Result<()> {
        let store = &self.facilitator.services.store;
        store.append(self.id, &message).await?;
        self.stored(message);
        Ok(())
    }

    /// Adds something from the conversation's inbox.
    async fn hear(&mut self, Heard { text, said }: Heard) -> anyhow::Result<()> {
        let message = Message::user(text);
        let Some(said) = said else {
            return self.push(message).await;
        };
        let store = &self.facilitator.services.store;
        store.hear(self.id, &message, said).await?;
        self.stored(message);
        Ok(())
    }

    /// Adds `message`, which is in the store, and publishes it.
    fn stored(&mut self, message: Message) {
        // Nobody listening is fine; events are for live display only.
        let _ = self.facilitator.services.events.send(AgentEvent::Message {
            conversation: self.id,
            session: self.session,
            root: self.root,
            authority: self.authority.clone(),
            agent: self.facilitator.agent.clone(),
            message: message.clone(),
        });
        self.messages.push(message);
    }

    /// Publishes more of the message being written, which goes `at` bytes into
    /// its part.
    fn publish(&self, at: usize, delta: Delta) {
        let _ = self.facilitator.services.events.send(AgentEvent::Delta {
            conversation: self.id,
            session: self.session,
            root: self.root,
            authority: self.authority.clone(),
            agent: self.facilitator.agent.clone(),
            at,
            delta,
        });
    }

    async fn set_status(&self, status: ConversationStatus) -> anyhow::Result<()> {
        let services = &self.facilitator.services;
        services.store.set_status(self.id, status).await?;
        let _ = services.events.send(AgentEvent::Status {
            conversation: self.id,
            session: self.session,
            root: self.root,
            authority: self.authority.clone(),
            agent: self.facilitator.agent.clone(),
            status,
        });
        Ok(())
    }
}
