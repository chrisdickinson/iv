//! Patches written in `iv.kdl`, linked and run.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, host, scratch};
use ivagent::{
    Capability, Deployment, MemoryStore, ProviderBinding, ProviderPath, Registry, Runtime, Services,
};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome};
use ivllm::Message;
use serde_json::{Value, json};
use tokio::sync::broadcast;

const HARNESS: &str = r#"
provider main
world code {
    profile files "ReadFs"
}
instance code "code"
export {
    profile reviewer "patch:reviewer"
    profile review "patch:review" { passing code "code" }
}

patch reviewer {
    hook start {
        param question "string"
        out "reviewer"
    }
    agent reviewer {
        provider "main"
        system "Review code."
        prompt "{{question}}"
        exit verdict {
            param safe "boolean"
        }
        verdict "verdict"
    }
    terminal verdict {
        param safe "boolean"
    }
}
patch review {
    input code "code"
    hook start {
        param path "string"
        out "read"
    }
    call read "code/files/read_file" {
        success "ask"
        error "failed"
    }
    render ask {
        field question "Is this safe to delete?\n\n{{.}}"
        out "review"
    }
    agent review {
        provider "main"
        system "Review code."
        prompt "{{question}}"
        exit verdict {
            param safe "boolean"
        }
        verdict "done"
    }
    terminal done {
        param safe "boolean"
    }
    terminal failed {
        param error "string"
    }
}
"#;

/// Two renders at once, joined for an agent's prompt.
const JOINED: &str = r#"
provider main
export {
    profile review "patch:review"
}
patch review {
    hook start {
        param path "string"
        out "bugs" "style"
    }
    render bugs {
        field report "{{path}} has bugs"
        out "both"
    }
    render style {
        field report "{{path}} has style"
        out "both"
    }
    wait both {
        out "merge"
    }
    agent merge {
        provider "main"
        system "Merge the reports."
        prompt "{{results | json}}"
        reply "done"
    }
    terminal done {
        param text "string"
    }
}
"#;

/// Links `source` with its workspace at `root`, on `provider`.
fn link(source: &str, root: &Path, provider: Arc<ScriptedProvider>) -> Runtime {
    let config = Config::parse(source, Path::new("iv.kdl")).unwrap();
    let providers = IndexMap::from([(
        "main".to_owned(),
        ProviderBinding {
            provider,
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
    build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers,
            instances: &IndexMap::new(),
            factories: &host(root),
            runner: None,
            root,
        })
        .unwrap()
}

async fn run(runtime: &Runtime, input: Value) -> CallOutcome {
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    export
        .call("review", "start", input, CallOptions::default())
        .unwrap()
        .outcome()
        .await
}

#[tokio::test]
async fn test_patch_calls_a_tool_then_an_agent() {
    let root = scratch("patch-review");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("old.rs"), "fn unused() {}").unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant("Nothing calls it."),
        Message::assistant(r#"{"verdict": {"safe": true}}"#),
    ]));
    let runtime = link(HARNESS, &root, provider.clone());
    let outcome = run(&runtime, json!({"path": "old.rs"})).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!({"safe": true}),
        }
    );
    let seen = provider.seen();
    let Message::User { content, .. } = &seen[0].messages[1] else {
        panic!("{:?}", seen[0].messages);
    };
    assert_eq!(content, "Is this safe to delete?\n\nfn unused() {}");
}

#[tokio::test]
async fn test_patch_routes_a_failed_call_to_its_error_edge() {
    let root = scratch("patch-review-missing");
    std::fs::create_dir_all(&root).unwrap();
    let provider = Arc::new(ScriptedProvider::new([]));
    let runtime = link(HARNESS, &root, provider.clone());
    let CallOutcome::Returned { terminal, data } = run(&runtime, json!({"path": "gone.rs"})).await
    else {
        panic!("the patch didn't return");
    };
    assert_eq!(terminal.as_str(), "failed");
    assert!(data["error"].is_string(), "{data}");
    assert!(provider.seen().is_empty());
}

#[tokio::test]
async fn test_an_agent_takes_what_a_wait_joined() {
    let provider = Arc::new(ScriptedProvider::new([Message::assistant("Merged.")]));
    let runtime = link(JOINED, Path::new("."), provider.clone());
    let outcome = run(&runtime, json!({"path": "a.rs"})).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!({"text": "Merged."}),
        }
    );
    let seen = provider.seen();
    let Message::User { content, .. } = &seen[0].messages[1] else {
        panic!("{:?}", seen[0].messages);
    };
    let mut results: Vec<Value> = serde_json::from_str(content).unwrap();
    results.sort_by_key(|result| result["edge"].to_string());
    assert_eq!(
        json!(results),
        json!([
            {"edge": "bugs.out", "data": {"report": "a.rs has bugs"}},
            {"edge": "style.out", "data": {"report": "a.rs has style"}},
        ])
    );
}

#[tokio::test]
async fn test_patch_edges_are_type_checked_when_linked() {
    // `read_file` returns a string; `{{content}}` needs an object.
    let text = HARNESS.replace("{{.}}", "{{content}}");
    let config = Config::parse(&text, Path::new("iv.kdl")).unwrap();
    let providers = IndexMap::from([(
        "main".to_owned(),
        ProviderBinding {
            provider: Arc::new(ScriptedProvider::new([])),
            path: ProviderPath::default(),
            capabilities: [Capability::Tools, Capability::StructuredOutput]
                .into_iter()
                .collect(),
        },
    )]);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(1).0,
        middleware: Arc::new([]),
    };
    let failure = build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers,
            instances: &IndexMap::new(),
            factories: &host("."),
            runner: None,
            root: Path::new("."),
        })
        .unwrap_err();
    assert_eq!(failure.problems.len(), 1, "{failure}");
    let problem = failure.problems[0].to_string();
    assert!(
        problem.starts_with(r#"patch `review`: edge `read.success -> ask` carries {"type":"string"}, which `ask` does not accept"#),
        "{problem}"
    );
}
