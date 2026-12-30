//! Imported modules: `import <world> "<file>"` makes the file's exported
//! world a world here, and an instance of it an instance of the module,
//! minted where it's declared, passed the instances it takes as inputs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::scratch;
use ivagent::{
    Deployment, ExportInstance, FactoryBinding, InstanceFactory, Layer, Makes, MemoryStore,
    ProfileSpec, Reach, Registry, Runtime, Selector, Services,
};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome, InstanceId};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

/// Reads a file from the instance it takes, `code`, or from its own,
/// `own`, minted once per instance of the module.
const MODULE: &str = r#"
world files {
    profile files "ReadFs"
}
input code "files"
instance own "files"
export {
    profile theirs "patch:theirs" { passing fs "code" }
    profile mine "patch:mine" { passing fs "own" }
}
patch theirs {
    input fs "files"
    hook start {
        param path "string"
        out "read"
    }
    call read "fs/files/read_file" {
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
patch mine {
    input fs "files"
    hook start {
        param path "string"
        out "read"
    }
    call read "fs/files/read_file" {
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
"#;

/// Uses the module two ways: `shared`, one per instance of this image,
/// and `each`, one per entry into `fresh`. Both are passed `box`.
const HARNESS: &str = r#"
import lib "./lib.kdl"
world files {
    profile files "ReadFs"
}
instance box "files"
instance shared "lib" {
    passing code "box"
}
export {
    profile shared "patch:shared" { passing lib "shared" }
    profile fresh "patch:fresh"
    profile deny "patch:deny"
}
patch deny {
    hook start {
        param instance "string"
        param instance_id "string"
        param tool "string"
        out "why"
    }
    render why {
        field error "{{tool}} {{instance_id}}"
        out "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
patch shared {
    input lib "lib"
    hook theirs_in {
        param path "string"
        out "theirs"
    }
    hook mine_in {
        param path "string"
        out "mine"
    }
    call theirs "lib/theirs/start" {
        success "done"
        error "failed"
    }
    call mine "lib/mine/start" {
        success "done"
        error "failed"
    }
    terminal done {
        returns "any"
    }
    terminal failed {
        param error "string"
    }
}
patch fresh {
    instance each "lib" {
        passing code "box"
    }
    hook start {
        param path "string"
        out "mine"
    }
    call mine "each/mine/start" {
        success "done"
        error "failed"
    }
    terminal done {
        returns "any"
    }
    terminal failed {
        param error "string"
    }
}
"#;

/// Makes each instance a directory holding `who.txt`, `<name>:<id>`.
struct Counting {
    name: &'static str,
    dir: PathBuf,
    made: AtomicUsize,
    disposed: Mutex<Vec<String>>,
}

impl Counting {
    fn new(name: &'static str, dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            name,
            dir,
            made: AtomicUsize::new(0),
            disposed: Mutex::default(),
        })
    }

    fn made(&self) -> usize {
        self.made.load(Ordering::SeqCst)
    }

    async fn until_disposed(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.disposed.lock().unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{n} of {}'s instances are disposed", self.name));
    }
}

#[async_trait]
impl InstanceFactory for Counting {
    fn describe(&self) -> String {
        self.name.to_owned()
    }

    async fn request(
        &self,
        instance: InstanceId,
        _name: &str,
        _world: &str,
    ) -> anyhow::Result<Value> {
        let dir = self.dir.join(instance.to_string());
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("who.txt"), format!("{}:{instance}", self.name))?;
        self.made.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"dir": dir}))
    }

    async fn ready(&self, _instance: InstanceId, _handle: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn reach(&self, _instance: InstanceId, handle: &Value, _profile: &ProfileSpec) -> Reach {
        Reach::Host(Map::from_iter([("root".to_owned(), handle["dir"].clone())]))
    }

    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        std::fs::remove_dir_all(handle["dir"].as_str().unwrap_or_default())?;
        self.disposed.lock().unwrap().push(instance.to_string());
        Ok(())
    }
}

/// Writes the harness and the module into a directory, returning the
/// harness's path.
fn files(name: &str, harness: &str, module: &str) -> PathBuf {
    let dir = scratch(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("iv.kdl"), harness).unwrap();
    std::fs::write(dir.join("lib.kdl"), module).unwrap();
    dir.join("iv.kdl")
}

/// Links the harness, `box` made by `outer` and the module's `files` by
/// `inner`.
fn link(name: &str) -> (Arc<Counting>, Arc<Counting>, Runtime) {
    link_with(name, Arc::new([]))
}

fn link_with(name: &str, middleware: Arc<[Layer]>) -> (Arc<Counting>, Arc<Counting>, Runtime) {
    let path = files(name, HARNESS, MODULE);
    let dir = path.parent().unwrap();
    let outer = Counting::new("outer", dir.join("outer"));
    let inner = Counting::new("inner", dir.join("inner"));
    let factories = IndexMap::from([
        (
            "outer".to_owned(),
            FactoryBinding::new(outer.clone(), None, [Makes::World("files".into())]),
        ),
        (
            "inner".to_owned(),
            FactoryBinding::new(inner.clone(), None, [Makes::World("lib/files".into())]),
        ),
    ]);
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware,
    };
    let runtime = build(&Config::load(&path).unwrap())
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &factories,
            runner: None,
            root: Path::new("."),
        })
        .unwrap();
    (outer, inner, runtime)
}

/// Calls `profile` of `export` with `input`, returning which instance's
/// `who.txt` it read.
async fn who(export: &Arc<ExportInstance>, profile: &str, hook: &str) -> String {
    let input = json!({"path": "who.txt"});
    let call = export
        .call(profile, hook, input, CallOptions::default())
        .unwrap();
    match call.outcome().await {
        CallOutcome::Returned { terminal, data } if terminal.as_str() == "done" => {
            assert_eq!(data["terminal"], "done", "{data}");
            data["output"].as_str().unwrap().to_owned()
        }
        other => panic!("`{profile}` didn't read: {other:?}"),
    }
}

#[tokio::test]
async fn test_an_imported_world_is_instantiated_where_its_declared() {
    let (outer, inner, runtime) = link("modules-shared");
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    // Passed `box`, the module reads it.
    let theirs = who(&export, "shared", "theirs_in").await;
    assert!(theirs.starts_with("outer:"), "{theirs}");
    // Its own instance is minted once for `shared`, and kept.
    let mine = who(&export, "shared", "mine_in").await;
    assert!(mine.starts_with("inner:"), "{mine}");
    assert_eq!(who(&export, "shared", "mine_in").await, mine);
    assert_eq!(inner.made(), 1);
    // `each` is minted per entry into `fresh`, each with its own.
    let first = who(&export, "fresh", "start").await;
    inner.until_disposed(1).await;
    let second = who(&export, "fresh", "start").await;
    inner.until_disposed(2).await;
    assert_ne!(first, second);
    assert_ne!(first, mine);
    assert_eq!(inner.made(), 3);
    // Every instance of the module was passed the one `box`.
    assert_eq!(who(&export, "shared", "theirs_in").await, theirs);
    assert_eq!(outer.made(), 1);
    // Disposing the export disposes `shared`, and so its own, then `box`.
    export.dispose();
    inner.until_disposed(3).await;
    outer.until_disposed(1).await;
}

fn build_error(name: &str, harness: &str) -> String {
    let path = files(name, harness, MODULE);
    match Config::load(&path).and_then(|config| build(&config)) {
        Ok(_) => panic!("`{name}` builds"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn test_an_import_must_be_passed_its_inputs() {
    let error = build_error(
        "modules-missing",
        &HARNESS.replace("    passing code \"box\"\n", ""),
    );
    assert!(error.contains("module `lib` takes input `code`"), "{error}");
}

#[test]
fn test_an_input_must_have_the_modules_profiles() {
    let harness = HARNESS.replace(
        "world files {\n    profile files \"ReadFs\"\n}\n",
        "world files {\n    profile docs \"ReadFs\"\n}\n",
    );
    let error = build_error("modules-shape", &harness);
    assert!(
        error.contains(
            "input `code`: `box`, a `files`, doesn't fit module `lib`'s `files`: it has no \
             profile `files` (`ReadFs`)"
        ),
        "{error}"
    );
}

#[test]
fn test_an_import_cant_import_itself() {
    let path = files(
        "modules-cycle",
        HARNESS,
        &format!("import back \"./iv.kdl\"\n{MODULE}"),
    );
    let error = Config::load(&path).unwrap_err().to_string();
    assert!(error.contains("imports itself"), "{error}");
}

#[tokio::test]
async fn test_the_importers_middleware_covers_what_it_passes() {
    let deny = Layer {
        only: Selector {
            tools: "box/files/read_file".parse().unwrap(),
            ..Selector::default()
        },
        ..Layer::patch("deny")
    };
    let (outer, _, runtime) = link_with("modules-middleware", Arc::new([deny]));
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    // The module reads `box`, passed in as its `code`: the importer's
    // intercept on `box` refuses it, naming the instance it was passed.
    let call = export
        .call(
            "shared",
            "theirs_in",
            json!({"path": "who.txt"}),
            CallOptions::default(),
        )
        .unwrap();
    let refused = match call.outcome().await {
        CallOutcome::Returned { data, .. } => data,
        other => panic!("{other:?}"),
    };
    let error = refused["output"]["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(error.starts_with("box/files/read_file "), "{refused}");
    // Its own instance, not the importer's, isn't covered.
    let mine = who(&export, "shared", "mine_in").await;
    assert!(mine.starts_with("inner:"), "{mine}");
    // Refused, `box` was never minted.
    assert_eq!(outer.made(), 0);
}
