//! What ivtui does besides calling the image's exports, as an MCP server of its
//! own: at another address, so a model that's given the exports isn't given
//! these.
//!
//! Its tools are the protocol's [`Method`]s, and the runner's own patches, which
//! triggers call. What happens in an instance is an event type.

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::{Value, json};

use crate::address::Side;
use crate::mcp::RpcError;
use crate::mcp::server::{EVENTS, Handler, Occurrence, Progress, TASKS};

use super::access::{Access, whole};
use super::exports::Exports;
use super::host::{failed, invalid};
use super::protocol::{
    AnswerLoanCall, CloseInstance, CreateSession, Describe, FollowLoan, INSTANCE_EVENT, LOAN_EVENT,
    ListInstances, ListSessions, METHODS, MakeInstance, Method, ReadConversation, ReadSession,
    SayToCall, Snapshot, Subscribe, TakeLoanCalls,
};

/// What the names of the runner's own patches begin with, as tools.
pub(super) const RUNNER: &str = "runner.";

/// The controls, for whoever a request is from.
pub(super) struct Controls {
    access: Access,
    runner: Exports,
}

impl Controls {
    pub(super) fn new(access: Access) -> Self {
        Self {
            runner: Exports::new(access.clone(), Side::Runner),
            access,
        }
    }

    async fn run(&self, mut params: Value, progress: Option<Progress>) -> anyhow::Result<Value> {
        let name = params["name"].as_str().unwrap_or_default().to_owned();
        if let Some(tool) = name.strip_prefix(RUNNER) {
            params["name"] = json!(tool);
            return self.runner.run(params, progress).await;
        }
        let arguments = match params.get_mut("arguments") {
            Some(arguments) => arguments.take(),
            None => json!({}),
        };
        let access = self.access.clone();
        let reply = whole(async move { answer(&access, &name, arguments).await }).await?;
        // Only a program reads it, so there's no text for a model.
        Ok(json!({"content": [], "structuredContent": {"reply": reply}}))
    }
}

/// Reads a tool's arguments.
fn read<M: Method>(arguments: Value) -> Result<M, RpcError> {
    serde_json::from_value(arguments).map_err(|error| invalid(format!("`{}`: {error}", M::NAME)))
}

/// Writes a tool's reply.
fn reply<M: Method>(reply: M::Reply) -> Result<Value, RpcError> {
    serde_json::to_value(reply).map_err(failed)
}

async fn answer(access: &Access, name: &str, arguments: Value) -> Result<Value, RpcError> {
    match name {
        Describe::NAME => reply::<Describe>(access.describe()),
        MakeInstance::NAME => reply::<MakeInstance>(access.make(read(arguments)?).await?),
        ListInstances::NAME => reply::<ListInstances>(access.instances().await?),
        CloseInstance::NAME => {
            let CloseInstance { instance } = read(arguments)?;
            access.close(&instance).await?;
            reply::<CloseInstance>(())
        }
        TakeLoanCalls::NAME => {
            reply::<TakeLoanCalls>(access.take_loan_calls(read(arguments)?).await?)
        }
        AnswerLoanCall::NAME => {
            reply::<AnswerLoanCall>(access.answer_loan_call(read(arguments)?).await?)
        }
        SayToCall::NAME => reply::<SayToCall>(access.say(read(arguments)?).await?),
        CreateSession::NAME => {
            let created = access.create_session(read(arguments)?).await?;
            reply::<CreateSession>(created)
        }
        ListSessions::NAME => reply::<ListSessions>(access.sessions().await?),
        ReadSession::NAME => {
            let ReadSession { session } = read(arguments)?;
            reply::<ReadSession>(access.read_session(&session).await?)
        }
        ReadConversation::NAME => {
            let messages = access.read_conversation(read(arguments)?).await?;
            reply::<ReadConversation>(messages)
        }
        _ => Err(invalid(format!("there's no tool `{name}`"))),
    }
}

#[async_trait]
impl Handler for Controls {
    fn name(&self) -> &str {
        "iv-control"
    }

    async fn list(&self, _params: Value) -> anyhow::Result<Value> {
        let methods = METHODS.iter().map(|(name, description)| {
            json!({
                "name": name,
                "description": description,
                "inputSchema": {"type": "object"},
            })
        });
        let tools: Vec<Value> = methods.chain(self.runner.listed(RUNNER)).collect();
        Ok(json!({"tools": tools}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        self.run(params, None).await
    }

    async fn call_telling(&self, params: Value, progress: Progress) -> anyhow::Result<Value> {
        self.run(params, Some(progress)).await
    }

    fn extensions(&self) -> Value {
        json!({TASKS: {}, EVENTS: {}})
    }

    async fn extended(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        if method == "events/list" {
            let instance = json!({
                "name": INSTANCE_EVENT,
                "description": "What happens in an instance, from what it was like on.",
                "delivery": ["push"],
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "instance": {"type": "string"},
                        "hold": {
                            "type": "boolean",
                            "description": "Keeps an instance that lasts as long as its client.",
                        },
                    },
                    "required": ["instance"],
                },
                "payloadSchema": {
                    "type": "object",
                    "properties": {"method": {"type": "string"}, "params": {"type": "object"}},
                },
            });
            let text = json!({"type": "string"});
            let loan = json!({
                "name": LOAN_EVENT,
                "description": "The calls to what you lent an instance, to take and answer.",
                "delivery": ["push"],
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "instance": text, "input": text, "secret": text, "lender": text,
                    },
                    "required": ["instance", "input", "secret", "lender"],
                },
                "payloadSchema": instance["payloadSchema"],
            });
            return Ok(json!({"events": [instance, loan]}));
        }
        Ok(self.access.task_request(method, &params).await?)
    }

    async fn subscribe(&self, mut params: Value) -> anyhow::Result<BoxStream<'static, Occurrence>> {
        let arguments = params["arguments"].take();
        let unread = |error| invalid(format!("the arguments: {error}"));
        let access = self.access.clone();
        if params["name"] == LOAN_EVENT {
            let FollowLoan { loan } = serde_json::from_value(arguments).map_err(unread)?;
            let notices = whole(async move { access.follow_loan(loan).await }).await?;
            let notices =
                notices.map(|notice| serde_json::to_value(notice).expect("notices are JSON"));
            return Ok(self.told(LOAN_EVENT, notices.boxed()));
        }
        if params["name"] != INSTANCE_EVENT {
            let message = format!("there's no event `{}`", params["name"]);
            return Err(RpcError::new(-32023, message)
                .with(json!({"kind": "event"}))
                .into());
        }
        let Subscribe { instance, hold } = serde_json::from_value(arguments).map_err(unread)?;
        let attached = whole(async move { access.attach(&instance, hold).await });
        let (attached, listening) = attached.await?;
        let first = serde_json::to_value(Snapshot::Attached(attached))?;
        let notices = listening.stream().map(|mut notice| {
            if let Some(notice) = notice.as_object_mut() {
                notice.shift_remove("jsonrpc");
            }
            notice
        });
        let first = stream::once(async { first });
        Ok(self.told(INSTANCE_EVENT, first.chain(notices).boxed()))
    }
}

impl Controls {
    /// Returns `data` as events `name`. A login lets its client listen only for
    /// as long as it lasts.
    fn told(
        &self,
        name: &'static str,
        data: BoxStream<'static, Value>,
    ) -> BoxStream<'static, Occurrence> {
        let pass = self.access.pass.clone();
        let over = async move {
            match pass {
                Some(pass) => pass.expired().await,
                None => std::future::pending().await,
            }
        };
        data.take_until(Box::pin(over))
            .map(move |data| Occurrence { name, data })
            .boxed()
    }
}
