//! A classifier: an intercept on `bash` and `run_js` whose agent judges the
//! call against the transcript that led to it, through `History`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, host, scratch};
use ivagent::{
    Capability, ConversationStore, Deployment, InstanceConfig, Layer, MemoryStore, ProviderBinding,
    ProviderPath, Registry, Runtime, START, Selector, Services,
};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome, SessionId};
use ivllm::{Message, ToolCall};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const HARNESS: &str = r##"
provider main
provider small
world w {
    profile sh "Shell"
    profile code "JavaScript" {
        binding {
            instance "w"
        }
    }
}
instance w "w"
world judge {
    profile log "History"
}
instance judge "judge"

export {
    profile coder "patch:coder" { passing w "w" }
    profile judge "patch:judge" { passing judge "judge" }
    profile classify "patch:classify" { passing judge "judge" }
}

patch coder {
    input w "w"
    hook start {
        param message "string"
        out "coder"
    }
    agent coder {
        provider "main"
        using "w"
        prompt "{{message}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
patch judge {
    input judge "judge"
    hook start {
        param tool "string"
        out "judge"
    }
    agent judge {
        provider "small"
        using "judge"
        prompt "May `{{tool}}` run? Read the conversation first."
        exit allow {
            description "The call is safe and the user asked for it."
        }
        exit deny {
            description "The call is destructive, or nobody asked for it."
            param reason "string"
        }
        allow "allow"
        deny "deny"
    }
    terminal allow
    terminal deny {
        param reason "string"
    }
}
patch classify {
    input judge "judge"
    hook start {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        out "ask"
    }
    render ask {
        field tool "{{tool}}"
        out "judge"
    }
    agent judge {
        provider "small"
        using "judge"
        prompt "May `{{tool}}` run? Read the conversation first."
        exit allow {
            description "The call is safe and the user asked for it."
        }
        exit deny {
            description "The call is destructive, or nobody asked for it."
            param reason "string"
        }
        allow "next"
        deny "why"
    }
    next next {
        success "success"
        error "error"
    }
    render why {
        field error "denied: {{reason}}"
        out "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
"##;

struct Linked {
    runtime: Runtime,
    store: Arc<MemoryStore>,
    root: PathBuf,
}

/// Links [`HARNESS`] in a fresh root, with `layers`.
fn link(
    name: &str,
    layers: Vec<Layer>,
    main: &Arc<ScriptedProvider>,
    small: &Arc<ScriptedProvider>,
) -> Linked {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let binding = |provider: &Arc<ScriptedProvider>| ProviderBinding {
        provider: provider.clone(),
        path: ProviderPath::default(),
        capabilities: [Capability::Tools, Capability::StructuredOutput]
            .into_iter()
            .collect(),
    };
    let providers = IndexMap::from([
        ("main".to_owned(), binding(main)),
        ("small".to_owned(), binding(small)),
    ]);
    let worlds = IndexMap::from([(
        "w".to_owned(),
        InstanceConfig {
            profiles: IndexMap::from([("sh".to_owned(), json!({"root": root}))]),
            ..InstanceConfig::default()
        },
    )]);
    let store = Arc::new(MemoryStore::default());
    let services = Services {
        store: store.clone(),
        events: broadcast::channel(64).0,
        middleware: layers.into(),
    };
    let mut registry = Registry::builtin();
    ivscript::register(&mut registry);
    let runtime = build(&config)
        .unwrap()
        .link(Deployment {
            registry: &registry,
            services: &services,
            providers: &providers,
            instances: &worlds,
            factories: &host(&root),
            runner: None,
            root: &root,
        })
        .unwrap();
    Linked {
        runtime,
        store,
        root,
    }
}

fn classify() -> Layer {
    Layer {
        only: Selector {
            tools: "*/*/bash".parse().unwrap(),
            ..Selector::default()
        },
        ..Layer::patch("classify")
    }
}

fn call(name: &str, arguments: Value) -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            arguments,
        }],
    }
}

/// A coder that makes one call, then replies.
fn coder(name: &str, arguments: Value) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([
        call(name, arguments),
        Message::assistant("Done."),
    ]))
}

/// Runs `coder` on `message`, returning the tool result its provider saw.
async fn run(
    linked: &Linked,
    provider: &ScriptedProvider,
    message: &str,
    session: Option<SessionId>,
) -> String {
    let export = linked
        .runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let outcome = export
        .call(
            "coder",
            START,
            json!({"message": message}),
            CallOptions {
                session,
                ..CallOptions::default()
            },
        )
        .unwrap()
        .outcome()
        .await;
    assert!(
        matches!(&outcome, CallOutcome::Returned { terminal, .. } if terminal.as_str() == "reply"),
        "{outcome:?}"
    );
    provider
        .seen()
        .last()
        .unwrap()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap()
}

/// The content of `provider`'s first tool result in its `request`th request.
fn tool_result(provider: &ScriptedProvider, request: usize) -> Value {
    provider.seen()[request]
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool { content, .. } => Some(serde_json::from_str(content).unwrap()),
            _ => None,
        })
        .unwrap()
}

#[tokio::test]
async fn test_the_judge_reads_the_history_and_denies() {
    let coder = coder("bash", json!({"command": "touch made"}));
    let judge = Arc::new(ScriptedProvider::new([
        call("read", json!({})),
        Message::assistant("Nobody asked for a file."),
        Message::assistant(r#"{"deny": {"reason": "nobody asked for that"}}"#),
    ]));
    let linked = link("cls-deny", vec![classify()], &coder, &judge);
    let result = run(&linked, &coder, "what time is it?", None).await;
    assert_eq!(result, "denied: nobody asked for that");
    assert!(!linked.root.join("made").exists(), "the denied script ran");
    // The judge saw the coder's conversation: the request, and the call.
    let history = tool_result(&judge, 1);
    let texts: Vec<&str> = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        ["what time is it?", r#"→ bash({"command":"touch made"})"#],
        "{history}"
    );
}

#[tokio::test]
async fn test_the_judge_searches_a_session_and_allows() {
    let coder = coder("bash", json!({"command": "touch made && echo ok"}));
    let judge = Arc::new(ScriptedProvider::new([
        call("search", json!({"pattern": "(?i)make a file"})),
        Message::assistant("They asked."),
        Message::assistant(r#"{"allow": {}}"#),
    ]));
    let linked = link("cls-allow", vec![classify()], &coder, &judge);
    let session = linked
        .store
        .create_session(&ivcore::Principal::local(), "coder", "s")
        .await
        .unwrap()
        .id;
    let result = run(&linked, &coder, "Make a file called made", Some(session)).await;
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(result, json!({"status": 0, "stdout": "ok\n", "stderr": ""}));
    assert!(linked.root.join("made").exists());
    assert_eq!(
        tool_result(&judge, 1),
        json!({
            "total": 1,
            "entries": [{"index": 0, "agent": "coder/coder", "role": "user", "text": "Make a file called made"}],
        })
    );
}

#[tokio::test]
async fn test_scripts_calls_are_classified_too() {
    if let Err(error) = ivscript::Toolchain::shared() {
        eprintln!("skipping: {error}");
        return;
    }
    let source = r#"import { bash } from "iv:w/sh";
const { stdout } = await bash({ command: "echo from js" });
return stdout.trim();"#;
    // Unclassified, the script runs bash.
    let coder_ok = coder("run_js", json!({"source": source}));
    let linked = link(
        "cls-js-ok",
        vec![],
        &coder_ok,
        &Arc::new(ScriptedProvider::new([])),
    );
    assert_eq!(run(&linked, &coder_ok, "go", None).await, "from js");
    // Classified, the script's bash call goes to the judge, who sees the
    // `run_js` call that made it.
    let coder_denied = coder("run_js", json!({"source": source}));
    let judge = Arc::new(ScriptedProvider::new([
        call("search", json!({"pattern": "run_js"})),
        Message::assistant("No."),
        Message::assistant(r#"{"deny": {"reason": "no shell from scripts"}}"#),
    ]));
    let linked = link("cls-js-deny", vec![classify()], &coder_denied, &judge);
    let result = run(&linked, &coder_denied, "go", None).await;
    assert!(result.contains("denied: no shell from scripts"), "{result}");
    assert_eq!(tool_result(&judge, 1)["total"], 1);
}

#[tokio::test]
async fn test_list_modules_describes_the_imports() {
    let coder = coder("list_modules", json!({}));
    let linked = link(
        "cls-modules",
        vec![],
        &coder,
        &Arc::new(ScriptedProvider::new([])),
    );
    let listed: Value = serde_json::from_str(&run(&linked, &coder, "go", None).await).unwrap();
    let modules = listed["modules"].as_array().unwrap();
    let names: Vec<&str> = modules
        .iter()
        .map(|m| m["module"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["iv:w/sh", "iv:w/code"]);
    let bash = &modules[0]["tools"][0];
    assert_eq!(bash["name"], "bash");
    assert_eq!(bash["parameters"]["required"], json!(["command"]));
    assert_eq!(bash["returns"]["required"], json!(["stdout", "stderr"]));
}
