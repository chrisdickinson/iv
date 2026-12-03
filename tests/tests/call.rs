//! `iv:call`: invoking one tool of a world's profile without a model.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::scratch;
use ivagent::tools::patch::Agents;
use ivagent::{
    AllowAll, CALL, CallArgs, ERROR, LinkContext, LinkedWorld, MemoryStore, Registry, SUCCESS,
    Services,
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
    let edge = |from: &str, output: &str, to: &str| Edge {
        from: from.into(),
        output: output.into(),
        to: to.into(),
    };
    let args = CallArgs {
        world: "w".to_owned(),
        profile: "files".to_owned(),
        tool: tool.to_owned(),
    };
    PatchSpec {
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
    }
}

fn services() -> Services {
    Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(1).0,
        proxy: Arc::new(AllowAll),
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
        worlds,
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
fn test_call_rejects_unknown_world() {
    let error = link(&spec("read_file"), &IndexMap::new()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "node `call` (`iv:call`): unknown world `w`"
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
