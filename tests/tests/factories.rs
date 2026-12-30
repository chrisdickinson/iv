//! The runner's factories: which instances each makes, by name, by world, or
//! as the runner's middleware chooses, and the `max` they share.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{host, scratch};
use ivagent::{
    Deployment, ExportInstance, FactoryBinding, InstanceFactory, Layer, Makes, MemoryStore,
    Middleware, ProfileSpec, Reach, Registry, RunnerImage, Runtime, Selector, Services, Site,
    ToolImpl,
};
use ivconfig::{Config, RunnerConfig, build};
use ivcore::{ActionContext, CallOptions, CallOutcome, InstanceId};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

/// Two instances of `box` and one of `crate`, one per entry into `mine`, and
/// a module with its own `box`.
const HARNESS: &str = r#"
import lib "./lib.kdl"
world box {
    profile files "ReadFs"
}
world crate {
    profile files "ReadFs"
}
world pure {
    profile a "patch:a"
}
instance a "box"
instance b "box"
instance c "crate"
instance module "lib"
instance nothing "pure"
export {
    profile a "patch:read" { passing box "a" }
    profile b "patch:read" { passing box "b" }
    profile c "patch:crate" { passing box "c" }
    profile mine "patch:mine"
    profile theirs "patch:theirs" { passing lib "module" }
    profile nothing "patch:nothing" { passing pure "nothing" }
    profile deny "patch:deny"
    profile stop "patch:stop"
}
patch a {
    hook start {
        out "success"
    }
    terminal success
}
patch nothing {
    input pure "pure"
    hook start {
        out "call"
    }
    call call "pure/a/start" {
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
patch theirs {
    input lib "lib"
    hook start {
        param path "string"
        out "read"
    }
    call read "lib/read/start" {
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
// Refuses a factory's call, naming the factory.
patch stop {
    hook start {
        param tool "string"
        out "why"
    }
    render why {
        field error "{{tool}} is refused"
        out "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
patch deny {
    hook start {
        param factory "string"
        param instance "string"
        out "why"
    }
    render why {
        field error "{{factory}} mayn't make {{instance}}"
        out "error"
    }
    terminal success {
        returns "any"
    }
    terminal error {
        param error "string"
    }
}
"#;

const MODULE: &str = r#"
world box {
    profile files "ReadFs"
}
instance own "box"
export {
    profile read "patch:read" { passing box "own" }
}
"#;

/// A patch reading a file of the instance it's passed, or its own.
fn reading(patch: &str, instance: &str) -> String {
    format!(
        r#"
patch {patch} {{
    {instance}
    hook start {{
        param path "string"
        out "read"
    }}
    call read "box/files/read_file" {{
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
"#
    )
}

/// The runner's patches: `fall` has `here` make an instance, or if that fails,
/// `vms`; `read` picks between them by whether it can read `vms.txt`.
const CHOOSING: &str = r#"
world Rules {
    profile files "ReadFs"
}
instance rules "Rules" {
    profile files {
        root "rules"
    }
}
patch fall {
    hook start {
        out "here"
    }
    next here {
        factory "here"
        success "success"
        error "vms"
    }
    next vms {
        factory "vms"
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
patch read {
    input rules "Rules"
    hook start {
        out "path"
    }
    render path {
        field path "vms.txt"
        out "rule"
    }
    call rule "rules/files/read_file" {
        success "found"
        error "here"
    }
    render found {
        field rule "{{.}}"
        out "vms"
    }
    next vms {
        factory "vms"
        success "success"
        error "error"
    }
    next here {
        factory "here"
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
"#;

/// A runner whose `middleware` has `intercepts`, which call [`CHOOSING`].
fn choosing(intercepts: &str) -> String {
    format!("{CHOOSING}middleware {{\n{intercepts}\n}}\n")
}

/// Makes each instance a directory holding `who.txt`: the factory's name,
/// then the instance's and its world's as the factory was told them.
struct Making {
    name: &'static str,
    dir: PathBuf,
    /// Whether it refuses to make any.
    fails: bool,
    /// How many it made that aren't disposed.
    alive: Arc<Mutex<usize>>,
}

#[async_trait]
impl InstanceFactory for Making {
    fn describe(&self) -> String {
        self.name.to_owned()
    }

    async fn request(
        &self,
        instance: InstanceId,
        name: &str,
        world: &str,
    ) -> anyhow::Result<Value> {
        anyhow::ensure!(!self.fails, "none left");
        *self.alive.lock().unwrap() += 1;
        let dir = self.dir.join(instance.to_string());
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("who.txt"),
            format!("{} made {name} of {world}", self.name),
        )?;
        Ok(json!({"dir": dir}))
    }

    async fn ready(&self, _instance: InstanceId, _handle: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn reach(&self, _instance: InstanceId, handle: &Value, _profile: &ProfileSpec) -> Reach {
        Reach::Host(Map::from_iter([("root".to_owned(), handle["dir"].clone())]))
    }

    async fn dispose(&self, _instance: InstanceId, _handle: &Value) -> anyhow::Result<()> {
        *self.alive.lock().unwrap() -= 1;
        Ok(())
    }
}

fn by_name(name: &str) -> Makes {
    Makes::Instance(name.to_owned())
}

fn by_world(world: &str) -> Makes {
    Makes::World(world.to_owned())
}

/// A factory `name`, that makes `makes`.
fn factory(
    name: &'static str,
    max: Option<usize>,
    makes: impl IntoIterator<Item = Makes>,
) -> (String, FactoryBinding) {
    let factory = Arc::new(Making {
        name,
        dir: scratch(&format!("factories-{name}-{}", InstanceId::generate())),
        fails: false,
        alive: Arc::default(),
    });
    (name.to_owned(), FactoryBinding::new(factory, max, makes))
}

/// A factory `name` that refuses to make `makes`.
fn failing(name: &'static str, makes: Makes) -> (String, FactoryBinding) {
    let factory = Making {
        name,
        dir: PathBuf::new(),
        fails: true,
        alive: Arc::default(),
    };
    let binding = FactoryBinding::new(Arc::new(factory), None, [makes]);
    (name.to_owned(), binding)
}

/// Links the harness on the runner `runner`, whose own middleware goes inside
/// `outer`.
fn try_link(
    name: &str,
    factories: impl IntoIterator<Item = (String, FactoryBinding)>,
    runner: &str,
    outer: &[Layer],
) -> Result<Runtime, String> {
    let dir = scratch(&format!("factories-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    let harness = [
        HARNESS,
        &reading("read", "input box \"box\""),
        &reading("crate", "input box \"crate\""),
        &reading("mine", "instance box \"box\""),
    ]
    .concat();
    std::fs::write(dir.join("iv.kdl"), harness).unwrap();
    let module = [MODULE, &reading("read", "input box \"box\"")].concat();
    std::fs::write(dir.join("lib.kdl"), module).unwrap();
    let runner = RunnerConfig::parse(runner, &dir.join("runner.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: [outer, &runner.middleware].concat().into(),
    };
    let own = runner.image().unwrap().map(|image| {
        let instances = runner.own_instance_config(&image).unwrap();
        (image, instances)
    });
    let mut factories: IndexMap<_, _> = factories.into_iter().collect();
    // Unless one makes everything, what the others don't make is this directory.
    if !factories
        .values()
        .any(|factory| factory.makes.contains(&Makes::Everything))
    {
        factories.extend(host(&dir));
    }
    let mut registry = Registry::builtin();
    ivscript::register(&mut registry);
    build(&Config::load(&dir.join("iv.kdl")).unwrap())
        .unwrap()
        .link(Deployment {
            registry: &registry,
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &factories,
            runner: own
                .as_ref()
                .map(|(image, instances)| RunnerImage { image, instances }),
            root: Path::new(&dir),
        })
        .map_err(|error| error.to_string())
}

fn export(
    name: &str,
    factories: impl IntoIterator<Item = (String, FactoryBinding)>,
    runner: &str,
) -> (Runtime, Arc<ExportInstance>) {
    let runtime = try_link(name, factories, runner, &[]).unwrap();
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    (runtime, export)
}

/// Returns what `profile`'s patch reads of `who.txt`, or why it can't.
async fn who(export: &Arc<ExportInstance>, profile: &str) -> String {
    let input = json!({"path": "who.txt"});
    let call = export
        .call(profile, "start", input, CallOptions::default())
        .unwrap();
    let CallOutcome::Returned { data, .. } = call.outcome().await else {
        panic!("`{profile}` doesn't end")
    };
    // A module's patch returns inside its caller's.
    let data = data.get("output").unwrap_or(&data);
    data.as_str()
        .or_else(|| data["error"].as_str())
        .unwrap_or_else(|| panic!("`{profile}` returned {data}"))
        .to_owned()
}

const SOON: Duration = Duration::from_millis(300);

#[tokio::test]
async fn test_instances_of_a_world_come_from_different_factories() {
    let factories = [
        factory("here", None, [by_world("box"), by_world("lib/box")]),
        factory("vms", None, [by_name("b"), by_world("crate")]),
    ];
    let (_runtime, export) = export("select", factories, "");
    assert_eq!(who(&export, "a").await, "here made a of box");
    // A name beats a world.
    assert_eq!(who(&export, "b").await, "vms made b of box");
    assert_eq!(who(&export, "c").await, "vms made c of crate");
    // A patch's own instance is named `box`, as its world is.
    assert_eq!(who(&export, "mine").await, "here made box of box");
    // A module's names are the runner's for them.
    assert_eq!(who(&export, "theirs").await, "here made lib/own of lib/box");
}

#[tokio::test]
async fn test_worlds_share_their_factorys_max() {
    let factories = [factory("vms", Some(1), [by_name("a"), by_world("crate")])];
    let (runtime, first) = export("max", factories, "");
    assert_eq!(who(&first, "a").await, "vms made a of box");
    // `c`'s of another world, and waits for `a` to be disposed.
    let second = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let mut waiting = std::pin::pin!(who(&second, "c"));
    assert!(tokio::time::timeout(SOON, &mut waiting).await.is_err());
    first.dispose();
    let made = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    assert_eq!(made.unwrap(), "vms made c of crate");
}

#[tokio::test]
async fn test_a_runners_patch_falls_back_to_another_factory() {
    let factories = [
        failing("here", by_world("box")),
        factory("vms", None, [by_name("c")]),
    ];
    let runner =
        choosing(r#"    intercept "a/factory/request" caller="factory" invoke="patch:fall""#);
    let (_runtime, export) = export("fall", factories, &runner);
    assert_eq!(who(&export, "a").await, "vms made a of box");
    // Not covered, it's its own factory's to make.
    let error = who(&export, "b").await;
    assert!(
        error.contains("couldn't make instance `b`: here: none left"),
        "{error}"
    );
}

#[tokio::test]
async fn test_a_runners_patch_uses_the_runners_instances() {
    let runner =
        choosing(r#"    intercept "*/factory/request" caller="factory" invoke="patch:read""#);
    for (name, rule, expected) in [("no", false, "here"), ("yes", true, "vms")] {
        let factories = [
            factory("here", None, []),
            factory("vms", None, [by_world("box")]),
        ];
        let name = format!("rules-{name}");
        let (_runtime, export) = export(&name, factories, &runner);
        let rules = scratch(&format!("factories-{name}")).join("rules");
        std::fs::create_dir_all(&rules).unwrap();
        if rule {
            std::fs::write(rules.join("vms.txt"), "").unwrap();
        }
        assert_eq!(who(&export, "a").await, format!("{expected} made a of box"));
    }
}

/// A module's instances are the runner's to place, too.
#[tokio::test]
async fn test_middleware_chooses_for_a_modules_instances() {
    let factories = [
        factory("here", None, []),
        factory("vms", None, [by_world("box"), by_world("lib/box")]),
    ];
    let runner = choosing(
        r#"    intercept "*/factory/request" world="lib/box" caller="factory" invoke="patch:read""#,
    );
    let (_runtime, export) = export("module", factories, &runner);
    assert_eq!(who(&export, "a").await, "vms made a of box");
    assert_eq!(who(&export, "theirs").await, "here made lib/own of lib/box");
}

/// A script chooses with `next({ factory })`, from `iv:factories`, and may try another when one
/// fails. iv fills in the request's other arguments.
#[tokio::test]
async fn test_a_script_chooses_the_factory() {
    if let Err(error) = ivscript::Toolchain::shared() {
        eprintln!("skipping: {error}");
        return;
    }
    let runner = r##"
// Declared for the script to import; the test links its own in their place.
factory here {
    command "here"
    makes "a"
}
factory vms {
    command "vms"
    makes "b"
}
patch place {
    hook start {
        param instance "string"
        param factory "string"
        out "choose"
    }
    script choose {
        param instance "string"
        param factory "string"
        returns "any"
        source #"""
            import { here, vms } from "iv:factories";
            import { next } from "iv:middleware";
            export default async ({ instance, factory }) => {
                if (instance === "b") return await next();
                if (instance === "c") return await next({ factory: "nope" });
                try {
                    return await next({ factory: here });
                } catch {
                    return await next({ factory: vms });
                }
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
middleware {
    intercept "*/factory/request" caller="factory" invoke="patch:place"
}
"##;
    let factories = [
        failing("here", by_name("a")),
        factory("vms", None, []),
        factory("other", None, [by_name("b"), by_name("c")]),
    ];
    let (_runtime, export) = export("script", factories, runner);
    assert_eq!(who(&export, "a").await, "vms made a of box");
    assert_eq!(who(&export, "b").await, "other made b of box");
    let error = who(&export, "c").await;
    assert!(
        error.contains("the runner has no factory `nope`; it has `here`, `vms`, `other`"),
        "{error}"
    );
}

/// The factory that made it gets the instance's other calls.
#[tokio::test]
async fn test_the_factory_chosen_disposes_what_it_made() {
    let making = |name| {
        let alive = Arc::new(Mutex::new(0));
        let factory = Arc::new(Making {
            name,
            dir: scratch(&format!("factories-{name}-{}", InstanceId::generate())),
            fails: name == "here",
            alive: alive.clone(),
        });
        (factory, alive)
    };
    for (name, outer, made) in [
        ("kept", None, true),
        ("wasted", Some(Layer::custom(Arc::new(Wasting))), false),
    ] {
        let ((here, _), (vms, alive)) = (making("here"), making("vms"));
        let factories = [
            (
                "here".to_owned(),
                FactoryBinding::new(here, None, [by_name("a")]),
            ),
            ("vms".to_owned(), FactoryBinding::new(vms, Some(1), [])),
        ];
        let runner =
            choosing(r#"    intercept "*/factory/request" caller="factory" invoke="patch:fall""#);
        let outer: Vec<Layer> = outer.map(requests).into_iter().collect();
        let runtime = try_link(&format!("dispose-{name}"), factories, &runner, &outer).unwrap();
        let export = runtime
            .instantiate(
                &ivcore::spawn(None),
                ivcore::Principal::local(),
                IndexMap::new(),
            )
            .unwrap();
        let who = who(&export, "a").await;
        if made {
            assert_eq!(who, "vms made a of box");
            assert_eq!(*alive.lock().unwrap(), 1);
        } else {
            assert!(who.contains("changed its mind"), "{who}");
        }
        export.dispose();
        drop(export);
        tokio::time::timeout(Duration::from_secs(5), runtime.close())
            .await
            .expect("everything's disposed");
        assert_eq!(*alive.lock().unwrap(), 0, "{name}");
    }
}

/// Fails a `request` that succeeded.
struct Wasting;

#[async_trait]
impl Middleware for Wasting {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        next.invoke(ctx, arguments).await?;
        anyhow::bail!("changed its mind")
    }
}

/// Continues a `request` with each of these factories in turn, whatever
/// comes of it, returning the last's result.
struct Trying(&'static [&'static str]);

#[async_trait]
impl Middleware for Trying {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        _arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        let mut result = Err(anyhow::anyhow!("nothing to try"));
        for factory in self.0 {
            result = next.invoke(ctx, json!({"factory": factory})).await;
        }
        result
    }
}

/// A runner with an instance `box`, as the image has, and patches to read it:
/// `read`, and `guard`, an intercept that does so before it continues.
fn boxed(middleware: &str) -> String {
    let guard = r#"
instance box "box"
world box {
    profile files "ReadFs"
}
patch guard {
    input box "box"
    hook start {
        out "path"
    }
    render path {
        field path "who.txt"
        out "look"
    }
    call look "box/files/read_file" {
        success "seen"
        error "error"
    }
    render seen {
        field text "{{.}}"
        out "next"
    }
    next next {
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
"#;
    let read = reading("read", r#"input box "box""#);
    format!("{guard}{read}middleware {{\n{middleware}\n}}\n")
}

/// Calls the runner's own patch `read`.
async fn read_own(runtime: &Runtime) -> String {
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    who(&export.runner().unwrap(), "read").await
}

#[tokio::test]
async fn test_factories_make_the_runners_instances() {
    // Apart from the image's of the same name.
    for (name, makes) in [
        ("own-name", by_name("runner/box")),
        ("own-world", by_world("runner/box")),
    ] {
        let factories = [
            factory("here", None, [by_world("box")]),
            factory("vms", Some(1), [makes]),
        ];
        let (runtime, export) = export(name, factories, &boxed(""));
        assert_eq!(
            read_own(&runtime).await,
            "vms made runner/box of runner/box"
        );
        assert_eq!(who(&export, "a").await, "here made a of box");
    }
    // Middleware chooses for them, too.
    let factories = [
        factory("here", None, [by_world("runner/box")]),
        factory("vms", None, []),
    ];
    let trying = Layer::custom(Arc::new(Trying(&["vms"])));
    let mut trying = requests(trying);
    trying.only.world = Some("runner/box".to_owned());
    let runtime = try_link("own-chosen", factories, &boxed(""), &[trying]).unwrap();
    assert_eq!(
        read_own(&runtime).await,
        "vms made runner/box of runner/box"
    );
}

/// The runner's patches keep an instance per export instance, which its
/// triggers and its middleware share.
#[tokio::test]
async fn test_export_instances_share_none_of_the_runners_instances() {
    let alive = Arc::new(Mutex::new(0));
    let making = Arc::new(Making {
        name: "vms",
        dir: scratch("factories-paired-made"),
        fails: false,
        alive: alive.clone(),
    });
    let factories = [(
        "vms".to_owned(),
        FactoryBinding::new(making, None, [by_name("runner/box")]),
    )];
    let intercept = r#"    intercept "a" invoke="patch:guard""#;
    let (runtime, one) = export("paired", factories, &boxed(intercept));
    let two = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    for (export, expected) in [(&one, 1), (&two, 2)] {
        who(export, "a").await;
        who(&export.runner().unwrap(), "read").await;
        assert_eq!(*alive.lock().unwrap(), expected);
    }
    one.close().await;
    // Its triggers call nothing more, and the other's go on.
    assert!(one.runner().is_none());
    who(&two.runner().unwrap(), "read").await;
    two.close().await;
    tokio::time::timeout(Duration::from_secs(5), runtime.close())
        .await
        .expect("every instance is disposed");
    assert_eq!(*alive.lock().unwrap(), 0);
}

/// By name, or else by world, or else the one making everything, a module's
/// and the runner's own included.
#[tokio::test]
async fn test_a_factory_makes_everything_no_other_does() {
    let factories = [
        factory("rest", None, [Makes::Everything]),
        factory("vms", None, [by_world("box")]),
        factory("here", None, [by_name("b")]),
    ];
    let (runtime, export) = export("everything", factories, &boxed(""));
    assert_eq!(who(&export, "a").await, "vms made a of box");
    assert_eq!(who(&export, "b").await, "here made b of box");
    assert_eq!(who(&export, "c").await, "rest made c of crate");
    assert_eq!(who(&export, "theirs").await, "rest made lib/own of lib/box");
    assert_eq!(
        read_own(&runtime).await,
        "rest made runner/box of runner/box"
    );
    let twice = [
        factory("rest", None, [Makes::Everything]),
        factory("more", None, [Makes::Everything]),
    ];
    let error = try_link("everything-twice", twice, "", &[]).unwrap_err();
    let expected = "factory `more`: it makes everything, and so does factory `rest`";
    assert_eq!(error.matches(expected).count(), 1, "{error}");
}

#[tokio::test]
async fn test_middleware_covers_what_the_runners_patches_call() {
    let refused = "runner/box/files/read_file is refused";
    for (index, (only, own, image)) in [
        ("", true, true),
        (r#""*/files""#, true, true),
        (r#"caller="patch""#, true, true),
        (r#""runner/box""#, true, false),
        (r#"world="runner/box""#, true, false),
        (r#""a""#, false, true),
        (r#"world="box""#, false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let factories = [factory(
            "here",
            None,
            [by_world("box"), by_world("runner/box")],
        )];
        let runner = boxed(&format!("    intercept {only} invoke=\"./stop\""));
        let (runtime, export) = export(&format!("covers-{index}"), factories, &runner);
        let read = read_own(&runtime).await;
        assert_eq!(read == refused, own, "{only}: {read}");
        let read = who(&export, "a").await;
        assert_eq!(
            read == "a/files/read_file is refused",
            image,
            "{only}: {read}"
        );
    }
}

/// `guard` reads the runner's `box`, which its own intercepts cover: the
/// calls, and the `request` that makes it.
#[tokio::test]
async fn test_an_intercept_skips_its_own_calls() {
    let factories = || {
        [factory(
            "here",
            None,
            [by_world("box"), by_world("runner/box")],
        )]
    };
    const SECONDS: Duration = Duration::from_secs(5);
    let calls = r#"    intercept "*" invoke="patch:guard""#;
    let (runtime, _export) = export("skips-calls", factories(), &boxed(calls));
    let read = tokio::time::timeout(SECONDS, read_own(&runtime)).await;
    assert_eq!(read.unwrap(), "here made runner/box of runner/box");
    let requests = r#"    intercept "*/factory/request" caller="factory" invoke="patch:guard""#;
    let (_runtime, export) = export("skips-requests", factories(), &boxed(requests));
    let read = tokio::time::timeout(SECONDS, who(&export, "a")).await;
    assert_eq!(read.unwrap(), "here made a of box");
}

#[tokio::test]
async fn test_a_runner_without_patches_has_nothing_to_make() {
    let factories = [factory("vms", None, [by_name("runner/box")])];
    let error = try_link("own-none", factories, "", &[]).unwrap_err();
    assert!(
        error.contains("it makes instance `runner/box`, and the runner declares no patches"),
        "{error}"
    );
    let factories = [factory("vms", None, [by_name("runner/nope")])];
    let error = try_link("own-nope", factories, &boxed(""), &[]).unwrap_err();
    assert!(
        error.contains("the runner's patches: factory `vms`: it makes instance `nope`"),
        "{error}"
    );
}

fn requests(layer: Layer) -> Layer {
    Layer {
        only: Selector {
            tools: "*/factory/request".parse().unwrap(),
            caller: Some(ivagent::Caller::Factory),
            ..Selector::default()
        },
        ..layer
    }
}

#[tokio::test]
async fn test_only_one_factory_makes_an_instance() {
    let try_each = |name, factories: &'static [&str]| async move {
        let all = [
            factory("here", None, [by_name("a")]),
            factory("vms", None, []),
        ];
        let trying = requests(Layer::custom(Arc::new(Trying(factories))));
        let runtime = try_link(name, all, "", &[trying]).unwrap();
        who(
            &runtime
                .instantiate(
                    &ivcore::spawn(None),
                    ivcore::Principal::local(),
                    IndexMap::new(),
                )
                .unwrap(),
            "a",
        )
        .await
    };
    let made = "vms made a of box";
    assert_eq!(try_each("again", &["vms", "vms"]).await, made);
    let error = try_each("both", &["vms", "here"]).await;
    assert!(
        error.contains("factory `vms` already made the instance"),
        "{error}"
    );
    let error = try_each("nope", &["nope"]).await;
    assert!(
        error.contains("the runner has no factory `nope`; it has `here`, `vms`"),
        "{error}"
    );
}

#[tokio::test]
async fn test_an_intercept_is_told_the_factory() {
    let factories = || {
        [
            factory("here", None, [by_name("a")]),
            factory("vms", None, []),
        ]
    };
    let deny = requests(Layer::patch("deny"));
    // The one that `makes` it, or the one an outer intercept chose.
    let chosen = requests(Layer::custom(Arc::new(Trying(&["vms"]))));
    for (name, layers, told) in [
        ("told", vec![deny.clone()], "here"),
        ("told-chosen", vec![chosen, deny], "vms"),
    ] {
        let runtime = try_link(name, factories(), "", &layers).unwrap();
        let export = runtime
            .instantiate(
                &ivcore::spawn(None),
                ivcore::Principal::local(),
                IndexMap::new(),
            )
            .unwrap();
        let error = who(&export, "a").await;
        assert!(error.contains(&format!("{told} mayn't make a")), "{error}");
    }
}

/// Only a factory's calls have a `factory`, so a hook needing one can't take
/// others.
#[tokio::test]
async fn test_an_intercept_of_other_calls_has_no_factory() {
    let error = try_link("untold", [], "", &[Layer::patch("deny")]).unwrap_err();
    assert!(error.contains("can't take an intercepted call"), "{error}");
}

#[tokio::test]
async fn test_what_a_patch_chooses_is_checked() {
    let error = |name, intercept: &str| {
        let factories = [factory("vms", None, [by_name("a")])];
        try_link(name, factories, &choosing(intercept), &[]).unwrap_err()
    };
    let message = error(
        "nowhere",
        r#"    intercept "*/factory/request" caller="factory" invoke="patch:fall""#,
    );
    assert!(
        message.contains(
            "intercept `patch:fall`: it continues with factory `here`, which the runner doesn't \
             have"
        ),
        "{message}"
    );
    let message = error(
        "wide",
        r#"    intercept caller="factory" interface="Factory" invoke="patch:read""#,
    );
    assert!(
        message.contains("so it must select only factories' `request`s"),
        "{message}"
    );
    let message = error("undeclared", r#"    intercept "a" invoke="patch:gone""#);
    assert!(
        message.contains("intercept `patch:gone`: the runner declares no such patch"),
        "{message}"
    );
}

#[tokio::test]
async fn test_factories_make_what_the_image_has_once() {
    let error = |name, factories: Vec<(String, FactoryBinding)>| {
        try_link(name, factories, "", &[]).unwrap_err()
    };
    let factories = vec![
        factory("here", None, [by_name("nope"), by_world("lib/nope")]),
        factory("vms", None, [by_world("pure"), by_name("module")]),
    ];
    let message = error("unknown", factories);
    for expected in [
        "factory `here`: it makes instance `nope`, which the image doesn't have",
        "factory `here`: it makes world `nope`, which the image doesn't have",
        "factory `vms`: it makes world `pure`, but nothing in that needs a machine",
        "factory `vms`: it makes instance `module`, but nothing in that needs a machine",
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
    let factories = vec![
        factory("here", None, [by_name("a"), by_world("box")]),
        factory("vms", None, [by_name("b"), by_name("a"), by_world("box")]),
    ];
    let message = error("twice", factories);
    for expected in [
        "factory `vms`: it makes instance `a`, and so does factory `here`",
        "factory `vms`: it makes world `box`, and so does factory `here`",
    ] {
        assert!(message.contains(expected), "{expected}: {message}");
    }
    assert!(!message.contains("instance `b`"), "{message}");
}
