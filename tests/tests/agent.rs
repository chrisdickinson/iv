//! Agents, exercised against a scripted provider.

use std::sync::Arc;

use iv_tests::ScriptedProvider;
use ivagent::tools;
use ivagent::{Agent, AllowAll, MemoryStore, REPLY, START, Services, World};
use ivcore::{CallOptions, CallOutcome, Schema, SessionId};
use ivllm::{Message, ToolCall, ToolChoice, ToolDefinition};
use serde_json::json;
use tokio::sync::broadcast;

#[tokio::test]
async fn test_agent_replies_after_tool_use() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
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
        proxy: Arc::new(AllowAll),
    };
    let patch = Agent {
        name: "clock".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![tools::time::profile("time")],
        },
        exits: Vec::new(),
        max_turns: 4,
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
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "submit".to_owned(),
                arguments: json!({"name": "Ada"}),
            }],
        },
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        proxy: Arc::new(AllowAll),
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
        max_turns: 4,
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
    assert_eq!(seen[0].tools, Vec::<String>::new());
    assert_eq!(seen[1].tools, ["submit"]);
    assert_eq!(seen[1].tool_choice, ToolChoice::Required);
}

#[tokio::test]
async fn test_agent_retries_invalid_exit_arguments() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant("Done."),
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "submit".to_owned(),
                arguments: json!({}),
            }],
        },
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            tool_calls: vec![ToolCall {
                id: "call-2".to_owned(),
                name: "submit".to_owned(),
                arguments: json!({"name": "Ada"}),
            }],
        },
    ]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        proxy: Arc::new(AllowAll),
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
        max_turns: 4,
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
    let Some(Message::Tool { error, content, .. }) = seen[2].messages.last() else {
        panic!("expected a tool error, saw {:?}", seen[2].messages.last());
    };
    assert!(error);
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
        proxy: Arc::new(AllowAll),
    };
    let patch = Agent {
        name: "chat".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World::default(),
        exits: Vec::new(),
        max_turns: 4,
    }
    .build(services)
    .unwrap();
    let harness = ivcore::spawn(None);
    let options = CallOptions {
        session: Some(SessionId::generate()),
        caller: None,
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
        proxy: Arc::new(AllowAll),
    };
    let inner = Agent {
        name: "helper".to_owned(),
        provider: Arc::new(ScriptedProvider::new([
            Message::assistant("Thinking it over."),
            Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: vec![ToolCall {
                    id: "call-1".to_owned(),
                    name: "answer".to_owned(),
                    arguments: json!({"text": "hi back"}),
                }],
            },
        ])),
        system: String::new(),
        prompt: "{{question}}".parse().unwrap(),
        world: World::default(),
        exits: vec![ToolDefinition {
            name: "answer".to_owned(),
            description: "Answers.".to_owned(),
            parameters: Schema::object([("text", Schema::string())]),
        }],
        max_turns: 4,
    }
    .build(services.clone())
    .unwrap();
    let outer_provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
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
        max_turns: 4,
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
