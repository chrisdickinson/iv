//! Agents, exercised against a scripted provider.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::ScriptedProvider;
use ivagent::tools::patch::MAX_DEPTH;
use ivagent::{
    Agent, Capability, ConversationStore, Deployment, MemoryStore, NewConversation,
    ProviderBinding, ProviderPath, REPLY, Registry, START, Services, World, tools,
};
use ivconfig::Config;
use ivcore::{CallOptions, CallOutcome, RecordId, Schema, SessionId};
use ivllm::{
    ConversationStatus, FinishReason, Message, Response, ToolCall, ToolChoice, ToolDefinition,
    Usage,
};
use serde_json::json;
use tokio::sync::broadcast;

#[tokio::test]
async fn test_agent_replies_after_tool_use() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "now".to_owned(),
                arguments: json!({}),
            }],
        },
        Message::assistant("It is now."),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let config = Config::parse(
        r#"
world w {
profile time "Time"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let patch = Agent {
        name: "clock".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                Registry::builtin()
                    .link_profile(&config.worlds["w"]["time"], Path::new("."))
                    .unwrap()
                    .instantiate(&ProviderPath::default())
                    .unwrap(),
            ],
        },
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &patch,
            START,
            json!({"message": "time?"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "It is now."}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].tools, ["now"]);
    let roles: Vec<_> = seen[1].messages.iter().map(Message::role).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
}

#[tokio::test]
async fn test_agent_exits_through_named_terminal() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant("Ada, I think."),
        Message::assistant(r#"{"submit": {"name": "Ada"}}"#),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "namer".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "Name a {{thing}}.".parse().unwrap(),
        world: World::default(),
        exits: vec![ToolDefinition {
            name: "submit".to_owned(),
            description: "Submits a name.".to_owned(),
            parameters: Schema::object([("name", Schema::string())]),
        }],
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &patch,
            START,
            json!({"thing": "cat"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "submit".into(),
            data: json!({"name": "Ada"}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen[0].format, None);
    assert_eq!(seen[1].tools, Vec::<String>::new());
    assert_eq!(
        seen[1].format,
        Some(
            Schema::object([("submit", Schema::object([("name", Schema::string())]))])
                .describe("Submits a name.")
        )
    );
}

#[tokio::test]
async fn test_agent_retries_invalid_exit_arguments() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant("Done."),
        Message::assistant(r#"{"submit": {}}"#),
        Message::assistant(r#"{"submit": {"name": "Ada"}}"#),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "namer".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "Name something.".parse().unwrap(),
        world: World::default(),
        exits: vec![ToolDefinition {
            name: "submit".to_owned(),
            description: "Submits a name.".to_owned(),
            parameters: Schema::object([("name", Schema::string())]),
        }],
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(&patch, START, json!({}), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "submit".into(),
            data: json!({"name": "Ada"}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen.len(), 3);
    let Some(Message::User { content, .. }) = seen[2].messages.last() else {
        panic!("expected a retry prompt, saw {:?}", seen[2].messages.last());
    };
    assert!(
        content.contains("missing required property `name`"),
        "{content}"
    );
}

#[tokio::test]
async fn test_session_resumes_inactive_conversation() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant("first"),
        Message::assistant("second"),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let options = CallOptions {
        session: Some(SessionId::generate()),
        caller: None,
        ..CallOptions::default()
    };
    for message in ["one", "two"] {
        harness
            .call(&patch, START, json!({"message": message}), options.clone())
            .unwrap()
            .outcome()
            .await;
    }
    let seen = provider.seen();
    assert_eq!(
        seen[1].messages,
        [
            Message::system("Be brief."),
            Message::user("one"),
            Message::assistant("first"),
            Message::user("two"),
        ]
    );
}

#[tokio::test]
async fn test_patch_tool_calls_subagent() {
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let inner = Agent {
        name: "helper".to_owned(),
        provider: Arc::new(ScriptedProvider::new([
            Message::assistant("Thinking it over."),
            Message::assistant(r#"{"answer": {"text": "hi back"}}"#),
        ])),
        system: String::new(),
        prompt: "{{question}}".parse().unwrap(),
        world: World::default(),
        exits: vec![ToolDefinition {
            name: "answer".to_owned(),
            description: "Answers.".to_owned(),
            parameters: Schema::object([("text", Schema::string())]),
        }],
        max_turns: Some(4),
    }
    .build(services.clone())
    .unwrap();
    let outer_provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "helper".to_owned(),
                arguments: json!({"question": "hi"}),
            }],
        },
        Message::assistant("It said hi back."),
    ]));
    let outer = Agent {
        name: "boss".to_owned(),
        provider: outer_provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                tools::patch::profile("helper", "Asks the helper.".to_owned(), inner, START.into())
                    .unwrap(),
            ],
        },
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &outer,
            START,
            json!({"message": "ask"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "It said hi back."}),
        }
    );
    let seen = outer_provider.seen();
    assert_eq!(
        seen[1].messages.last(),
        Some(&Message::Tool {
            call_id: "call-1".to_owned(),
            name: "helper".to_owned(),
            content: json!({"terminal": "answer", "output": {"text": "hi back"}}).to_string(),
            error: false,
        })
    );
}

#[tokio::test]
async fn test_agent_calls_itself_up_to_the_depth_limit() {
    let config = Config::parse(
        r#"
provider main
world r {
    profile r "patch:r" { passing r "r"; as "r" }
}
instance r "r"
export {
    profile r "patch:r" { passing r "r" }
}

patch r {
    input r "r"
    hook start {
        param message "string"
        out "r"
    }
    agent r {
        provider "main"
        using "r"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let image = ivconfig::build(&config).unwrap();
    // Each level calls itself until the call past the limit fails; then each
    // replies, innermost first.
    let call = |n: usize| Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: format!("call-{n}"),
            name: "r".to_owned(),
            arguments: json!({"message": "deeper"}),
        }],
    };
    let provider = Arc::new(ScriptedProvider::new(
        (0..MAX_DEPTH)
            .map(call)
            .chain((0..MAX_DEPTH).map(|_| Message::assistant("done"))),
    ));
    let providers = IndexMap::from([(
        "main".to_owned(),
        ProviderBinding {
            provider: provider.clone(),
            path: ProviderPath::default(),
            capabilities: [Capability::Tools, Capability::StructuredOutput]
                .into_iter()
                .collect(),
        },
    )]);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([]),
    };
    let runtime = image
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers,
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            runner: None,
            root: Path::new("."),
        })
        .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = runtime
        .instantiate(&harness, ivcore::Principal::local(), IndexMap::new())
        .unwrap()
        .call("r", START, json!({"message": "go"}), CallOptions::default())
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "done"}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen.len(), 2 * MAX_DEPTH);
    let Some(Message::Tool { content, error, .. }) = seen[MAX_DEPTH].messages.last() else {
        panic!("{:?}", seen[MAX_DEPTH].messages.last());
    };
    assert!(error, "{content}");
    assert!(
        content.contains(&format!("the limit is {MAX_DEPTH}")),
        "{content}"
    );
}

// MARK: Recovery

#[tokio::test]
async fn test_agent_replies_without_tools_when_turns_run_out() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "now".to_owned(),
                arguments: json!({}),
            }],
        },
        Message::assistant("Partial answer."),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let config = Config::parse(
        r#"
world w {
profile time "Time"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let patch = Agent {
        name: "clock".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                Registry::builtin()
                    .link_profile(&config.worlds["w"]["time"], Path::new("."))
                    .unwrap()
                    .instantiate(&ProviderPath::default())
                    .unwrap(),
            ],
        },
        exits: Vec::new(),
        max_turns: Some(1),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &patch,
            START,
            json!({"message": "time?"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "Partial answer."}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen[1].tool_choice, ToolChoice::None);
    let roles: Vec<_> = seen[1].messages.iter().map(Message::role).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "user"]);
}

#[tokio::test]
async fn test_failed_conversation_is_resumable() {
    // The script runs out on the first request, failing the call.
    let provider = Arc::new(ScriptedProvider::new([]));
    let store = Arc::new(MemoryStore::default());
    let services = Services {
        store: store.clone(),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider,
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let session = SessionId::generate();
    let options = CallOptions {
        session: Some(session),
        caller: None,
        ..CallOptions::default()
    };
    let outcome = harness
        .call(&patch, START, json!({"message": "one"}), options)
        .unwrap()
        .outcome()
        .await;
    assert!(matches!(outcome, CallOutcome::Failed { .. }));
    // The conversation is settled by a spawned task.
    let mut resumable = None;
    for _ in 0..100 {
        resumable = store.resumable(session, "chat").await.unwrap();
        if resumable.is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(resumable.is_some());
}

#[tokio::test]
async fn test_resume_answers_interrupted_tool_calls() {
    let provider = Arc::new(ScriptedProvider::new([Message::assistant("resumed")]));
    let store = Arc::new(MemoryStore::default());
    let session = SessionId::generate();
    let conversation = store
        .create_conversation(NewConversation {
            agent: "chat",
            session: Some(session),
            record: RecordId::generate(),
            provider: "scripted",
            model: "script",
        })
        .await
        .unwrap();
    let interrupted = ToolCall {
        id: "call-1".to_owned(),
        name: "now".to_owned(),
        arguments: json!({}),
    };
    for message in [
        Message::user("one"),
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![interrupted],
        },
    ] {
        store.append(conversation, &message).await.unwrap();
    }
    store
        .set_status(conversation, ConversationStatus::Inactive)
        .await
        .unwrap();
    let services = Services {
        store,
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let options = CallOptions {
        session: Some(session),
        caller: None,
        ..CallOptions::default()
    };
    harness
        .call(&patch, START, json!({"message": "two"}), options)
        .unwrap()
        .outcome()
        .await;
    let seen = provider.seen();
    assert_eq!(
        seen[0].messages[2..],
        [
            Message::Tool {
                call_id: "call-1".to_owned(),
                name: "now".to_owned(),
                content: "interrupted before completing".to_owned(),
                error: true,
            },
            Message::user("two"),
        ]
    );
}

#[tokio::test]
async fn test_agent_continues_after_truncated_response() {
    let provider = Arc::new(ScriptedProvider::responses([
        Response {
            message: Message::Assistant {
                content: String::new(),
                reasoning: Some("Hmm. Let me think again.".to_owned()),
                native: None,
                tool_calls: Vec::new(),
            },
            finish: FinishReason::Length,
            usage: Usage::default(),
        },
        Response {
            message: Message::assistant("Decided."),
            finish: FinishReason::Stop,
            usage: Usage::default(),
        },
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &patch,
            START,
            json!({"message": "decide"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "Decided."}),
        }
    );
    let roles: Vec<_> = provider.seen()[1]
        .messages
        .iter()
        .map(Message::role)
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
}

#[tokio::test]
async fn test_agent_asks_for_text_when_reply_is_only_reasoning() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: Some("The answer is 4.".to_owned()),
            native: None,
            tool_calls: Vec::new(),
        },
        Message::assistant("4"),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let outcome = harness
        .call(
            &patch,
            START,
            json!({"message": "2 + 2?"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "4"}),
        }
    );
    let roles: Vec<_> = provider.seen()[1]
        .messages
        .iter()
        .map(Message::role)
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
}

#[tokio::test]
async fn test_repeated_call_with_same_result_is_flagged() {
    let read = |id: &str| Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: id.to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "Cargo.toml"}),
        }],
    };
    let provider = Arc::new(ScriptedProvider::new([
        read("call-1"),
        read("call-2"),
        Message::assistant("done"),
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let config = Config::parse(
        r#"
world w {
profile files "ReadFs"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let patch = Agent {
        name: "reader".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                Registry::builtin()
                    .link_profile(
                        &config.worlds["w"]["files"],
                        Path::new(env!("CARGO_MANIFEST_DIR")),
                    )
                    .unwrap()
                    .instantiate(&ProviderPath::default())
                    .unwrap(),
            ],
        },
        exits: Vec::new(),
        max_turns: Some(4),
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    harness
        .call(
            &patch,
            START,
            json!({"message": "read it twice"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    let results: Vec<_> = provider.seen()[2]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert!(results[0].contains("[package]"), "{}", results[0]);
    assert!(results[1].starts_with("Same result"), "{}", results[1]);
}
