//! `iv:script`: JavaScript compiled to Wasm, calling a world's tools.
//!
//! These need the script toolchain (`just script-toolchain`), and skip
//! without it.

use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use iv_tests::scratch;
use ivagent::tools::patch::Agents;
use ivagent::{
    AllowAll, ERROR, LinkContext, LinkedWorld, MemoryStore, Registry, SCRIPT, SUCCESS, ScriptArgs,
    Services,
};
use ivconfig::Config;
use ivcore::{CallOptions, CallOutcome, Edge, IntrinsicRef, NodeSpec, PatchSpec, Schema};
use ivscript::Toolchain;
use serde_json::{Value, json};
use tokio::sync::broadcast;

/// Whether the toolchain is built; tests skip, saying so, when it isn't.
fn toolchain() -> bool {
    match Toolchain::shared() {
        Ok(_) => true,
        Err(error) => {
            eprintln!("skipping: {error}");
            false
        }
    }
}

/// Returns world `w` with a read-only `fs` profile `files` rooted at `root`.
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

/// Returns `start → script → {success, error}`, with `source` run against
/// `w.files`, taking `{path}`.
fn spec(source: &str) -> PatchSpec {
    let edge = |from: &str, output: &str, to: &str| Edge {
        from: from.into(),
        output: output.into(),
        to: to.into(),
    };
    let input = Schema::object([("path", Schema::string())]);
    let args = ScriptArgs {
        world: "w".to_owned(),
        profile: "files".to_owned(),
        source: source.to_owned(),
        input: input.clone(),
        returns: Schema::any(),
    };
    PatchSpec {
        name: "script".into(),
        nodes: IndexMap::from([
            ("start".into(), NodeSpec::Hook { schema: input }),
            (
                "script".into(),
                NodeSpec::Intrinsic(IntrinsicRef {
                    name: SCRIPT.to_owned(),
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
            edge("start", "out", "script"),
            edge("script", SUCCESS, SUCCESS),
            edge("script", ERROR, ERROR),
        ],
    }
}

fn link(
    spec: &PatchSpec,
    worlds: &IndexMap<String, LinkedWorld>,
) -> Result<Arc<ivcore::Patch>, ivcore::LinkError> {
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(1).0,
        proxy: Arc::new(AllowAll),
    };
    let providers = IndexMap::new();
    let agents = Arc::new(Agents::new(IndexMap::new()));
    let ctx = LinkContext {
        services: &services,
        providers: &providers,
        worlds,
        agents: &agents,
        image: None,
    };
    let mut registry = Registry::builtin();
    ivscript::register(&mut registry);
    registry.link_patch(spec, &ctx)
}

async fn run(patch: &Arc<ivcore::Patch>, input: Value) -> (String, Value) {
    let CallOutcome::Returned { terminal, data } = ivcore::spawn(None)
        .call(patch, "start", input, CallOptions::default())
        .unwrap()
        .outcome()
        .await
    else {
        panic!("the call didn't return");
    };
    (terminal.as_str().to_owned(), data)
}

#[tokio::test]
async fn test_script_calls_tools_and_returns_to_success() {
    if !toolchain() {
        return;
    }
    let root = scratch("script-success");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("note.txt"), "one\ntwo\nthree ✓").unwrap();
    let patch = link(
        &spec(
            r#"
import { read_file } from "iv:world";
export default async ({ path }) => {
    const text = await read_file({ path });
    const lines = text.split("\n");
    return { path, lines: lines.length, last: lines[lines.length - 1] };
};
"#,
        ),
        &world(&root),
    )
    .unwrap();
    let (terminal, data) = run(&patch, json!({"path": "note.txt"})).await;
    assert_eq!(terminal, SUCCESS, "{data}");
    assert_eq!(
        data,
        json!({"path": "note.txt", "lines": 3, "last": "three ✓"})
    );
}

#[tokio::test]
async fn test_script_routes_a_failed_call_to_error() {
    if !toolchain() {
        return;
    }
    let root = scratch("script-call-error");
    std::fs::create_dir_all(&root).unwrap();
    let patch = link(
        &spec(
            r#"
import { read_file } from "iv:world";
export default ({ path }) => read_file({ path });
"#,
        ),
        &world(&root),
    )
    .unwrap();
    let (terminal, data) = run(&patch, json!({"path": "missing.txt"})).await;
    assert_eq!(terminal, ERROR, "{data}");
    assert!(
        data["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{data}"
    );
}

#[tokio::test]
async fn test_script_routes_a_throw_to_error() {
    if !toolchain() {
        return;
    }
    let patch = link(
        &spec(r#"export default () => { throw new Error("no thanks"); };"#),
        &world(Path::new(".")),
    )
    .unwrap();
    let (terminal, data) = run(&patch, json!({"path": "x"})).await;
    assert_eq!(
        (terminal.as_str(), data),
        (ERROR, json!({"error": "no thanks"}))
    );
}

#[test]
fn test_script_needs_a_default_export() {
    if !toolchain() {
        return;
    }
    let error = link(&spec("export const f = 1;"), &world(Path::new("."))).unwrap_err();
    assert!(error.to_string().contains("export default"), "{error}");
}

#[test]
fn test_script_reports_syntax_errors_at_link() {
    if !toolchain() {
        return;
    }
    let error = link(&spec("export default () => {"), &world(Path::new("."))).unwrap_err();
    assert!(error.to_string().contains("porfc:"), "{error}");
}
