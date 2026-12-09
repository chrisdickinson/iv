//! Middleware: runner layers between declared tools and their
//! implementations, seen through Call Actions and Facilitators alike.

use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, scratch};
use ivagent::middleware::{ALLOW, DENY};
use ivagent::tools::patch::Agents;
use ivagent::{
    Agent, CALL, CallArgs, ERROR, Layer, LayerKind, LinkContext, Linked, LinkedWorld, MemoryStore,
    Middleware, Next, Phase, ProviderPath, Proxy, REPLY, Registry, START, SUCCESS, Selector,
    Services, Site, Stack, Truncate, Verdict, World,
};
use ivconfig::Config;
use ivcore::{
    ActionContext, CallOptions, CallOutcome, Edge, IntrinsicRef, NodeSpec, Patch, PatchSpec, Schema,
};
use ivllm::{Message, ToolCall, ToolDefinition};
use serde_json::{Value, json};
use tokio::sync::broadcast;

fn services() -> Services {
    Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(16).0,
        middleware: Arc::new([]),
    }
}

/// Returns profile `files` of world `w`, a read-only `fs` rooted at `root`,
/// wrapped in `layers`.
fn files(root: &Path, layers: &[Layer], agents: &Arc<Agents>) -> Linked {
    let config = Config::parse(
        r#"
world w {
    profile files {
        interface "fs"
        except "write_file" "edit_file" "delete_file"
    }
}
"#,
        Path::new("iv.kdl"),
    )
    .unwrap();
    let mut profile = config.worlds["w"]["files"].clone();
    profile.config = json!({"root": root});
    let mut linked = Registry::builtin()
        .link_profile(&profile, Path::new("."))
        .unwrap();
    linked.wrap(&Stack::new(layers, agents), "w");
    linked
}

fn no_agents() -> Arc<Agents> {
    Arc::new(Agents::new(IndexMap::new()))
}

/// Returns a root holding `note.txt` with `text`.
fn root(name: &str, text: &str) -> std::path::PathBuf {
    let root = scratch(name);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("note.txt"), text).unwrap();
    root
}

/// Links `start → call → {success, error}`, calling `read_file` of
/// `w.files`.
fn call_patch(linked: Linked) -> Arc<Patch> {
    let edge = |from: &str, output: &str, to: &str| Edge {
        from: from.into(),
        output: output.into(),
        to: to.into(),
    };
    let args = CallArgs {
        world: "w".to_owned(),
        profile: "files".to_owned(),
        tool: "read_file".to_owned(),
    };
    let spec = PatchSpec {
        name: "read".into(),
        nodes: IndexMap::from([
            (
                "start".into(),
                NodeSpec::Hook {
                    schema: Schema::object([("path", Schema::string())]),
                },
            ),
            (
                "call".into(),
                NodeSpec::Intrinsic(IntrinsicRef {
                    name: CALL.to_owned(),
                    args: serde_json::to_value(args).unwrap(),
                }),
            ),
            (
                SUCCESS.into(),
                NodeSpec::Terminal {
                    schema: Schema::any(),
                },
            ),
            (
                ERROR.into(),
                NodeSpec::Terminal {
                    schema: Schema::object([("error", Schema::string())]),
                },
            ),
        ]),
        edges: vec![
            edge("start", "out", "call"),
            edge("call", SUCCESS, SUCCESS),
            edge("call", ERROR, ERROR),
        ],
    };
    let worlds = IndexMap::from([(
        "w".to_owned(),
        LinkedWorld {
            profiles: IndexMap::from([("files".to_owned(), linked)]),
        },
    )]);
    let services = services();
    let providers = IndexMap::new();
    let agents = no_agents();
    Registry::builtin()
        .link_patch(
            &spec,
            &LinkContext {
                services: &services,
                providers: &providers,
                worlds: &worlds,
                agents: &agents,
                image: None,
            },
        )
        .unwrap()
}

async fn run(patch: &Arc<Patch>, input: Value) -> (String, Value) {
    match ivcore::spawn(None)
        .call(patch, START, input, CallOptions::default())
        .unwrap()
        .outcome()
        .await
    {
        CallOutcome::Returned { terminal, data } => (terminal.to_string(), data),
        other => panic!("{other:?}"),
    }
}

/// A proxy with a fixed verdict.
struct Fixed(Verdict);

#[async_trait]
impl Proxy for Fixed {
    async fn review(&self, _ctx: &ActionContext, _site: &Site, _arguments: &Value) -> Verdict {
        self.0.clone()
    }
}

#[tokio::test]
async fn test_review_reaches_call_actions() {
    let root = root("mw-deny", "secret");
    let layers = [Layer::new(LayerKind::Proxy(Arc::new(Fixed(
        Verdict::Deny("no reading".into()),
    ))))];
    let patch = call_patch(files(&root, &layers, &no_agents()));
    let (terminal, data) = run(&patch, json!({"path": "note.txt"})).await;
    assert_eq!(terminal, ERROR);
    assert_eq!(data["error"], "denied: no reading");
}

#[tokio::test]
async fn test_response_must_satisfy_the_declared_return() {
    let root = root("mw-respond", "text");
    let layers = [Layer::new(LayerKind::Proxy(Arc::new(Fixed(
        Verdict::Respond(json!(42)),
    ))))];
    let patch = call_patch(files(&root, &layers, &no_agents()));
    let (terminal, data) = run(&patch, json!({"path": "note.txt"})).await;
    assert_eq!(terminal, ERROR);
    assert!(
        data["error"]
            .as_str()
            .unwrap()
            .contains("returned a result its interface doesn't declare"),
        "{data}"
    );
}

#[tokio::test]
async fn test_selectors_narrow_layers() {
    let root = root("mw-select", "visible");
    let mut layer = Layer::new(LayerKind::Proxy(Arc::new(Fixed(Verdict::Deny(
        "elsewhere".into(),
    )))));
    layer.only.push(Selector {
        world: Some("other".into()),
        ..Selector::default()
    });
    let patch = call_patch(files(&root, &[layer], &no_agents()));
    let (terminal, data) = run(&patch, json!({"path": "note.txt"})).await;
    assert_eq!(terminal, SUCCESS);
    assert_eq!(data, "visible");
}

/// Records when it runs.
struct Record {
    name: &'static str,
    phase: Phase,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Middleware for Record {
    fn phase(&self) -> Phase {
        self.phase
    }

    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        arguments: Value,
        next: Next<'_>,
    ) -> anyhow::Result<Value> {
        self.log.lock().unwrap().push(self.name);
        next.run(ctx, arguments).await
    }
}

#[tokio::test]
async fn test_layers_run_by_phase_then_listing() {
    let root = root("mw-order", "x");
    let log = Arc::new(Mutex::new(Vec::new()));
    let layer = |name, phase| {
        Layer::new(LayerKind::Custom(Arc::new(Record {
            name,
            phase,
            log: log.clone(),
        })))
    };
    let layers = [
        layer("transform", Phase::Transform),
        layer("review-1", Phase::Review),
        layer("trace", Phase::Trace),
        layer("review-2", Phase::Review),
    ];
    let patch = call_patch(files(&root, &layers, &no_agents()));
    run(&patch, json!({"path": "note.txt"})).await;
    assert_eq!(
        *log.lock().unwrap(),
        ["trace", "review-1", "review-2", "transform"]
    );
}

fn read_call() -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: json!({"path": "note.txt"}),
        }],
    }
}

/// Returns the content of the tool result the provider saw last.
fn tool_result(provider: &ScriptedProvider) -> String {
    let seen = provider.seen();
    seen.last()
        .unwrap()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap()
}

/// Runs an agent with `linked` as its world, calling `read_file` once.
async fn read_with_agent(linked: &Linked) -> Arc<ScriptedProvider> {
    let provider = Arc::new(ScriptedProvider::new([
        read_call(),
        Message::assistant("Read it."),
    ]));
    let patch = Agent {
        name: "reader".to_owned(),
        provider: provider.clone(),
        system: String::new(),
        prompt: "{{message}}".parse().unwrap(),
        world: World {
            profiles: vec![linked.instantiate(&ProviderPath::default()).unwrap()],
        },
        exits: Vec::new(),
        max_turns: 4,
    }
    .build(services())
    .unwrap();
    let (terminal, _) = run(&patch, json!({"message": "read the note"})).await;
    assert_eq!(terminal, REPLY);
    provider
}

#[tokio::test]
async fn test_truncation_shapes_only_what_the_model_sees() {
    let text = "a".repeat(40);
    let root = root("mw-truncate", &text);
    let layers = [Layer::new(LayerKind::Truncate(Truncate {
        max_bytes: 20,
        head: 5,
        tail: 5,
    }))];
    let linked = files(&root, &layers, &no_agents());
    let provider = read_with_agent(&linked).await;
    assert_eq!(
        tool_result(&provider),
        "aaaaa\n[… 30 bytes truncated …]\naaaaa"
    );
    // A patch gets the whole, typed result.
    let (terminal, data) = run(&call_patch(linked), json!({"path": "note.txt"})).await;
    assert_eq!(terminal, SUCCESS);
    assert_eq!(data, json!(text));
}

#[tokio::test]
async fn test_an_agent_reviews_calls() {
    let root = root("mw-agent", "secret");
    let approver_provider = Arc::new(ScriptedProvider::new([
        Message::assistant("Notes are private."),
        Message::assistant(r#"{"deny": {"reason": "notes are private"}}"#),
    ]));
    let approver = Agent {
        name: "approver".to_owned(),
        provider: approver_provider.clone(),
        system: String::new(),
        prompt: "May `{{tool}}` of `{{profile}}` in `{{world}}` run with {{arguments}}?"
            .parse()
            .unwrap(),
        world: World::default(),
        exits: vec![
            ToolDefinition {
                name: ALLOW.to_owned(),
                description: "Allows the call.".to_owned(),
                parameters: Schema::object(std::iter::empty::<(&str, Schema)>()),
            },
            ToolDefinition {
                name: DENY.to_owned(),
                description: "Denies the call.".to_owned(),
                parameters: Schema::object([("reason", Schema::string())]),
            },
        ],
        max_turns: 2,
    }
    .build(services())
    .unwrap();
    let agents = Arc::new(Agents::new(IndexMap::from([(
        "approver".to_owned(),
        approver.hook(&START.into()).unwrap().clone(),
    )])));
    agents.fill(IndexMap::from([("approver".to_owned(), approver)]));
    let layers = [Layer::new(LayerKind::Review {
        agent: "approver".into(),
    })];
    let provider = read_with_agent(&files(&root, &layers, &agents)).await;
    assert_eq!(tool_result(&provider), "denied: notes are private");
    let asked = &approver_provider.seen()[0].messages;
    let prompt = asked
        .iter()
        .find_map(|message| match message {
            Message::User { content, .. } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        prompt,
        r#"May `read_file` of `files` in `w` run with {"path":"note.txt"}?"#
    );
}
