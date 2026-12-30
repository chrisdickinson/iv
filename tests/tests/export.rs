//! The exported world, instantiated: scripts reach it as `iv:./<profile>`.
//!
//! These need the script toolchain (`just script-toolchain`), and skip
//! without it.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use ivagent::{Deployment, MemoryStore, Registry, Runtime, Services};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome};
use ivscript::Toolchain;
use serde_json::json;
use tokio::sync::broadcast;

const HARNESS: &str = r##"
export {
    profile shout "patch:shout"
    profile relay "patch:relay"
    profile joined "patch:joined"
}

patch shout {
    hook start {
        param text "string"
        out "upper"
    }
    script upper {
        param text "string"
        returns "string"
        source #"export default ({ text }) => text.toUpperCase() + "!";"#
        success "done"
        error "failed"
    }
    terminal done {
        returns "string"
    }
    terminal failed {
        param error "string"
    }
}

patch relay {
    hook start {
        param text "string"
        out "relay"
    }
    script relay {
        param text "string"
        returns "string"
        source #"""
            import { start } from "iv:./shout";
            export default async ({ text }) => {
                const { output } = await start({ text });
                return `relayed ${output}`;
            };
            """#
        success "done"
        error "failed"
    }
    terminal done {
        returns "string"
    }
    terminal failed {
        param error "string"
    }
}

patch joined {
    hook start {
        param text "string"
        out "left" "right"
    }
    render left {
        field text "left {{text}}"
        out "both"
    }
    render right {
        field text "right {{text}}"
        out "both"
    }
    wait both {
        out "merge"
    }
    script merge {
        param results "array" items="object" {
            param edge "string"
            param data "any"
        }
        returns "string"
        source #"""
            export default ({ results }) =>
                results.map(({ edge, data }) => `${edge}=${data.text}`).sort().join("; ");
            """#
        success "done"
        error "failed"
    }
    terminal done {
        returns "string"
    }
    terminal failed {
        param error "string"
    }
}
"##;

fn toolchain() -> bool {
    match Toolchain::shared() {
        Ok(_) => true,
        Err(error) => {
            eprintln!("skipping: {error}");
            false
        }
    }
}

fn link() -> Runtime {
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([]),
    };
    let mut registry = Registry::builtin();
    ivscript::register(&mut registry);
    build(&config)
        .unwrap()
        .link(Deployment {
            registry: &registry,
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            runner: None,
            root: Path::new("."),
        })
        .unwrap()
}

#[tokio::test]
async fn test_a_script_calls_into_the_instance_it_runs_under() {
    if !toolchain() {
        return;
    }
    let runtime = link();
    let harness = ivcore::spawn(None);
    let export = runtime
        .instantiate(&harness, ivcore::Principal::local(), IndexMap::new())
        .unwrap();
    let outcome = export
        .call(
            "relay",
            "start",
            json!({"text": "hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!("relayed HI!"),
        }
    );
}

#[tokio::test]
async fn test_a_script_takes_what_a_wait_joined() {
    if !toolchain() {
        return;
    }
    let runtime = link();
    let outcome = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap()
        .call(
            "joined",
            "start",
            json!({"text": "hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: "done".into(),
            data: json!("left.out=left hi; right.out=right hi"),
        }
    );
}

#[tokio::test]
async fn test_a_script_outside_an_instance_has_no_incoming_world() {
    if !toolchain() {
        return;
    }
    let runtime = link();
    let outcome = ivcore::spawn(None)
        .call(
            &runtime.exports.profiles()["relay"],
            "start",
            json!({"text": "hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    let CallOutcome::Returned { terminal, data } = outcome else {
        panic!("the call didn't return: {outcome:?}");
    };
    assert_eq!(terminal.as_str(), "failed", "{data}");
    assert!(
        data["error"]
            .as_str()
            .is_some_and(|error| error.contains("isn't running in an instance")),
        "{data}"
    );
}
