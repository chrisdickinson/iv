//! Instances minted by where they're declared: a patch's per entry into it,
//! the image's per instance of its exported world, and inputs by whoever
//! instantiates it; each by its world's factory, on first use.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::scratch;
use ivagent::{
    Deployment, ExportInstance, FactoryBinding, InstanceFactory, Layer, LayerKind, LocalFactory,
    MemoryStore, Registry, Runtime, Selector, Services,
};
use ivconfig::{Config, build};
use ivcore::{CallOptions, CallOutcome, HarnessHandle, InstanceId};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const HARNESS: &str = r#"
world box {
    profile files "fs"
}
instance shared "box"
input given "box"
export {
    profile mine "patch:mine"
    profile shared "patch:shared"
    profile given "patch:given"
    profile deny "patch:deny"
}

// An intercept that refuses every call, naming the instance it was going
// to; one of two hooks, so `invoke=` names it.
patch deny {
    hook check {
        param instance "string"
        param instance_id "string"
        out "why"
    }
    hook other {
        out "success"
    }
    render why {
        field error "{{instance}} {{instance_id}}"
        out "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}

patch mine {
    instance own "box"
    hook start {
        param path "string"
        out "read"
    }
    call read "own/files/read_file" {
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
patch shared {
    hook start {
        param path "string"
        out "read"
    }
    call read "shared/files/read_file" {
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
patch given {
    hook start {
        param path "string"
        out "read"
    }
    call read "given/files/read_file" {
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

/// Makes each instance a directory holding `who.txt`, its id, and counts
/// what it disposes.
#[derive(Default)]
struct Counting {
    dir: PathBuf,
    made: AtomicUsize,
    disposed: Mutex<Vec<InstanceId>>,
}

#[async_trait]
impl InstanceFactory for Counting {
    fn describe(&self) -> String {
        "counting".to_owned()
    }

    async fn request(&self, instance: InstanceId, world: &str) -> anyhow::Result<Value> {
        assert_eq!(world, "box");
        let dir = self.dir.join(instance.to_string());
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("who.txt"), instance.to_string())?;
        self.made.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"dir": dir}))
    }

    async fn ready(&self, _instance: InstanceId, handle: &Value) -> anyhow::Result<Value> {
        Ok(json!({"*": {"config": {"root": handle["dir"]}}}))
    }

    async fn dispose(&self, instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        std::fs::remove_dir_all(handle["dir"].as_str().unwrap_or_default())?;
        self.disposed.lock().unwrap().push(instance);
        Ok(())
    }
}

impl Counting {
    fn disposed(&self) -> Vec<String> {
        let disposed = self.disposed.lock().unwrap();
        disposed.iter().map(ToString::to_string).collect()
    }

    /// Waits until `n` instances are disposed: disposal runs after its
    /// owner ends, on its own task.
    async fn until_disposed(&self, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.disposed.lock().unwrap().len() < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{n} instances are disposed: {:?}", self.disposed()));
    }
}

fn link(factory: Arc<dyn InstanceFactory>, max: Option<usize>) -> Runtime {
    link_with(factory, max, Arc::new([]))
}

fn link_with(
    factory: Arc<dyn InstanceFactory>,
    max: Option<usize>,
    middleware: Arc<[Layer]>,
) -> Runtime {
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware,
    };
    let factories = IndexMap::from([("box".to_owned(), FactoryBinding::new(factory, max))]);
    build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &factories,
            root: Path::new("."),
        })
        .unwrap()
}

/// Calls `profile` in `export`, reading `path` from the instance its patch
/// uses.
async fn read(export: &Arc<ExportInstance>, profile: &str, path: &str) -> String {
    let call = export
        .call(
            profile,
            "start",
            json!({"path": path}),
            CallOptions::default(),
        )
        .unwrap();
    match call.outcome().await {
        CallOutcome::Returned { terminal, data } if terminal.as_str() == "done" => {
            data.as_str().unwrap().to_owned()
        }
        other => panic!("`{profile}` didn't read `{path}`: {other:?}"),
    }
}

fn setup(name: &str, max: Option<usize>) -> (Arc<Counting>, Runtime, HarnessHandle) {
    let factory = Arc::new(Counting {
        dir: scratch(name),
        ..Counting::default()
    });
    let runtime = link(factory.clone(), max);
    (factory, runtime, ivcore::spawn(None))
}

#[tokio::test]
async fn test_a_patch_mints_its_instance_per_entry() {
    let (factory, runtime, harness) = setup("instances-patch", None);
    let export = runtime.instantiate(&harness);
    let first = read(&export, "mine", "who.txt").await;
    factory.until_disposed(1).await;
    let second = read(&export, "mine", "who.txt").await;
    factory.until_disposed(2).await;
    assert_ne!(first, second);
    assert_eq!(factory.disposed(), [first, second]);
}

#[tokio::test]
async fn test_the_image_mints_its_instance_per_export_instance() {
    let (factory, runtime, harness) = setup("instances-export", None);
    let export = runtime.instantiate(&harness);
    let first = read(&export, "shared", "who.txt").await;
    assert_eq!(read(&export, "shared", "who.txt").await, first);
    assert!(factory.disposed().is_empty());
    let other = runtime.instantiate(&harness);
    let second = read(&other, "shared", "who.txt").await;
    assert_ne!(first, second);
    export.dispose();
    factory.until_disposed(1).await;
    assert_eq!(factory.disposed(), [first]);
    other.dispose();
    factory.until_disposed(2).await;
    assert_eq!(factory.made.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_inputs_are_the_instantiators() {
    let (factory, runtime, harness) = setup("instances-input", None);
    assert_eq!(runtime.exports.inputs(), [("given", "box")]);
    let given = runtime.exports.mint("given").unwrap();
    let inputs = IndexMap::from([("given".to_owned(), given.clone())]);
    let a = runtime
        .exports
        .instantiate_with(&harness, inputs.clone())
        .unwrap();
    let b = runtime.exports.instantiate_with(&harness, inputs).unwrap();
    let id = read(&a, "given", "who.txt").await;
    assert_eq!(read(&b, "given", "who.txt").await, id);
    assert_eq!(given.id().to_string(), id);
    // Disposing what it was passed to leaves it alone; its holder owns it.
    a.dispose();
    b.dispose();
    drop((a, b));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(factory.disposed().is_empty());
    drop(given);
    factory.until_disposed(1).await;
    assert_eq!(factory.disposed(), [id]);
    // Every input must be passed.
    let missing = runtime.exports.instantiate_with(&harness, IndexMap::new());
    assert!(
        matches!(&missing, Err(error) if error.to_string().contains("input `given`")),
        "{missing:?}"
    );
}

#[tokio::test]
async fn test_a_world_without_a_factory_is_the_host() {
    let root = scratch("instances-host");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("who.txt"), "host").unwrap();
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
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
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            root: &root,
        })
        .unwrap();
    let export = runtime.instantiate(&ivcore::spawn(None));
    for profile in ["mine", "shared", "given"] {
        assert_eq!(read(&export, profile, "who.txt").await, "host");
    }
}

#[tokio::test]
async fn test_the_local_factory_copies_its_seed() {
    let seed = scratch("instances-seed");
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("who.txt"), "seed").unwrap();
    let dir = scratch("instances-local");
    let factory = Arc::new(LocalFactory {
        seed: Some(seed.clone()),
        dir: dir.clone(),
    });
    let runtime = link(factory, Some(1));
    let export = runtime.instantiate(&ivcore::spawn(None));
    assert_eq!(read(&export, "mine", "who.txt").await, "seed");
    // Each entry's copy is gone once the entry ends.
    tokio::time::timeout(Duration::from_secs(5), async {
        while std::fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_some()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the entry's copy is removed");
    // With `max 1`, the next entry waits for that one's disposal, then runs.
    assert_eq!(read(&export, "mine", "who.txt").await, "seed");
    assert!(seed.join("who.txt").exists());
}

/// Calls `profile` in `export`, returning the error its patch fails with.
async fn refused(export: &Arc<ExportInstance>, profile: &str) -> String {
    let call = export
        .call(
            profile,
            "start",
            json!({"path": "who.txt"}),
            CallOptions::default(),
        )
        .unwrap();
    match call.outcome().await {
        CallOutcome::Returned { terminal, data } if terminal.as_str() == "failed" => {
            data["error"].as_str().unwrap().to_owned()
        }
        other => panic!("`{profile}` wasn't refused: {other:?}"),
    }
}

#[tokio::test]
async fn test_intercepts_see_the_instance_before_its_minted() {
    let factory = Arc::new(Counting {
        dir: scratch("instances-intercept"),
        ..Counting::default()
    });
    let deny = Layer {
        only: Selector {
            tools: "*/files/read_file".parse().unwrap(),
            ..Selector::default()
        },
        kind: LayerKind::Patch {
            profile: "deny".to_owned(),
            hook: Some("check".to_owned()),
        },
    };
    let runtime = link_with(factory.clone(), None, Arc::new([deny]));
    let export = runtime.instantiate(&ivcore::spawn(None));
    // A patch's instance is new per entry, and named before it's minted.
    let first = refused(&export, "mine").await;
    let second = refused(&export, "mine").await;
    assert!(first.starts_with("own "), "{first}");
    assert_ne!(first, second);
    // The image's is the export instance's, the same every call.
    let shared = refused(&export, "shared").await;
    assert!(shared.starts_with("shared "), "{shared}");
    assert_eq!(refused(&export, "shared").await, shared);
    // Refused, nothing was minted.
    assert_eq!(factory.made.load(Ordering::SeqCst), 0);
}

#[test]
fn test_an_intercept_names_a_hook_of_a_patch_with_several() {
    let factory: Arc<dyn InstanceFactory> = Arc::new(Counting::default());
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([Layer::patch("deny")]),
    };
    let factories = IndexMap::from([("box".to_owned(), FactoryBinding::new(factory, None))]);
    let error = build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &factories,
            root: Path::new("."),
        })
        .unwrap_err()
        .to_string();
    assert!(error.contains("its patch has several hooks"), "{error}");
}
