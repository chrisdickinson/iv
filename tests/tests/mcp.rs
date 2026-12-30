//! Remote profiles, attached to a scripted MCP server.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::ScriptedProvider;
use iv_tests::mcp::{MockServer, serve_http};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::{
    Agent, MemoryStore, ProviderPath, REPLY, Registry, Remote, START, Scope, Services, World,
};
use ivconfig::Config;
use ivcore::{CallOptions, CallOutcome};
use ivllm::{Message, ToolCall};
use serde_json::json;
use tokio::sync::broadcast;

#[tokio::test]
async fn test_remote_tools_attach_and_answer_over_stdio() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "echo".to_owned(),
                arguments: json!({"text": "hi"}),
            }],
        },
        Message::assistant("Done."),
    ]));
    let config = Config::parse(
        r#"
interface echoer {
    tool echo {
        description "Echoes its arguments."
        param text "string"
    }
}
world w {
profile echo "echoer"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    // Two pages; the unselected tool stays hidden.
    let tools = json!([
        {"name": "echo", "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string", "title": "Text"}},
            "required": ["text"],
        }},
        {"name": "other", "inputSchema": {"type": "object"}},
    ]);
    let mut registry = Registry::builtin();
    registry.register_remote(
        "echoer",
        Arc::new(McpServer::new(Transport::Stdio {
            command: env!("CARGO_BIN_EXE_mock-mcp").to_owned(),
            args: Vec::new(),
            env: IndexMap::from([("MOCK_MCP_TOOLS".to_owned(), tools.to_string())]),
            dir: PathBuf::from("."),
        })),
    );
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "a".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                registry
                    .link_profile(&config.worlds["w"]["echo"], Path::new("."))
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
    let outcome = ivcore::spawn(None)
        .call(
            &patch,
            START,
            json!({"message": "echo hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: REPLY.into(),
            data: json!({"text": "Done."}),
        }
    );
    let seen = provider.seen();
    assert_eq!(seen[0].tools, ["echo"]);
    let Some(Message::Tool { content, error, .. }) = seen[1].messages.last() else {
        panic!("{:?}", seen[1].messages);
    };
    assert!(!error, "{content}");
    assert_eq!(content, r#"{"text":"hi"}"#);
}

#[tokio::test]
async fn test_abandoned_calls_are_cancelled_on_the_server() {
    let log = std::env::temp_dir().join(format!("mock-mcp-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let server = McpServer::new(Transport::Stdio {
        command: env!("CARGO_BIN_EXE_mock-mcp").to_owned(),
        args: Vec::new(),
        env: IndexMap::from([("MOCK_MCP_LOG".to_owned(), log.display().to_string())]),
        dir: PathBuf::from("."),
    });
    let connection = server.connect(&Scope::Runner).await.unwrap();
    let call = connection.call("hang", json!({}));
    // Dropped unanswered, as a cancelled Root Frame drops its tool call.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), call)
            .await
            .is_err()
    );
    let mut seen = String::new();
    for _ in 0..50 {
        seen = std::fs::read_to_string(&log).unwrap_or_default();
        if seen.contains("notifications/cancelled") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let _ = std::fs::remove_file(&log);
    let cancelled = seen
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|message| message["method"] == "notifications/cancelled")
        .unwrap_or_else(|| panic!("no cancellation in {seen:?}"));
    assert!(cancelled["params"]["requestId"].is_u64(), "{cancelled}");
}

#[tokio::test]
async fn test_a_server_that_exits_is_reported_with_its_last_words() {
    let server = McpServer::new(Transport::Stdio {
        command: "sh".to_owned(),
        args: vec!["-c".to_owned(), "echo no image set >&2; exit 1".to_owned()],
        env: IndexMap::new(),
        dir: PathBuf::from("."),
    });
    let error = server.connect(&Scope::Runner).await.err().unwrap();
    let error = format!("{error:#}");
    assert!(
        error.contains("the server exited:\nno image set"),
        "{error}"
    );
}

#[tokio::test]
async fn test_unsatisfied_remote_fails_the_root_call() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let config = Config::parse(
        r#"
interface echoer {
    tool echo {
        description "Echoes its arguments."
        param text "string"
    }
}
world w {
profile echo "echoer"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let tools = json!([
        {"name": "echo", "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "integer"}},
            "required": ["text"],
        }},
    ]);
    let command = env!("CARGO_BIN_EXE_mock-mcp");
    let mut registry = Registry::builtin();
    registry.register_remote(
        "echoer",
        Arc::new(McpServer::new(Transport::Stdio {
            command: command.to_owned(),
            args: Vec::new(),
            env: IndexMap::from([("MOCK_MCP_TOOLS".to_owned(), tools.to_string())]),
            dir: PathBuf::from("."),
        })),
    );
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    // Linking doesn't connect; the mismatch surfaces when the agent runs.
    let patch = Agent {
        name: "a".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                registry
                    .link_profile(&config.worlds["w"]["echo"], Path::new("."))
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
    let outcome = ivcore::spawn(None)
        .call(
            &patch,
            START,
            json!({"message": "echo hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    let CallOutcome::Failed { error, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(
        error,
        format!(
            "world of agent `a` failed to attach in scope `owner nobody` (1 problem)\n  profile `echo` \
             (interface `echoer`, mcp `{command}`):\n    tool `echo`, parameter `text`: the spec \
             allows string; the implementation accepts only integer"
        )
    );
    assert!(provider.seen().is_empty());
}

#[tokio::test]
async fn test_drifted_tool_fails_its_calls() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "drift".to_owned(),
                arguments: json!({}),
            }],
        },
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-2".to_owned(),
                name: "echo".to_owned(),
                arguments: json!({"text": "hi"}),
            }],
        },
        Message::assistant("Done."),
    ]));
    let config = Config::parse(
        r#"
interface echoer {
    tool echo {
        description "Echoes its arguments."
        param text "string"
    }
    tool drift {
        description "Changes the server's tools."
    }
}
world w {
profile echo "echoer"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let echo = |kind: &str| {
        json!({"name": "echo", "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": kind}},
            "required": ["text"],
        }})
    };
    let drift = json!({"name": "drift", "inputSchema": {"type": "object"}});
    let command = env!("CARGO_BIN_EXE_mock-mcp");
    let mut registry = Registry::builtin();
    registry.register_remote(
        "echoer",
        Arc::new(McpServer::new(Transport::Stdio {
            command: command.to_owned(),
            args: Vec::new(),
            env: IndexMap::from([
                (
                    "MOCK_MCP_TOOLS".to_owned(),
                    json!([echo("string"), drift]).to_string(),
                ),
                (
                    "MOCK_MCP_DRIFT".to_owned(),
                    json!([echo("integer"), drift]).to_string(),
                ),
            ]),
            dir: PathBuf::from("."),
        })),
    );
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "a".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                registry
                    .link_profile(&config.worlds["w"]["echo"], Path::new("."))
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
    let outcome = ivcore::spawn(None)
        .call(
            &patch,
            START,
            json!({"message": "drift"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    let Some(Message::Tool { content, error, .. }) = seen[2].messages.last() else {
        panic!("{:?}", seen[2].messages);
    };
    assert!(error);
    assert_eq!(
        content,
        &format!(
            "`echo` is unavailable: mcp `{command}` changed it, and it no longer matches its \
             definition (tool `echo`, parameter `text`: the spec allows string; the \
             implementation accepts only integer)"
        )
    );
}

#[tokio::test]
async fn test_remote_tools_answer_over_http_with_a_bearer_token() {
    let provider = Arc::new(ScriptedProvider::new([
        Message::Assistant {
            content: String::new(),
            reasoning: None,
            native: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "echo".to_owned(),
                arguments: json!({"text": "hi"}),
            }],
        },
        Message::assistant("Done."),
    ]));
    let config = Config::parse(
        r#"
interface echoer {
    tool echo {
        description "Echoes its arguments."
        param text "string"
    }
}
world w {
profile echo "echoer"
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let server = MockServer {
        tools: vec![json!({"name": "echo", "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
        }})],
        drift: Vec::new(),
    };
    // Cargo sets `CARGO_PKG_NAME` for tests, so it stands in for a token
    // variable without mutating the environment.
    let address = serve_http(server, Some(env!("CARGO_PKG_NAME").to_owned()));
    let mut registry = Registry::builtin();
    registry.register_remote(
        "echoer",
        Arc::new(McpServer::new(Transport::Http {
            url: format!("http://{address}/mcp"),
            auth: Auth::Bearer {
                env: "CARGO_PKG_NAME".to_owned(),
            },
        })),
    );
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    };
    let patch = Agent {
        name: "a".to_owned(),
        provider: provider.clone(),
        system: "Be brief.".to_owned(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![
                registry
                    .link_profile(&config.worlds["w"]["echo"], Path::new("."))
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
    let outcome = ivcore::spawn(None)
        .call(
            &patch,
            START,
            json!({"message": "echo hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    let Some(Message::Tool { content, error, .. }) = seen[1].messages.last() else {
        panic!("{:?}", seen[1].messages);
    };
    assert!(!error, "{content}");
    assert_eq!(content, r#"{"text":"hi"}"#);
}

#[tokio::test]
async fn test_import_writes_an_interface_the_server_satisfies() {
    let server = MockServer {
        tools: vec![
            json!({"name": "echo", "description": "Echoes its arguments.", "inputSchema": {
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "What to echo."},
                    "mode": {"enum": ["loud", "quiet"]},
                },
                "required": ["text"],
            }}),
            json!({"name": "count", "inputSchema": {
                "type": "object",
                "properties": {"n": {"type": "integer", "minimum": 0}},
            }}),
        ],
        drift: Vec::new(),
    };
    let address = serve_http(server, None);
    let remote = McpServer::new(Transport::Http {
        url: format!("http://{address}/mcp"),
        auth: Auth::None,
    });
    let offers = remote
        .connect(&Scope::Runner)
        .await
        .unwrap()
        .tools()
        .await
        .unwrap();
    let path = Path::new("iv.kdl");
    let source = "world w {\n    profile echoer\n}\n";
    let imported = ivconfig::import(source, path, "", "Echoer", "mock", &offers, &[]).unwrap();
    assert_eq!(
        imported.interface,
        r#"// The tools of mock, from `ivcli import Echoer`; run it again to update them.
interface Echoer {
    tool echo {
        description "Echoes its arguments."
        param text "string" description="What to echo."
        param mode "enum" optional=#true {
            value "loud"
            value "quiet"
        }
        returns "object" open=#true
    }
}"#
    );
    assert_eq!(imported.notes.len(), 1, "{:?}", imported.notes);
    // The profile that named the missing interface now parses.
    Config::parse(&imported.text, path).unwrap();
}
