//! `iv:call`: invoking one tool of a world's profile without a model.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::scratch;
use ivagent::mcp::{McpServer, Transport};
use ivagent::tools::patch::Agents;
use ivagent::{
    CALL, CallArgs, ERROR, LinkContext, LinkedWorld, MemoryStore, Registry, SUCCESS, Services,
};
use ivconfig::Config;
use ivcore::{CallOptions, CallOutcome, Edge, IntrinsicRef, NodeSpec, PatchSpec, Schema};
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Returns world `w` with a profile `files` of the `fs` interface, rooted at
/// `root` and read-only.
fn world(root: &Path) -> IndexMap<String, LinkedWorld> {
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
    let linked = Registry::builtin()
        .link_profile(&profile, Path::new("."))
        .unwrap();
    IndexMap::from([(
        "w".to_owned(),
        LinkedWorld {
            profiles: IndexMap::from([("files".to_owned(), linked)]),
        },
    )])
}

/// Returns `start → call → {success, error}`, calling `tool` of `w.files`.
fn spec(tool: &str) -> PatchSpec {
    call_spec("files", tool, Schema::object([("path", Schema::string())]))
}

/// Returns `start → call → {success, error}`, calling `tool` of
/// `w.<profile>` with the hook's input.
fn call_spec(profile: &str, tool: &str, hook: Schema) -> PatchSpec {
    let edge = |from: &str, output: &str, to: &str| Edge {
        from: from.into(),
        output: output.into(),
        to: to.into(),
    };
    let args = CallArgs {
        instance: "w".to_owned(),
        profile: profile.to_owned(),
        tool: tool.to_owned(),
    };
    PatchSpec {
        name: "read".into(),
        nodes: IndexMap::from([
            ("start".into(), NodeSpec::Hook { schema: hook }),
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
    }
}

fn services() -> Services {
    Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(1).0,
        middleware: Arc::new([]),
    }
}

/// Links `spec` against `worlds` with the built-in registry.
fn link(
    spec: &PatchSpec,
    worlds: &IndexMap<String, LinkedWorld>,
) -> Result<Arc<ivcore::Patch>, ivcore::LinkError> {
    let services = services();
    let providers = IndexMap::new();
    let agents = Arc::new(Agents::new(IndexMap::new()));
    let ctx = LinkContext {
        services: &services,
        providers: &providers,
        instances: worlds,
        agents: &agents,
        image: None,
    };
    Registry::builtin().link_patch(spec, &ctx)
}

async fn run(patch: &Arc<ivcore::Patch>, input: Value) -> CallOutcome {
    ivcore::spawn(None)
        .call(patch, "start", input, CallOptions::default())
        .unwrap()
        .outcome()
        .await
}

#[tokio::test]
async fn test_call_routes_result_to_success() {
    let root = scratch("call-success");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("note.txt"), "hello from a file").unwrap();
    let patch = link(&spec("read_file"), &world(&root)).unwrap();
    let CallOutcome::Returned { terminal, data } = run(&patch, json!({"path": "note.txt"})).await
    else {
        panic!("the call didn't return");
    };
    assert_eq!(terminal.as_str(), SUCCESS);
    assert!(data.to_string().contains("hello from a file"), "{data}");
}

#[tokio::test]
async fn test_call_routes_failure_to_error() {
    let root = scratch("call-error");
    std::fs::create_dir_all(&root).unwrap();
    let patch = link(&spec("read_file"), &world(&root)).unwrap();
    let CallOutcome::Returned { terminal, data } =
        run(&patch, json!({"path": "missing.txt"})).await
    else {
        panic!("the call didn't return");
    };
    assert_eq!(terminal.as_str(), ERROR);
    assert!(
        data["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{data}"
    );
}

#[test]
fn test_call_rejects_unselected_tool() {
    let error = link(&spec("write_file"), &world(Path::new("."))).unwrap_err();
    assert_eq!(
        error.to_string(),
        "node `call` (`iv:call`): profile `files` doesn't select a tool `write_file`; it selects \
         `list_dir`, `read_file`, `search`"
    );
}

#[test]
fn test_call_rejects_unknown_instance() {
    let error = link(&spec("read_file"), &IndexMap::new()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "node `call` (`iv:call`): unknown instance `w`"
    );
}

#[test]
fn test_call_input_must_satisfy_tool_parameters() {
    let mut spec = spec("read_file");
    spec.nodes.insert(
        "start".into(),
        NodeSpec::Hook {
            schema: Schema::object([("file", Schema::string())]),
        },
    );
    let error = link(&spec, &world(Path::new("."))).unwrap_err();
    assert!(
        error.to_string().contains("which `call` does not accept"),
        "{error}"
    );
}

#[test]
fn test_call_success_carries_the_declared_return_type() {
    // `read_file` returns a string, which an object terminal doesn't accept.
    let mut spec = spec("read_file");
    spec.nodes.insert(
        SUCCESS.into(),
        NodeSpec::Terminal {
            schema: Schema::object([("content", Schema::string())]),
        },
    );
    let error = link(&spec, &world(Path::new("."))).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("which `{SUCCESS}` does not accept")),
        "{error}"
    );
}

/// Returns world `w` with a profile `echo` of interface `echoer`, whose one
/// tool `echo` returns `returns`, implemented by the mock MCP server, which
/// lists `echo` without an `outputSchema`.
fn remote_world(returns: &str) -> IndexMap<String, LinkedWorld> {
    let config = Config::parse(
        &format!(
            r#"
interface echoer {{
    tool echo {{
        description "Echoes its arguments."
        param text "string"
        {returns}
    }}
}}
world w {{
    profile echo {{
        interface "echoer"
    }}
}}
"#
        ),
        Path::new("iv.kdl"),
    )
    .unwrap();
    let tools = json!([
        {"name": "echo", "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        }},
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
    let linked = registry
        .link_profile(&config.worlds["w"]["echo"], Path::new("."))
        .unwrap();
    IndexMap::from([(
        "w".to_owned(),
        LinkedWorld {
            profiles: IndexMap::from([("echo".to_owned(), linked)]),
        },
    )])
}

#[tokio::test]
async fn test_call_takes_unstructured_remote_results_as_open_objects() {
    let hook = Schema::object([("text", Schema::string())]);
    let patch = link(
        &call_spec("echo", "echo", hook),
        &remote_world(r#"returns "object" open=#true"#),
    )
    .unwrap();
    let outcome = run(&patch, json!({"text": "hi"})).await;
    assert_eq!(
        outcome,
        CallOutcome::Returned {
            terminal: SUCCESS.into(),
            data: json!({"text": r#"{"text":"hi"}"#}),
        }
    );
}

#[tokio::test]
async fn test_call_fails_when_remote_returns_dont_satisfy_the_interface() {
    let hook = Schema::object([("text", Schema::string())]);
    let patch = link(
        &call_spec("echo", "echo", hook),
        &remote_world(r#"returns "string""#),
    )
    .unwrap();
    let outcome = run(&patch, json!({"text": "hi"})).await;
    let CallOutcome::Failed { error, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(
        error.contains("tool `echo`: the spec returns string; the implementation may return"),
        "{error}"
    );
}
