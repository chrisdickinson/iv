//! Jobs: an agent's slow tool calls, detached so the conversation goes on.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::ScriptedProvider;
use ivagent::tools::patch::Agents;
use ivagent::{
    Agent, Caller, Layer, LayerKind, MemoryStore, REPLY, START, Selector, Services, Site, Stack,
    Tool, ToolImpl, ToolProfile, World,
};
use ivcore::{ActionContext, CallOptions, CallOutcome, Schema};
use ivllm::{Message, ToolCall, ToolDefinition};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Writes a line of output, sleeps, then returns `"built"`. It yields after
/// a millisecond, as `background yield_secs=0.001` would set.
struct Build(Duration);

#[async_trait]
impl ToolImpl for Build {
    async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
        if let Some(output) = ivagent::jobs::output() {
            output.write(b"Compiling iv\n");
        }
        tokio::time::sleep(self.0).await;
        Ok(json!("built"))
    }

    fn yield_after(&self) -> Option<Duration> {
        Some(Duration::from_millis(1))
    }
}

fn call(id: &str, name: &str, arguments: Value) -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }],
    }
}

fn agent(provider: Arc<ScriptedProvider>, build: Build) -> Agent {
    Agent {
        name: "builder".to_owned(),
        provider,
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![ToolProfile {
                name: "cargo".to_owned(),
                instructions: None,
                tools: vec![Tool {
                    definition: ToolDefinition {
                        name: "build".to_owned(),
                        description: "Builds.".to_owned(),
                        parameters: Schema::object(Vec::<(&str, Schema)>::new()),
                    },
                    implementation: Arc::new(build),
                }],
                attachment: None,
            }],
        },
        exits: Vec::new(),
        max_turns: Some(6),
    }
}

async fn run(agent: Agent) -> CallOutcome {
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = agent.build(services).unwrap();
    ivcore::spawn(None)
        .call(
            &patch,
            START,
            json!({"message": "build it"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await
}

#[tokio::test]
async fn test_quiet_agent_hears_when_its_job_ends() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        Message::assistant("Building in the background."),
        Message::assistant("It built."),
    ]));
    let outcome = run(agent(provider.clone(), Build(Duration::from_millis(50)))).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "It built."}),
        }
    );
    let seen = provider.seen();
    assert!(
        seen[0].tools.contains(&"job_wait".to_owned()),
        "{:?}",
        seen[0].tools
    );
    // The call's result is a placeholder naming the job, with its output.
    let Some(Message::Tool { content, .. }) = seen[1].messages.last() else {
        panic!("expected the build's result");
    };
    let placeholder: Value = serde_json::from_str(content).unwrap();
    assert_eq!(placeholder["id"], "j1");
    assert_eq!(placeholder["status"], "running");
    assert_eq!(placeholder["tail"], "Compiling iv\n");
    // Going quiet parked the conversation until the job ended.
    let Some(Message::User { content, .. }) = seen[2].messages.last() else {
        panic!("expected a notice");
    };
    assert!(content.starts_with("Background jobs ended:"), "{content}");
    assert!(content.contains(r#""result":"built""#), "{content}");
}

#[tokio::test]
async fn test_job_wait_returns_the_result_once() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        call("c2", "job_wait", json!({"ids": ["j1"], "timeout_secs": 5})),
        Message::assistant("It built."),
    ]));
    let outcome = run(agent(provider.clone(), Build(Duration::from_millis(50)))).await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    let Some(Message::Tool { content, .. }) = seen[2].messages.last() else {
        panic!("expected job_wait's result");
    };
    let ended: Value = serde_json::from_str(content).unwrap();
    assert_eq!(ended["result"], "built");
    // `job_wait` told the model, so no notice repeats it.
    assert!(
        !seen[2].messages.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content.starts_with("Background jobs ended")
        )),
        "the end was announced twice"
    );
}

#[tokio::test]
async fn test_unfinished_jobs_end_with_the_call() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        call("c2", "job_cancel", json!({"id": "j1"})),
        Message::assistant("Cancelled."),
    ]));
    let outcome = run(agent(provider.clone(), Build(Duration::from_secs(60)))).await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    let Some(Message::Tool { content, .. }) = seen[2].messages.last() else {
        panic!("expected job_cancel's result");
    };
    assert!(content.contains(r#""status":"cancelled""#), "{content}");
}

#[test]
fn test_background_applies_to_agents_only() {
    let layers = [Layer {
        only: Selector {
            interface: Some("Command".to_owned()),
            ..Selector::default()
        },
        kind: LayerKind::Background {
            yield_after: Duration::from_secs(10),
        },
    }];
    let stack = Stack::new(&layers, &Arc::new(Agents::new(IndexMap::new())));
    let site = |interface: &str| Site {
        world: "w".to_owned(),
        instance: "w".to_owned(),
        profile: "p".to_owned(),
        interface: interface.to_owned(),
        tool: "run".to_owned(),
        minted: None,
        factory: None,
    };
    let tool = plain();
    let wrap = |site: &Site, caller| stack.wrap(site, caller, tool.clone(), &Schema::any());
    assert_eq!(
        wrap(&site("Command"), Caller::Agent).yield_after(),
        Some(Duration::from_secs(10))
    );
    assert_eq!(wrap(&site("Command"), Caller::Patch).yield_after(), None);
    assert_eq!(wrap(&site("ReadFs"), Caller::Agent).yield_after(), None);
}

/// A tool that never yields on its own.
fn plain() -> Arc<dyn ToolImpl> {
    struct Plain;
    #[async_trait]
    impl ToolImpl for Plain {
        async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
            Ok(Value::Null)
        }
    }
    Arc::new(Plain)
}

#[tokio::test]
async fn test_cancelling_a_job_from_outside_lets_the_agent_finish() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        // Quiet with the job open, so the agent idles until it ends.
        Message::assistant("Building in the background."),
        Message::assistant("The build was cancelled."),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = agent(provider.clone(), Build(Duration::from_secs(600)))
        .build(services)
        .unwrap();
    let harness = ivcore::spawn(None);
    let call = harness
        .call(
            &patch,
            START,
            json!({"message": "build it"}),
            CallOptions::default(),
        )
        .unwrap();
    // Cancel the job's Root Frame, as a TUI or supervisor would.
    let job = harness
        .tree()
        .wait_for(|tree| {
            tree.records.iter().any(|record| {
                record
                    .caller
                    .as_deref()
                    .and_then(ivagent::jobs::job_of)
                    .is_some_and(|(_, id)| id == "j1")
            })
        })
        .await
        .unwrap()
        .records
        .iter()
        .find(|record| {
            record
                .caller
                .as_deref()
                .and_then(ivagent::jobs::job_of)
                .is_some_and(|(_, id)| id == "j1")
        })
        .unwrap()
        .id;
    // Once the quiet reply is in, the agent is idling on the open job.
    while provider.seen().len() < 2 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    harness.cancel(job);
    let outcome = tokio::time::timeout(Duration::from_secs(5), call.outcome())
        .await
        .expect("cancelling the job ends the wait");
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "The build was cancelled."}),
        }
    );
    let seen = provider.seen();
    let Some(Message::User { content, .. }) = seen[2].messages.last() else {
        panic!("expected a notice");
    };
    assert!(content.contains(r#""status":"cancelled""#), "{content}");
}

#[tokio::test]
async fn test_running_out_of_turns_cancels_open_jobs_as_ended() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        Message::assistant("Out of turns; the build was cancelled."),
    ]));
    let mut builder = agent(provider.clone(), Build(Duration::from_secs(600)));
    builder.max_turns = Some(1);
    let outcome = tokio::time::timeout(Duration::from_secs(5), run(builder))
        .await
        .expect("an open job doesn't hold the call past its budget");
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "Out of turns; the build was cancelled."}),
        }
    );
    // The last turn hears the job was cancelled, then that it's out of turns.
    let seen = provider.seen();
    let users: Vec<&str> = seen[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    let [.., notice, budget] = users.as_slice() else {
        panic!("expected a notice and the budget message: {users:?}");
    };
    assert!(notice.starts_with("Background jobs ended:"), "{notice}");
    assert!(notice.contains(r#""status":"cancelled""#), "{notice}");
    assert!(budget.contains("budget of 1 turns"), "{budget}");
}

/// Takes `delay` over each completion, as a local model does.
struct Slow {
    inner: Arc<ScriptedProvider>,
    delay: Duration,
}

#[async_trait]
impl ivllm::Provider for Slow {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    async fn complete(
        &self,
        request: ivllm::Request<'_>,
    ) -> Result<ivllm::Response, ivllm::ProviderError> {
        tokio::time::sleep(self.delay).await;
        self.inner.complete(request).await
    }
}

#[tokio::test]
async fn test_a_job_that_ends_while_the_model_replies_is_still_announced() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        // The job ends while this reply is being generated, so when it comes
        // back quiet, nothing is running, but the model hasn't heard.
        Message::assistant("Building in the background."),
        Message::assistant("It built."),
    ]));
    let mut builder = agent(provider.clone(), Build(Duration::from_millis(20)));
    builder.provider = Arc::new(Slow {
        inner: provider.clone(),
        delay: Duration::from_millis(100),
    });
    let outcome = run(builder).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "It built."}),
        }
    );
    let seen = provider.seen();
    let Some(Message::User { content, .. }) = seen[2].messages.last() else {
        panic!("expected a notice");
    };
    assert!(content.starts_with("Background jobs ended:"), "{content}");
}

/// Starts `agent`, returning its call and the inbox its conversation posts.
async fn start_with_inbox(
    agent: Agent,
) -> (
    ivcore::Call,
    Arc<ivagent::inbox::Inbox>,
    ivcore::HarnessHandle,
) {
    let (events, mut receiver) = broadcast::channel(64);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events,
        middleware: Arc::new([]),
    };
    let patch = agent.build(services).unwrap();
    let harness = ivcore::spawn(None);
    let call = harness
        .call(
            &patch,
            START,
            json!({"message": "build it"}),
            CallOptions::default(),
        )
        .unwrap();
    let inbox = loop {
        if let ivagent::AgentEvent::Inbox { inbox, .. } = receiver.recv().await.unwrap() {
            break inbox;
        }
    };
    (call, inbox, harness)
}

#[tokio::test]
async fn test_what_the_user_says_mid_turn_arrives_at_the_turn_boundary() {
    let provider = Arc::new(ScriptedProvider::new([
        // A tool that never becomes a job, so the turns are fixed.
        call("c1", "job_list", json!({})),
        Message::assistant("No jobs; and hi."),
    ]));
    let mut builder = agent(provider.clone(), Build(Duration::ZERO));
    builder.provider = Arc::new(Slow {
        inner: provider.clone(),
        delay: Duration::from_millis(100),
    });
    let (call, inbox, _harness) = start_with_inbox(builder).await;
    // While the first completion is in flight.
    tokio::time::sleep(Duration::from_millis(30)).await;
    inbox.say("also, say hi", None);
    let outcome = call.outcome().await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    // Not in the turn it arrived during, but before the next.
    assert!(!seen[0].messages.iter().any(said("also, say hi")));
    assert!(seen[1].messages.iter().any(said("also, say hi")));
}

#[tokio::test]
async fn test_what_the_user_says_wakes_a_conversation_waiting_on_a_job() {
    let provider = Arc::new(ScriptedProvider::new([
        call("c1", "build", json!({})),
        Message::assistant("Building in the background."),
        call("c2", "job_cancel", json!({"id": "j1"})),
        Message::assistant("Stopped."),
    ]));
    let builder = agent(provider.clone(), Build(Duration::from_secs(600)));
    let (call, inbox, _harness) = start_with_inbox(builder).await;
    // Once the quiet reply is in, the conversation idles on the open job.
    while provider.seen().len() < 2 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    inbox.say("stop the build", None);
    let outcome = tokio::time::timeout(Duration::from_secs(5), call.outcome())
        .await
        .expect("the user's message ends the wait");
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "Stopped."}),
        }
    );
    let seen = provider.seen();
    assert!(
        matches!(seen[2].messages.last(), Some(Message::User { content, .. }) if content == "stop the build")
    );
    // Cancelling it itself, the model gets no notice of the cancellation.
    assert!(!seen[3].messages.iter().any(|message| matches!(
        message,
        Message::User { content, .. } if content.starts_with("Background jobs ended")
    )));
}

fn said(text: &'static str) -> impl Fn(&Message) -> bool {
    move |message| matches!(message, Message::User { content, .. } if content == text)
}
