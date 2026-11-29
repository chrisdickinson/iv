//! The Facilitator: drives a conversation with a provider, handling tool use.

use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use ivcore::{ActionContext, Behavior, Emission, Intrinsic, Schema, SessionId, Signature};
use ivllm::{
    ConversationId, ConversationStatus, Message, Provider, Request, ToolCall, ToolChoice,
    ToolDefinition,
};
use serde_json::{Value, json};

use crate::Services;
use crate::store::{AgentEvent, NewConversation};
use crate::world::{Verdict, WorldBinding, WorldSpec};

/// The output of an agent without an exit requirement.
pub const REPLY: &str = "reply";

/// How many times the model may fail to satisfy an exit requirement.
const EXIT_ATTEMPTS: usize = 3;

/// An action that starts (or resumes) a conversation from a prompt, invokes
/// tools until the conversation quiesces, then satisfies the agent's exit
/// requirement.
///
/// Exit tools are offered only once the conversation has quiesced, alone and
/// as "must use"; they are never part of the world spec.
pub struct Facilitator {
    pub(crate) agent: Arc<str>,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) system: String,
    pub(crate) spec: WorldSpec,
    pub(crate) binding: WorldBinding,
    pub(crate) exits: Vec<ToolDefinition>,
    pub(crate) max_turns: usize,
    pub(crate) services: Services,
}

impl Facilitator {
    /// Returns the schema of a facilitator's input: a rendered prompt.
    pub fn input_schema() -> Schema {
        Schema::object([("prompt", Schema::string())])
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
        let prompt = input
            .get("prompt")
            .and_then(Value::as_str)
            .context("facilitator input has no `prompt`")?;
        let mut transcript = self.open(&ctx).await?;
        transcript.push(Message::user(prompt)).await?;
        self.converse(&ctx, &mut transcript).await?;

        if self.exits.is_empty() {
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
        transcript.set_status(ConversationStatus::Concluded).await?;
        Ok(vec![Emission::new(exit, arguments)])
    }
}

impl Facilitator {
    /// Resumes the session's inactive conversation, or starts a new one.
    async fn open(&self, ctx: &ActionContext) -> anyhow::Result<Transcript<'_>> {
        let store = &self.services.store;
        if let Some(session) = ctx.session
            && let Some(id) = store.resumable(session, &self.agent).await?
        {
            let transcript = Transcript {
                facilitator: self,
                id,
                session: Some(session),
                messages: store.messages(id).await?,
            };
            transcript
                .set_status(ConversationStatus::InProgress)
                .await?;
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
            messages: Vec::new(),
        };
        if !self.system.is_empty() {
            transcript.push(Message::system(&self.system)).await?;
        }
        Ok(transcript)
    }

    /// Exchanges messages with the provider until it stops calling tools.
    async fn converse(
        &self,
        ctx: &ActionContext,
        transcript: &mut Transcript<'_>,
    ) -> anyhow::Result<()> {
        for _ in 0..self.max_turns {
            let response = self
                .provider
                .complete(Request {
                    messages: &transcript.messages,
                    tools: &self.spec.tools,
                    tool_choice: ToolChoice::Auto,
                })
                .await?;
            let calls = response.message.tool_calls().to_vec();
            transcript.push(response.message).await?;
            if calls.is_empty() {
                return Ok(());
            }
            let results =
                futures::future::join_all(calls.iter().map(|call| self.invoke(ctx, call))).await;
            for (call, result) in calls.into_iter().zip(results) {
                transcript.push(result.into_message(call)).await?;
            }
        }
        anyhow::bail!(
            "`{}` did not quiesce within {} turns",
            self.agent,
            self.max_turns
        )
    }

    async fn invoke(&self, ctx: &ActionContext, call: &ToolCall) -> ToolResult {
        let Some(definition) = self.spec.find(&call.name) else {
            return ToolResult::error(format!("unknown tool `{}`", call.name));
        };
        if let Err(error) = definition.parameters.validate(&call.arguments) {
            return ToolResult::error(format!("invalid arguments {error}"));
        }
        match self.services.proxy.review(ctx, call).await {
            Verdict::Allow => {}
            Verdict::Deny(reason) => return ToolResult::error(format!("denied: {reason}")),
            Verdict::Respond(value) => return ToolResult::ok(value),
        }
        let Some(implementation) = self.binding.get(&call.name) else {
            return ToolResult::error(format!("tool `{}` has no implementation", call.name));
        };
        match implementation.invoke(ctx, call.arguments.clone()).await {
            Ok(value) => ToolResult::ok(value),
            Err(error) => ToolResult::error(format!("{error:#}")),
        }
    }

    /// Offers only the exit tools, as "must use", until the model calls one
    /// with valid arguments. That call concludes the conversation; its result
    /// is never sent to the provider.
    async fn conclude(&self, transcript: &mut Transcript<'_>) -> anyhow::Result<(String, Value)> {
        let names = self
            .exits
            .iter()
            .map(|tool| format!("`{}`", tool.name))
            .collect::<Vec<_>>()
            .join(", ");
        transcript
            .push(Message::user(format!(
                "Conclude by calling one of: {names}."
            )))
            .await?;
        for _ in 0..EXIT_ATTEMPTS {
            let response = self
                .provider
                .complete(Request {
                    messages: &transcript.messages,
                    tools: &self.exits,
                    tool_choice: ToolChoice::Required,
                })
                .await?;
            let calls = response.message.tool_calls().to_vec();
            transcript.push(response.message).await?;

            let mut problems = Vec::new();
            for call in &calls {
                let Some(tool) = self.exits.iter().find(|tool| tool.name == call.name) else {
                    let problem = format!("`{}` is unavailable; call one of: {names}", call.name);
                    problems.push(ToolResult::error(problem).into_message(call.clone()));
                    continue;
                };
                match tool.parameters.validate(&call.arguments) {
                    Ok(()) => return Ok((call.name.clone(), call.arguments.clone())),
                    Err(error) => {
                        let problem = format!("invalid arguments {error}");
                        problems.push(ToolResult::error(problem).into_message(call.clone()));
                    }
                }
            }
            if calls.is_empty() {
                problems.push(Message::user(format!("You must call one of: {names}.")));
            }
            for message in problems {
                transcript.push(message).await?;
            }
        }
        anyhow::bail!(
            "`{}` did not satisfy its exit requirement in {EXIT_ATTEMPTS} attempts",
            self.agent
        )
    }
}

struct ToolResult {
    content: String,
    error: bool,
}

impl ToolResult {
    fn ok(value: Value) -> Self {
        let content = match value {
            Value::String(text) => text,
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

/// A conversation's messages, mirrored to the store and the event channel.
struct Transcript<'f> {
    facilitator: &'f Facilitator,
    id: ConversationId,
    session: Option<SessionId>,
    messages: Vec<Message>,
}

impl Transcript<'_> {
    async fn push(&mut self, message: Message) -> anyhow::Result<()> {
        let services = &self.facilitator.services;
        services.store.append(self.id, &message).await?;
        // Nobody listening is fine; events are for live display only.
        let _ = services.events.send(AgentEvent::Message {
            conversation: self.id,
            session: self.session,
            agent: self.facilitator.agent.clone(),
            message: message.clone(),
        });
        self.messages.push(message);
        Ok(())
    }

    async fn set_status(&self, status: ConversationStatus) -> anyhow::Result<()> {
        let services = &self.facilitator.services;
        services.store.set_status(self.id, status).await?;
        let _ = services.events.send(AgentEvent::Status {
            conversation: self.id,
            session: self.session,
            agent: self.facilitator.agent.clone(),
            status,
        });
        Ok(())
    }
}
