//! Images in an agent's input reach its provider, if the provider takes them.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, scratch};
use ivagent::{
    Capability, Deployment, MemoryStore, ProviderBinding, ProviderPath, Registry, START, Services,
};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome};
use ivllm::{Image, Message};
use serde_json::json;
use tokio::sync::broadcast;

const HARNESS: &str = r#"
provider main
export {
    profile looker "patch:looker"
}

patch looker {
    hook start {
        param message "string"
        param images "array" items="object" optional=#true {
            param media_type "string"
            param data "string"
        }
        out "looker"
    }
    agent looker {
        provider "main"
        prompt "{{message}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#;

async fn call(capabilities: &[Capability], provider: Arc<ScriptedProvider>) -> CallOutcome {
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let providers = IndexMap::from([(
        "main".to_owned(),
        ProviderBinding {
            provider,
            path: ProviderPath::default(),
            capabilities: capabilities.iter().copied().collect(),
        },
    )]);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([]),
    };
    let runtime = build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers,
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            runner: None,
            root: &scratch("images"),
        })
        .unwrap();
    let input = json!({
        "message": "What's this? [image #1]",
        "images": [{"media_type": "image/png", "data": "iVBORw=="}],
    });
    ivcore::spawn(None)
        .call(
            &runtime.exports.profiles()["looker"],
            START,
            input,
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await
}

#[tokio::test]
async fn test_images_follow_the_prompt() {
    let provider = Arc::new(ScriptedProvider::new([Message::assistant("A cat.")]));
    let outcome = call(&[Capability::Image], provider.clone()).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "reply".into(),
            data: json!({"text": "A cat."}),
        }
    );
    let seen = provider.seen();
    assert_eq!(
        seen[0].messages.last(),
        Some(&Message::User {
            content: "What's this? [image #1]".to_owned(),
            images: vec![Image {
                media_type: "image/png".to_owned(),
                data: "iVBORw==".to_owned(),
            }],
        })
    );
}

#[tokio::test]
async fn test_images_need_a_provider_that_takes_them() {
    let provider = Arc::new(ScriptedProvider::new([]));
    let CallOutcome::Failed { error, .. } = call(&[], provider.clone()).await else {
        panic!("the call didn't fail");
    };
    assert!(
        error.contains("agent `looker/looker`'s provider doesn't declare `image`"),
        "{error}"
    );
    assert!(provider.seen().is_empty(), "nothing reached the provider");
}
