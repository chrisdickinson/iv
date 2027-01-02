//! Instances an image goes without, or that a client lends it.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, instantiate};
use ivagent::{
    Capability, Deployment, MemoryStore, ProviderBinding, ProviderPath, Registry, Services,
};
use ivcore::{CallOptions, CallOutcome};
use ivllm::Message;
use serde_json::json;
use tokio::sync::broadcast;

const DESK: &str = r#"
provider main

world Desk {
    profile files "ReadFs"
    profile shell "Shell" optional=#true
}
input desk "Desk" optional=#true

export {
    profile chat "patch:chat" { passing desk "desk" }
    profile read "patch:read" { passing desk "desk" }
}

patch chat {
    input desk "Desk" optional=#true
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        system "Help."
        using "desk"
        reply "reply"
    }
    terminal reply { param text "string" }
}

patch read {
    input desk "Desk" optional=#true
    hook start {
        param path "string"
        out "file"
    }
    call file "desk/files/read_file" {
        success "done"
        error "failed"
    }
    terminal done { returns "string" }
    terminal failed { param error "string" }
}
"#;

fn providers(provider: &Arc<ScriptedProvider>) -> IndexMap<String, ProviderBinding> {
    let binding = ProviderBinding {
        provider: provider.clone(),
        path: ProviderPath::default(),
        capabilities: [Capability::Tools].into(),
    };
    IndexMap::from([("main".to_owned(), binding)])
}

#[tokio::test]
async fn test_an_image_goes_without_what_nobody_passes() {
    let config = ivconfig::Config::parse(DESK, Path::new("iv.kdl")).unwrap();
    let image = ivconfig::build(&config).unwrap();
    let provider = Arc::new(ScriptedProvider::new([Message::assistant("Hello.")]));
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([]),
    };
    // No factory makes it, since the runner never does.
    let runtime = image
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers(&provider),
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            runner: None,
            root: Path::new("."),
        })
        .unwrap();
    let export = instantiate(&runtime, &ivcore::spawn(None));

    // An agent has neither its tools nor what they're for.
    let input = json!({"message": "hi"});
    let call = export.call("chat", "start", input, CallOptions::default());
    call.unwrap().outcome().await;
    let seen = provider.seen();
    assert!(seen[0].tools.is_empty(), "{seen:?}");
    assert_eq!(seen[0].messages[0], Message::system("Help."));

    // A call to it takes its `error` output.
    let input = json!({"path": "a.txt"});
    let call = export.call("read", "start", input, CallOptions::default());
    let outcome = call.unwrap().outcome().await;
    let CallOutcome::Returned { terminal, data } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(terminal, "failed".into());
    assert_eq!(
        data["error"],
        "`desk` is optional, and nothing was passed for it"
    );
}
