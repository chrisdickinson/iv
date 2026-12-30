//! Instances minted by where they're declared: a patch's per entry into it,
//! the image's per instance of its exported world, and inputs by whoever
//! instantiates it; each by the factory that makes it, on first use.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{host, instantiate, scratch, serve};
use ivagent::serve::{Copies, Workspace};
use ivagent::{
    Caller, Deployment, ExportInstance, FactoryBinding, InstanceConfig, InstanceFactory, Layer,
    LayerKind, LinkFailure, Makes, MemoryStore, Middleware, ProfileSpec, Reach, Registry,
    RemoteFactory, Runtime, Selector, Services, Site, ToolImpl,
};
use ivconfig::{Config, build};
use ivcore::{ActionContext, CallOptions, CallOutcome, HarnessHandle, InstanceId};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, broadcast};

const HARNESS: &str = r#"
world box {
    profile files "ReadFs"
}
instance shared "box"
input given "box"
export {
    profile mine "patch:mine"
    profile shared "patch:shared" { passing box "shared" }
    profile given "patch:given" { passing box "given" }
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
    input box "box"
    hook start {
        param path "string"
        out "read"
    }
    call read "box/files/read_file" {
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
    input box "box"
    hook start {
        param path "string"
        out "read"
    }
    call read "box/files/read_file" {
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
    /// Told when a `request` starts, which then waits to be let go on.
    slow: Option<Slow>,
}

#[derive(Default)]
struct Slow {
    started: Notify,
    finish: Notify,
}

#[async_trait]
impl InstanceFactory for Counting {
    fn describe(&self) -> String {
        "counting".to_owned()
    }

    async fn request(
        &self,
        instance: InstanceId,
        _name: &str,
        world: &str,
    ) -> anyhow::Result<Value> {
        assert_eq!(world, "box");
        if let Some(slow) = &self.slow {
            slow.started.notify_one();
            slow.finish.notified().await;
        }
        let dir = self.dir.join(instance.to_string());
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("who.txt"), instance.to_string())?;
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

/// What the factory makes.
fn makes() -> [Makes; 1] {
    [Makes::World("box".into())]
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
    let factories =
        IndexMap::from([("box".to_owned(), FactoryBinding::new(factory, max, makes()))]);
    build(&config)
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
    let export = instantiate(&runtime, &harness);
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
    let export = instantiate(&runtime, &harness);
    let first = read(&export, "shared", "who.txt").await;
    assert_eq!(read(&export, "shared", "who.txt").await, first);
    assert!(factory.disposed().is_empty());
    let other = instantiate(&runtime, &harness);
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
        .instantiate(&harness, ivcore::Principal::local(), inputs.clone())
        .unwrap();
    let b = runtime
        .exports
        .instantiate(&harness, ivcore::Principal::local(), inputs)
        .unwrap();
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
    let missing =
        runtime
            .exports
            .instantiate(&harness, ivcore::Principal::local(), IndexMap::new());
    assert!(
        matches!(&missing, Err(error) if error.to_string().contains("input `given`")),
        "{missing:?}"
    );
}

#[tokio::test]
async fn test_the_factory_serving_this_machine_makes_what_needs_one() {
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
            factories: &host(&root),
            runner: None,
            root: &root,
        })
        .unwrap();
    let export = instantiate(&runtime, &ivcore::spawn(None));
    for profile in ["mine", "shared", "given"] {
        assert_eq!(read(&export, profile, "who.txt").await, "host");
    }
}

#[tokio::test]
async fn test_each_instance_gets_a_copy() {
    let seed = scratch("instances-seed");
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("who.txt"), "seed").unwrap();
    let dir = scratch("instances-copies");
    let copies = Copies {
        seed: seed.clone(),
        dir: dir.clone(),
    };
    let workspace = Workspace::new(&ivconfig::prelude().unwrap(), std::env::temp_dir()).unwrap();
    let server = serve(Arc::new(workspace.copying(copies)));
    let runtime = link(Arc::new(RemoteFactory::new(Arc::new(server))), Some(1));
    let export = instantiate(&runtime, &ivcore::spawn(None));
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
        kind: LayerKind::Patch("./deny/check".parse().unwrap()),
    };
    let runtime = link_with(factory.clone(), None, Arc::new([deny]));
    let export = instantiate(&runtime, &ivcore::spawn(None));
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
    let factories = IndexMap::from([(
        "box".to_owned(),
        FactoryBinding::new(factory, None, makes()),
    )]);
    let error = build(&config)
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
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("intercept `./deny`: it has several hooks"),
        "{error}"
    );
}

#[tokio::test]
async fn test_a_factory_intercept_can_refuse_minting() {
    let factory = Arc::new(Counting {
        dir: scratch("instances-factory-refuse"),
        ..Counting::default()
    });
    let deny = Layer {
        only: Selector {
            tools: "*/factory/request".parse().unwrap(),
            caller: Some(Caller::Factory),
            ..Selector::default()
        },
        kind: LayerKind::Patch("./deny/check".parse().unwrap()),
    };
    let runtime = link_with(factory.clone(), None, Arc::new([deny]));
    let export = instantiate(&runtime, &ivcore::spawn(None));
    let error = refused(&export, "mine").await;
    assert!(
        error.contains("couldn't make instance `own`: own "),
        "{error}"
    );
    assert_eq!(factory.made.load(Ordering::SeqCst), 0);
}

/// Records the calls it sees, continuing each but `dispose`, which it
/// refuses.
#[derive(Default)]
struct Watching {
    seen: Mutex<Vec<(String, Value)>>,
}

#[async_trait]
impl Middleware for Watching {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        let seen = (site.address().to_string(), arguments.clone());
        self.seen.lock().unwrap().push(seen);
        anyhow::ensure!(site.tool != "dispose", "not disposing");
        next.invoke(ctx, arguments).await
    }
}

impl Watching {
    fn tools(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|(tool, _)| tool.clone()).collect()
    }
}

fn watched(name: &str, caller: Option<Caller>) -> (Arc<Counting>, Arc<Watching>, Runtime) {
    let factory = Arc::new(Counting {
        dir: scratch(name),
        ..Counting::default()
    });
    let watching = Arc::new(Watching::default());
    let layer = Layer {
        only: Selector {
            caller,
            ..Selector::default()
        },
        ..Layer::custom(watching.clone())
    };
    let runtime = link_with(factory.clone(), None, Arc::new([layer]));
    (factory, watching, runtime)
}

#[tokio::test]
async fn test_a_factory_intercept_watches_disposal_without_stopping_it() {
    let (factory, watching, runtime) = watched("instances-factory-watch", Some(Caller::Factory));
    let export = instantiate(&runtime, &ivcore::spawn(None));
    let id = read(&export, "mine", "who.txt").await;
    factory.until_disposed(1).await;
    assert_eq!(factory.disposed(), std::slice::from_ref(&id));
    assert_eq!(
        watching.tools(),
        [
            "own/factory/request",
            "own/factory/ready",
            "own/factory/dispose"
        ]
    );
    let seen = watching.seen.lock().unwrap();
    assert_eq!(
        seen[0].1,
        json!({"instance": id, "name": "own", "world": "box", "factory": "box"})
    );
    assert_eq!(seen[2].1["instance"], json!(id));
    assert!(seen[2].1["handle"]["dir"].is_string(), "{:?}", seen[2].1);
}

#[tokio::test]
async fn test_only_a_factory_intercept_sees_a_factorys_calls() {
    let (factory, watching, runtime) = watched("instances-factory-unseen", None);
    let export = instantiate(&runtime, &ivcore::spawn(None));
    read(&export, "mine", "who.txt").await;
    factory.until_disposed(1).await;
    assert_eq!(watching.tools(), ["own/files/read_file"]);
}

/// A use that's cancelled while its factory makes the instance has it made,
/// then disposed, and holds its place until then.
#[tokio::test]
async fn test_a_use_cancelled_during_request_disposes_what_was_made() {
    let factory = Arc::new(Counting {
        dir: scratch("instances-cancelled"),
        slow: Some(Slow::default()),
        ..Counting::default()
    });
    let slow = factory.slow.as_ref().unwrap();
    let runtime = link(factory.clone(), Some(1));
    let harness = ivcore::spawn(None);
    let export = instantiate(&runtime, &harness);
    let input = json!({"path": "who.txt"});
    let call = export
        .call("mine", "start", input, CallOptions::default())
        .unwrap();
    slow.started.notified().await;
    harness.cancel(call.root());
    assert!(matches!(call.outcome().await, CallOutcome::Cancelled));
    // The next waits for the one still being made.
    let mut next = std::pin::pin!(read(&export, "mine", "who.txt"));
    let soon = Duration::from_millis(100);
    assert!(tokio::time::timeout(soon, &mut next).await.is_err());
    assert_eq!(factory.made.load(Ordering::SeqCst), 0);
    slow.finish.notify_one();
    let id = tokio::select! {
        _ = &mut next => panic!("it was made before the cancelled one was disposed"),
        () = async {
            factory.until_disposed(1).await;
            slow.started.notified().await;
        } => {
            slow.finish.notify_one();
            next.await
        }
    };
    factory.until_disposed(2).await;
    assert_eq!(factory.disposed()[1], id);
    assert_eq!(factory.made.load(Ordering::SeqCst), 2);
}

/// Has the factory make the instance, then fails the call.
struct Regretting;

#[async_trait]
impl Middleware for Regretting {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        next.invoke(ctx, arguments).await?;
        anyhow::bail!("on reflection, no")
    }
}

#[tokio::test]
async fn test_an_intercept_refusing_a_made_instance_disposes_it() {
    let factory = Arc::new(Counting {
        dir: scratch("instances-regretted"),
        ..Counting::default()
    });
    let layer = Layer {
        only: Selector {
            tools: "*/factory/request".parse().unwrap(),
            caller: Some(Caller::Factory),
            ..Selector::default()
        },
        ..Layer::custom(Arc::new(Regretting))
    };
    let runtime = link_with(factory.clone(), None, Arc::new([layer]));
    let export = instantiate(&runtime, &ivcore::spawn(None));
    let error = refused(&export, "mine").await;
    assert!(error.contains("on reflection, no"), "{error}");
    assert_eq!(factory.made.load(Ordering::SeqCst), 1);
    factory.until_disposed(1).await;
}

/// Reads `where.txt` with a profile the runner configures, and tells the time.
const DESK: &str = r#"
world desk {
    profile files "ReadFs"
    profile time
}
world clock {
    profile time
}
instance desk "desk"
instance clock "clock"
export {
    profile look "patch:look" { passing desk "desk" }
    profile now "patch:now" { passing clock "clock" }
}
patch look {
    input desk "desk"
    hook start {
        param path "string"
        out "read"
    }
    hook time {
        out "now"
    }
    call read "desk/files/read_file" {
        success "done"
        error "failed"
    }
    call now "desk/time/now" {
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
patch now {
    input clock "clock"
    hook start {
        out "now"
    }
    call now "clock/time/now" {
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

fn link_desk(
    factories: &IndexMap<String, FactoryBinding>,
    root: &str,
) -> Result<Runtime, LinkFailure> {
    let config = Config::parse(DESK, Path::new("iv.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([]),
    };
    let profiles = IndexMap::from([("files".to_owned(), json!({"root": root}))]);
    let desk = InstanceConfig {
        profiles,
        ..InstanceConfig::default()
    };
    build(&config).unwrap().link(Deployment {
        registry: &Registry::builtin(),
        services: &services,
        providers: &IndexMap::new(),
        instances: &IndexMap::from([("desk".to_owned(), desk)]),
        factories,
        runner: None,
        root: Path::new("."),
    })
}

/// The factory's server gets the runner's config for a profile, resolves its
/// paths where it runs, and isn't asked to tell the time.
#[tokio::test]
async fn test_only_what_needs_a_machine_goes_to_the_factory() {
    let root = scratch("instances-config");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/where.txt"), "here").unwrap();
    let runtime = link_desk(&host(&root), "sub").unwrap();
    let export = instantiate(&runtime, &ivcore::spawn(None));
    assert_eq!(read(&export, "look", "where.txt").await, "here");
    // One beside a profile the factory serves, and one in a world with none.
    for (profile, hook) in [("look", "time"), ("now", "start")] {
        let call = export.call(profile, hook, json!({}), CallOptions::default());
        match call.unwrap().outcome().await {
            CallOutcome::Returned { terminal, .. } if terminal.as_str() == "done" => {}
            other => panic!("`{profile}` failed: {other:?}"),
        }
    }
}

#[test]
fn test_linking_needs_a_factory_for_what_needs_a_machine() {
    let failure = link_desk(&IndexMap::new(), ".").unwrap_err();
    // Nothing in `clock` does.
    assert_eq!(failure.problems.len(), 1, "{failure}");
    let message = failure.to_string();
    let expected = "instance `desk` of world `desk` needs a machine, for its profile `files` \
                    (`ReadFs`), and no factory makes it";
    assert!(message.contains(expected), "{message}");
    let add = r#"  factory here {
      command "ivsrv" "tools"
      makes "*"
  }"#;
    assert!(message.ends_with(add), "{message}");
}

#[tokio::test]
async fn test_a_call_outside_an_export_instance_has_no_instances() {
    let (factory, runtime, harness) = setup("instances-outside", None);
    let input = json!({"path": "who.txt"});
    let patch = &runtime.exports.profiles()["mine"];
    let call = harness
        .call(patch, "start", input, CallOptions::default())
        .unwrap();
    match call.outcome().await {
        CallOutcome::Returned { terminal, data } => {
            assert_eq!(terminal.as_str(), "failed");
            let error = data["error"].as_str().unwrap();
            assert!(
                error.contains("instance `own` is patch `mine`'s"),
                "{error}"
            );
        }
        other => panic!("it didn't fail: {other:?}"),
    }
    assert_eq!(factory.made.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_export_instances_share_only_what_theyre_passed() {
    let (_factory, runtime, harness) = setup("instances-apart", None);
    let given = runtime.exports.mint("given").unwrap();
    let inputs = IndexMap::from([("given".to_owned(), given)]);
    let one = runtime
        .instantiate(&harness, ivcore::Principal::local(), inputs.clone())
        .unwrap();
    let two = runtime
        .instantiate(&harness, ivcore::Principal::local(), inputs)
        .unwrap();
    let three = instantiate(&runtime, &harness);
    let mut ids = Vec::new();
    for export in [&one, &two, &three] {
        let shared = read(export, "shared", "who.txt").await;
        ids.push((shared, read(export, "given", "who.txt").await));
    }
    assert_eq!(ids[0].1, ids[1].1);
    assert_ne!(ids[0].1, ids[2].1);
    assert!(ids[0].0 != ids[1].0 && ids[1].0 != ids[2].0, "{ids:?}");
}
