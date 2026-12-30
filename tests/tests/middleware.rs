//! Middleware: intercepts that call patches between declared tools and their
//! implementations, seen through Call Actions and agents alike.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, host, scratch};
use ivagent::{
    Caller, Capability, Deployment, InstanceConfig, Layer, MemoryStore, Middleware,
    ProviderBinding, ProviderPath, Registry, Runtime, START, Selector, Services, Site, ToolImpl,
};
use ivconfig::{Config, build};
use ivcore::{ActionContext, CallOptions, CallOutcome};
use ivllm::{Message, ToolCall};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// The hook every intercepting patch here starts with.
const START_HOOK: &str = r#"
    hook start {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
"#;

/// An intercept that truncates long results with a script, which continues
/// the call with `iv:middleware`'s `next`; and one that reads a sibling
/// file instead, by calling `next` with other arguments. Kept out of [`harness`], since each
/// link compiles its script; [`TRUNCATE_EXPORTS`] exports them.
const TRUNCATE: &str = r##"
patch truncate {
    hook start {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        out "trim"
    }
    script trim {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        returns "any"
        source #"""
            import { next } from "iv:middleware";
            export default async () => {
                const text = await next();
                if (typeof text !== "string" || text.length <= 12) return text;
                return `${text.slice(0, 8)}… [${text.length - 8} more bytes]`;
            };
            """#
        success "success"
        error "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
patch redirect {
    hook start {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        out "swap"
    }
    script swap {
        param world "string"
        param interface "string"
        param tool "string"
        param arguments "any"
        returns "any"
        source #"""
            import { invocation, next } from "iv:middleware";
            export default () => {
                const { world, interface: iface, tool, arguments: args } = invocation();
                if (world !== "w" || iface !== "ReadFs" || tool !== "w/files/read_file") {
                    throw new Error(`intercepted ${world}/${iface}/${tool}`);
                }
                return next({ ...args, path: "other.txt" });
            };
            """#
        success "success"
        error "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
"##;

/// The patches in [`TRUNCATE`].
const TRUNCATE_EXPORTS: &[&str] = &["truncate", "redirect"];

/// The harness, exporting its patches and `exports`.
fn harness(exports: &[&str]) -> String {
    let exports: String = exports
        .iter()
        .map(|name| format!("    profile {name} \"patch:{name}\"\n"))
        .collect();
    format!(
        r##"
provider main
provider small
world w {{
    profile files "ReadFs"
}}
instance w "w"
world approver {{
    profile files "ReadFs"
}}
instance approver "approver"

export {{
    profile reader "patch:reader" {{ passing w "w" }}
    profile read "patch:read" {{ passing w "w" }}
    profile pass "patch:pass"
    profile deny "patch:deny"
    profile replace "patch:replace"
    profile approve "patch:approve" {{ passing approver "approver" }}
{exports}}}

patch reader {{
    input w "w"
    hook start {{
        param message "string"
        out "reader"
    }}
    agent reader {{
        provider "main"
        using "w"
        prompt "{{{{message}}}}"
        reply "reply"
    }}
    terminal reply {{
        param text "string"
    }}
}}
patch read {{
    input w "w"
    hook start {{
        param path "string"
        out "call"
    }}
    call call "w/files/read_file" {{
        success "success"
        error "error"
    }}
    terminal success {{
        returns "string"
    }}
    terminal error {{
        param error "string"
    }}
}}
patch pass {{
    {START_HOOK}
        out "next"
    }}
    next next {{
        success "success"
        error "error"
    }}
    terminal success {{
        returns "any"
    }}
    terminal error {{
        param error "string"
    }}
}}
patch deny {{
    {START_HOOK}
        out "why"
    }}
    render why {{
        field error "denied: {{{{tool}}}}"
        out "error"
    }}
    terminal success {{
        returns "any"
    }}
    terminal error {{
        param error "string"
    }}
}}
patch replace {{
    {START_HOOK}
        out "other"
    }}
    render other {{
        field text "replaced"
        out "success"
    }}
    terminal success {{
        returns "any"
    }}
    terminal error {{
        param error "string"
    }}
}}
patch approve {{
    input approver "approver"
    {START_HOOK}
        out "ask"
    }}
    render ask {{
        field tool "{{{{tool}}}}"
        out "approver"
    }}
    agent approver {{
        provider "small"
        using "approver"
        prompt "May `{{{{tool}}}}` run?"
        exit allow {{
            description "Allows the call."
        }}
        exit deny {{
            description "Denies the call."
            param reason "string"
        }}
        allow "next"
        deny "why"
    }}
    next next {{
        success "success"
        error "error"
    }}
    render why {{
        field error "denied: {{{{reason}}}}"
        out "error"
    }}
    terminal success {{
        returns "any"
    }}
    terminal error {{
        param error "string"
    }}
}}
"##
    )
}

/// Returns a root holding `note.txt` with `text`.
fn root(name: &str, text: &str) -> PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("note.txt"), text).unwrap();
    root
}

/// Links the harness with `layers`, its worlds' `files` rooted at `root`,
/// `main` and `small` scripted by the given providers.
fn link(
    root: &Path,
    layers: Vec<Layer>,
    main: Arc<ScriptedProvider>,
    small: Arc<ScriptedProvider>,
) -> Runtime {
    link_with(root, layers, main, small, &[], "")
}

/// Links as [`link`] does, with `extra` appended to the harness, which
/// exports `exports` too.
fn link_with(
    root: &Path,
    layers: Vec<Layer>,
    main: Arc<ScriptedProvider>,
    small: Arc<ScriptedProvider>,
    exports: &[&str],
    extra: &str,
) -> Runtime {
    let config = Config::parse(&(harness(exports) + extra), Path::new("iv.kdl")).unwrap();
    let binding = |provider: Arc<ScriptedProvider>| ProviderBinding {
        provider,
        path: ProviderPath::default(),
        capabilities: [Capability::Tools, Capability::StructuredOutput]
            .into_iter()
            .collect(),
    };
    let providers = IndexMap::from([
        ("main".to_owned(), binding(main)),
        ("small".to_owned(), binding(small)),
    ]);
    let files = |world: &str| {
        (
            world.to_owned(),
            InstanceConfig {
                profiles: IndexMap::from([("files".to_owned(), json!({"root": root}))]),
                ..InstanceConfig::default()
            },
        )
    };
    let worlds = IndexMap::from([files("w"), files("approver")]);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: layers.into(),
    };
    let mut registry = Registry::builtin();
    ivscript::register(&mut registry);
    build(&config)
        .unwrap()
        .link(Deployment {
            registry: &registry,
            services: &services,
            providers: &providers,
            instances: &worlds,
            factories: &host(root),
            runner: None,
            root,
        })
        .unwrap()
}

fn idle() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([]))
}

/// Runs the `read` patch on `note.txt`.
async fn read(runtime: &Runtime) -> (String, Value) {
    outcome(
        runtime
            .instantiate(
                &ivcore::spawn(None),
                ivcore::Principal::local(),
                IndexMap::new(),
            )
            .unwrap()
            .call(
                "read",
                START,
                json!({"path": "note.txt"}),
                CallOptions::default(),
            )
            .unwrap()
            .outcome()
            .await,
    )
}

fn outcome(outcome: CallOutcome) -> (String, Value) {
    match outcome {
        CallOutcome::Returned { terminal, data } => (terminal.to_string(), data),
        other => panic!("{other:?}"),
    }
}

fn read_call(id: &str) -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: id.to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "note.txt"}),
        }],
    }
}

/// A provider for `reader` that reads `note.txt` once, then replies.
fn reading() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([
        read_call("call-1"),
        Message::assistant("Read it."),
    ]))
}

/// Runs `reader`, returning the tool result its provider saw.
async fn read_with_agent(runtime: &Runtime, provider: &ScriptedProvider) -> String {
    let (terminal, _) = outcome(
        runtime
            .instantiate(
                &ivcore::spawn(None),
                ivcore::Principal::local(),
                IndexMap::new(),
            )
            .unwrap()
            .call(
                "reader",
                START,
                json!({"message": "read the note"}),
                CallOptions::default(),
            )
            .unwrap()
            .outcome()
            .await,
    );
    assert_eq!(terminal, "reply");
    tool_result(provider)
}

/// Returns the content of the first tool result in the last request
/// `provider` saw.
fn tool_result(provider: &ScriptedProvider) -> String {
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

#[tokio::test]
async fn test_a_passing_intercept_is_invisible() {
    let root = root("mw-pass", "hello");
    let runtime = link(&root, vec![Layer::patch("pass")], idle(), idle());
    assert_eq!(read(&runtime).await, ("success".to_owned(), json!("hello")));
}

#[tokio::test]
async fn test_an_intercept_can_decline_the_call() {
    let root = root("mw-deny", "secret");
    let reader = reading();
    let runtime = link(&root, vec![Layer::patch("deny")], reader.clone(), idle());
    assert_eq!(
        read(&runtime).await,
        (
            "error".to_owned(),
            json!({"error": "denied: w/files/read_file"})
        )
    );
    assert_eq!(
        read_with_agent(&runtime, &reader).await,
        "denied: w/files/read_file"
    );
}

#[tokio::test]
async fn test_a_replaced_result_must_satisfy_the_declared_return() {
    let root = root("mw-replace", "text");
    let runtime = link(&root, vec![Layer::patch("replace")], idle(), idle());
    let (terminal, data) = read(&runtime).await;
    assert_eq!(terminal, "error");
    assert!(
        data["error"]
            .as_str()
            .unwrap()
            .contains("returned a result its interface doesn't declare"),
        "{data}"
    );
}

#[tokio::test]
async fn test_selectors_narrow_intercepts() {
    let root = root("mw-select", "visible");
    let elsewhere = Layer {
        only: Selector {
            world: Some("other".into()),
            ..Selector::default()
        },
        ..Layer::patch("deny")
    };
    let runtime = link(&root, vec![elsewhere], idle(), idle());
    assert_eq!(
        read(&runtime).await,
        ("success".to_owned(), json!("visible"))
    );
}

#[tokio::test]
async fn test_caller_splits_agents_from_patches() {
    let root = root("mw-caller", "visible");
    let patches_only = Layer {
        only: Selector {
            caller: Some(Caller::Patch),
            ..Selector::default()
        },
        ..Layer::patch("deny")
    };
    let reader = reading();
    let runtime = link(&root, vec![patches_only], reader.clone(), idle());
    assert_eq!(read(&runtime).await.0, "error");
    assert_eq!(read_with_agent(&runtime, &reader).await, "visible");
}

#[tokio::test]
async fn test_an_agent_approves_and_its_own_calls_pass() {
    let root = root("mw-approve", "the note");
    let reader = reading();
    // The approver reads the file itself (its own call isn't sent back to
    // it), then allows the reader's call.
    let approver = Arc::new(ScriptedProvider::new([
        read_call("look"),
        Message::assistant("It's harmless."),
        Message::assistant(r#"{"allow": {}}"#),
    ]));
    let runtime = link(
        &root,
        vec![Layer::patch("approve")],
        reader.clone(),
        approver.clone(),
    );
    assert_eq!(read_with_agent(&runtime, &reader).await, "the note");
    let asked = &approver.seen()[0].messages;
    assert!(
        asked.iter().any(|message| matches!(
            message,
            Message::User { content, .. } if content == "May `w/files/read_file` run?"
        )),
        "{asked:?}"
    );
    assert_eq!(approver.seen()[1].messages.len(), 4);
    assert!(
        approver.seen()[1].messages.iter().any(
            |message| matches!(message, Message::Tool { content, .. } if content == "the note")
        ),
        "the approver's own call went through"
    );
}

#[tokio::test]
async fn test_an_agent_can_decline() {
    let root = root("mw-refuse", "the note");
    let reader = reading();
    let approver = Arc::new(ScriptedProvider::new([
        Message::assistant("No."),
        Message::assistant(r#"{"deny": {"reason": "notes are private"}}"#),
    ]));
    let runtime = link(
        &root,
        vec![Layer::patch("approve")],
        reader.clone(),
        approver,
    );
    assert_eq!(
        read_with_agent(&runtime, &reader).await,
        "denied: notes are private"
    );
}

/// Records when it runs.
struct Record {
    name: &'static str,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Middleware for Record {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        self.log.lock().unwrap().push(self.name);
        next.invoke(ctx, arguments).await
    }
}

#[tokio::test]
async fn test_layers_wrap_in_listing_order() {
    let root = root("mw-order", "x");
    let log = Arc::new(Mutex::new(Vec::new()));
    let layer = |name| {
        Layer::custom(Arc::new(Record {
            name,
            log: log.clone(),
        }))
    };
    let runtime = link(
        &root,
        vec![layer("outer"), Layer::patch("pass"), layer("inner")],
        idle(),
        idle(),
    );
    read(&runtime).await;
    assert_eq!(*log.lock().unwrap(), ["outer", "inner"]);
}

#[tokio::test]
async fn test_a_script_truncates_what_agents_see() {
    if let Err(error) = ivscript::Toolchain::shared() {
        eprintln!("skipping: {error}");
        return;
    }
    let text = "0123456789abcdefghij";
    let root = root("mw-truncate", text);
    let for_agents = Layer {
        only: Selector {
            caller: Some(Caller::Agent),
            interface: Some("ReadFs".into()),
            ..Selector::default()
        },
        ..Layer::patch("truncate")
    };
    let reader = reading();
    let runtime = link_with(
        &root,
        vec![for_agents],
        reader.clone(),
        idle(),
        TRUNCATE_EXPORTS,
        TRUNCATE,
    );
    assert_eq!(
        read_with_agent(&runtime, &reader).await,
        "01234567… [12 more bytes]"
    );
    // A patch's Call Action gets the whole file.
    assert_eq!(read(&runtime).await, ("success".to_owned(), json!(text)));
}

#[tokio::test]
async fn test_a_script_continues_with_other_arguments() {
    if let Err(error) = ivscript::Toolchain::shared() {
        eprintln!("skipping: {error}");
        return;
    }
    let root = root("mw-redirect", "notes");
    std::fs::write(root.join("other.txt"), "elsewhere").unwrap();
    let runtime = link_with(
        &root,
        vec![Layer::patch("redirect")],
        idle(),
        idle(),
        TRUNCATE_EXPORTS,
        TRUNCATE,
    );
    assert_eq!(
        read(&runtime).await,
        ("success".to_owned(), json!("elsewhere"))
    );
}
