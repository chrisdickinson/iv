//! Worlds attached to others (`instance { with <world> <input> }`): extensions, which
//! add profiles, and lifecycles, which prepare an instance and clean up
//! after it; and patches passed the instances they use.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, host, instantiate, scratch};
use ivagent::{
    Caller, Capability, Deployment, ExportInstance, FactoryBinding, InstanceFactory, Layer, Makes,
    MemoryStore, Middleware, ProfileSpec, ProviderBinding, ProviderPath, Reach, Registry, Runtime,
    Selector, Services, Site, ToolImpl,
};
use ivconfig::{Config, build};
use ivcore::{ActionContext, CallOptions, CallOutcome, InstanceId};
use ivllm::Message;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

/// `box` is made by the runner, `prep` writes `ready.txt` in it, then
/// `label` copies that to `label.txt`, and both before anything reads it.
/// `notes` reads the files of whichever instance it's attached to.
const HARNESS: &str = r#"
provider main
world files {
    profile files "ReadFs"
}
world writable {
    profile files "ReadFs"
    profile edits "WriteFs"
}
world notes {
    input fs "files"
    profile notes "patch:notes" { passing fs "fs" }
}
world setup {
    input fs "writable"
    profile prep "patch:prep" { passing fs "fs" }
    profile label "patch:label" { passing fs "fs" }
}
world box {
    profile files "ReadFs"
    profile edits "WriteFs"
    instance {
        with notes fs
        with "setup/prep" fs
        with "setup/label" fs
    }
}
world plain {
    profile files "ReadFs"
}
world tools {
    profile read "patch:read"
}
instance one "box"
instance two "plain"
instance tools "tools"
export {
    profile one "patch:read" { passing fs "one" }
    profile two "patch:read" { passing fs "two" }
    profile notes "patch:through" { passing box "one" }
    profile chosen "patch:choose" { passing a "one"; passing b "two" }
    profile chat "patch:chat" { passing box "one" }
}

patch prep {
    input fs "writable"
    hook ready {
        param instance "string"
        out "text"
    }
    render text {
        field path "ready.txt"
        field content "ready {{instance}}"
        out "write"
    }
    call write "fs/edits/write_file" {
        success "ok"
        error "error"
    }
    hook dispose {
        param instance "string"
        out "bye"
    }
    render bye {
        field path "bye.txt"
        field content "bye {{instance}}"
        out "write_bye"
    }
    call write_bye "fs/edits/write_file" {
        success "ok"
        error "error"
    }
    terminal ok {
        returns "string"
    }
    terminal error {
        param error "string"
    }
}

// Hooks without params: a lifecycle needn't take the instance's id.
patch label {
    input fs "writable"
    hook ready {
        out "path"
    }
    render path {
        field path "ready.txt"
        out "read"
    }
    call read "fs/files/read_file" {
        success "copy"
        error "error"
    }
    render copy {
        field path "label.txt"
        field content "labeled: {{.}}"
        out "write"
    }
    call write "fs/edits/write_file" {
        success "ok"
        error "error"
    }
    hook dispose {
        out "nothing"
    }
    render nothing {
        field error "nothing to clean up"
        out "error"
    }
    terminal ok {
        returns "string"
    }
    terminal error {
        param error "string"
    }
}

patch read {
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

patch notes {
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

patch through {
    input box "box"
    hook start {
        param path "string"
        out "read"
    }
    call read "box/notes/start" {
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

patch choose {
    input a "files"
    input b "files"
    hook first {
        param path "string"
        out "a_read"
    }
    hook second {
        param path "string"
        out "b_read"
    }
    call a_read "tools/read/start" {
        passing fs "a"
        success "done"
        error "failed"
    }
    call b_read "tools/read/start" {
        passing fs "b"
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

patch chat {
    input box "box"
    hook start {
        param message "string"
        out "chat"
    }
    agent chat {
        provider "main"
        using "box"
        prompt "{{message}}"
        reply "reply"
    }
    terminal reply {
        param text "string"
    }
}
"#;

/// Makes each instance a directory holding `who.txt`, recording what
/// happens to it, and what `bye.txt` says when it's disposed.
#[derive(Default)]
struct Recording {
    dir: PathBuf,
    log: Mutex<Vec<String>>,
}

#[async_trait]
impl InstanceFactory for Recording {
    fn describe(&self) -> String {
        "recording".to_owned()
    }

    async fn request(
        &self,
        instance: InstanceId,
        _name: &str,
        world: &str,
    ) -> anyhow::Result<Value> {
        let dir = self.dir.join(instance.to_string());
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("who.txt"), format!("{world} {instance}"))?;
        self.log(format!("request {world}"));
        Ok(json!({"dir": dir}))
    }

    async fn ready(&self, _instance: InstanceId, _handle: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn reach(&self, _instance: InstanceId, handle: &Value, _profile: &ProfileSpec) -> Reach {
        Reach::Host(Map::from_iter([("root".to_owned(), handle["dir"].clone())]))
    }

    async fn dispose(&self, _instance: InstanceId, handle: &Value) -> anyhow::Result<()> {
        let dir = Path::new(handle["dir"].as_str().unwrap_or_default());
        let bye = std::fs::read_to_string(dir.join("bye.txt")).unwrap_or_default();
        std::fs::remove_dir_all(dir)?;
        self.log(format!("dispose {bye}"));
        Ok(())
    }
}

impl Recording {
    fn log(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn lines(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// Records the calls it sees, in the order they start.
#[derive(Default)]
struct Watching {
    seen: Mutex<Vec<String>>,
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
        self.seen.lock().unwrap().push(site.address().to_string());
        next.invoke(ctx, arguments).await
    }
}

/// Links `harness`, a file called `iv.kdl` beside `lib.kdl`, with `box` and
/// `plain` made by the returned factory, and the factory's calls and
/// lifecycles' watched.
fn link(
    name: &str,
    harness: &str,
    module: &str,
    provider: Arc<ScriptedProvider>,
) -> (Arc<Recording>, Arc<Watching>, Runtime) {
    let dir = scratch(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("iv.kdl"), harness).unwrap();
    std::fs::write(dir.join("lib.kdl"), module).unwrap();
    let factory = Arc::new(Recording {
        dir: dir.join("made"),
        ..Recording::default()
    });
    let watching = Arc::new(Watching::default());
    let image = build(&Config::load(&dir.join("iv.kdl")).unwrap()).unwrap();
    let factories = ["box", "plain"]
        .into_iter()
        .filter(|world| image.worlds.contains_key(*world))
        .map(|world| {
            let factory = factory.clone() as Arc<dyn InstanceFactory>;
            let makes = [Makes::World(world.to_owned())];
            (world.to_owned(), FactoryBinding::new(factory, None, makes))
        })
        .chain(host(&dir))
        .collect();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware: Arc::new([Layer {
            only: Selector {
                caller: Some(Caller::Factory),
                ..Selector::default()
            },
            ..Layer::custom(watching.clone())
        }]),
    };
    let providers = IndexMap::from([(
        "main".to_owned(),
        ProviderBinding {
            provider,
            path: ProviderPath::default(),
            capabilities: [Capability::Tools, Capability::StructuredOutput]
                .into_iter()
                .collect(),
        },
    )]);
    let runtime = image
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &providers,
            instances: &IndexMap::new(),
            factories: &factories,
            runner: None,
            root: &dir,
        })
        .unwrap();
    (factory, watching, runtime)
}

fn idle() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new([]))
}

/// Reads `path` through `hook` of `profile`, returning its terminal and
/// output, those of the patch it called if it called one.
async fn read(
    export: &Arc<ExportInstance>,
    profile: &str,
    hook: &str,
    path: &str,
) -> (String, Value) {
    let call = export
        .call(profile, hook, json!({"path": path}), CallOptions::default())
        .unwrap();
    match call.outcome().await {
        CallOutcome::Returned { terminal, data } => match data.get("terminal") {
            Some(inner) => (inner.as_str().unwrap().to_owned(), data["output"].clone()),
            None => (terminal.to_string(), data),
        },
        other => panic!("`{profile}` didn't return: {other:?}"),
    }
}

async fn close(export: &Arc<ExportInstance>, runtime: &Runtime) {
    export.dispose();
    tokio::time::timeout(Duration::from_secs(5), runtime.close())
        .await
        .expect("every instance is disposed");
}

#[tokio::test]
async fn test_lifecycles_prepare_an_instance_before_its_owner_gets_it() {
    let (factory, watching, runtime) = link("attach-lifecycle", HARNESS, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (terminal, label) = read(&export, "one", "start", "label.txt").await;
    assert_eq!(terminal, "done", "{label}");
    let (_, who) = read(&export, "one", "start", "who.txt").await;
    let id = who.as_str().unwrap().strip_prefix("box ").unwrap();
    // Each ran in the order it's attached: `label` saw what `prep` wrote.
    assert_eq!(label, format!("labeled: ready {id}"));
    // Attached once, though it's been used twice.
    assert_eq!(factory.lines(), ["request box"]);
    close(&export, &runtime).await;
    // They clean up in reverse, before the factory disposes the instance;
    // `label` failing to doesn't stop that.
    assert_eq!(
        factory.lines(),
        ["request box".to_owned(), format!("dispose bye {id}")]
    );
    assert_eq!(
        *watching.seen.lock().unwrap(),
        [
            "one/factory/request",
            "one/factory/ready",
            "one/prep/ready",
            "one/label/ready",
            "one/label/dispose",
            "one/prep/dispose",
            "one/factory/dispose",
        ]
    );
}

#[tokio::test]
async fn test_a_failing_ready_fails_the_mint_and_disposes_the_instance() {
    // `label` is first now, so there's nothing for it to read.
    let harness = HARNESS.replace("        with \"setup/prep\" fs\n", "");
    let (factory, _, runtime) = link("attach-unready", &harness, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (terminal, data) = read(&export, "one", "start", "who.txt").await;
    assert_eq!(terminal, "failed");
    let error = data["error"].as_str().unwrap();
    assert!(
        error.contains("instance `one` isn't ready: `setup/label`"),
        "{error}"
    );
    assert!(error.contains("ready.txt"), "{error}");
    close(&export, &runtime).await;
    let lines = factory.lines();
    assert_eq!(lines[0], "request box");
    assert!(lines[1..].iter().any(|line| line.starts_with("dispose")));
    let requests = lines.iter().filter(|line| line.starts_with("request"));
    let disposals = lines.iter().filter(|line| line.starts_with("dispose"));
    assert_eq!(requests.count(), disposals.count(), "{lines:?}");
}

#[tokio::test]
async fn test_an_extension_acts_on_the_instance_its_attached_to() {
    let (factory, _, runtime) = link("attach-extension", HARNESS, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (_, own) = read(&export, "one", "start", "who.txt").await;
    let (terminal, notes) = read(&export, "notes", "start", "who.txt").await;
    assert_eq!((terminal.as_str(), &notes), ("done", &own));
    assert_eq!(factory.lines(), ["request box"]);
    close(&export, &runtime).await;
}

#[tokio::test]
async fn test_an_agent_sees_an_extensions_tools_beside_its_worlds() {
    let provider = Arc::new(ScriptedProvider::new([Message::assistant("Hi.")]));
    let (_, _, runtime) = link("attach-agent", HARNESS, "", provider.clone());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let outcome = export
        .call(
            "chat",
            "start",
            json!({"message": "hi"}),
            CallOptions::default(),
        )
        .unwrap()
        .outcome()
        .await;
    assert!(
        matches!(outcome, CallOutcome::Returned { .. }),
        "{outcome:?}"
    );
    let seen = provider.seen();
    // A lifecycle's hooks aren't tools.
    assert_eq!(
        seen[0].tools,
        [
            "list_dir",
            "read_file",
            "search",
            "write_file",
            "edit_file",
            "delete_file",
            "notes"
        ]
    );
    close(&export, &runtime).await;
}

#[tokio::test]
async fn test_one_patch_runs_in_whichever_instance_its_profile_passes() {
    let (factory, _, runtime) = link("attach-slots", HARNESS, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (_, one) = read(&export, "one", "start", "who.txt").await;
    let (_, two) = read(&export, "two", "start", "who.txt").await;
    assert!(one.as_str().unwrap().starts_with("box "), "{one}");
    assert!(two.as_str().unwrap().starts_with("plain "), "{two}");
    // A call can pass one too, to a patch whose profile leaves it open.
    assert_eq!(read(&export, "chosen", "first", "who.txt").await.1, one);
    assert_eq!(read(&export, "chosen", "second", "who.txt").await.1, two);
    assert_eq!(factory.lines(), ["request box", "request plain"]);
    close(&export, &runtime).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_a_calls_first_action_has_what_the_patch_is_passed() {
    // Its first action runs on another thread as soon as the call is sent.
    let (_, _, runtime) = link("attach-first", HARNESS, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    for _ in 0..200 {
        let (terminal, data) = read(&export, "two", "start", "who.txt").await;
        assert_eq!(terminal, "done", "{data}");
    }
    close(&export, &runtime).await;
}

#[tokio::test]
async fn test_closing_disposes_the_inputs_it_was_passed() {
    let harness = HARNESS.replace("instance two", "input two");
    let (factory, _, runtime) = link("attach-input", &harness, "", idle());
    let export = instantiate(&runtime, &ivcore::spawn(None));
    read(&export, "two", "start", "who.txt").await;
    export.dispose();
    drop(export);
    tokio::time::timeout(Duration::from_secs(5), runtime.close())
        .await
        .expect("every instance is disposed");
    assert_eq!(factory.lines(), ["request plain", "dispose "]);
}

/// Attaches the module to two worlds; it keeps an instance of its own.
const IMPORTER: &str = r#"
import lib "./lib.kdl"
world box {
    profile files "ReadFs"
    instance {
        with lib fs as="lib_*"
    }
}
world plain {
    profile files "ReadFs"
    instance {
        with lib fs
    }
}
instance one "box"
instance two "plain"
export {
    profile one "patch:one" { passing box "one" }
    profile two "patch:two" { passing plain "two" }
}
patch one {
    input box "box"
    hook theirs {
        param path "string"
        out "read"
    }
    hook own {
        param path "string"
        out "write"
    }
    call read "box/lib_keep/theirs" {
        success "done"
    }
    call write "box/lib_keep/own" {
        success "done"
    }
    terminal done {
        returns "any"
    }
}
patch two {
    input plain "plain"
    hook theirs {
        param path "string"
        out "read"
    }
    hook own {
        param path "string"
        out "write"
    }
    call read "plain/keep/theirs" {
        success "done"
    }
    call write "plain/keep/own" {
        success "done"
    }
    terminal done {
        returns "any"
    }
}
"#;

const MODULE: &str = r#"
world files {
    profile files "ReadFs"
}
input fs "files"
instance own "files"
export {
    profile keep "patch:keep" { passing theirs "fs"; passing own "own" }
}
patch keep {
    input theirs "files"
    input own "files"
    hook theirs {
        param path "string"
        out "read"
    }
    hook own {
        param path "string"
        out "read_own"
    }
    call read "theirs/files/read_file" {
        success "done"
        error "failed"
    }
    call read_own "own/files/read_file" {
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

#[tokio::test]
async fn test_a_module_is_attached_to_each_instance_of_a_world() {
    let (factory, _, runtime) = link("attach-module", IMPORTER, MODULE, idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (_, one) = read(&export, "one", "theirs", "who.txt").await;
    let (_, two) = read(&export, "two", "theirs", "who.txt").await;
    assert!(one.as_str().unwrap().starts_with("box "), "{one}");
    assert!(two.as_str().unwrap().starts_with("plain "), "{two}");
    // Its own instance is no one's to make here, so it's the host's files.
    let (terminal, error) = read(&export, "one", "own", "who.txt").await;
    assert_eq!(terminal, "failed", "{error}");
    let (terminal, _) = read(&export, "two", "own", "iv.kdl").await;
    assert_eq!(terminal, "done");
    close(&export, &runtime).await;
    assert_eq!(
        factory.lines(),
        ["request box", "request plain", "dispose ", "dispose "]
    );
}

/// The module's own name for what it's attached to means nothing to its
/// importer, which passes its own `fs` here.
#[tokio::test]
async fn test_an_attached_module_is_passed_its_importers_instances() {
    let importer = IMPORTER
        .replace("fs\n    }", "fs { passing own \"fs\"; }\n    }")
        .replace("as=\"lib_*\"\n", "as=\"lib_*\" { passing own \"fs\"; }\n")
        .replace("instance two", "instance fs \"plain_files\"\ninstance two")
        .replace(
            "instance one",
            "world plain_files {\n    profile files \"ReadFs\"\n}\ninstance one",
        );
    let module = MODULE.replace("instance own", "input own");
    let (_, _, runtime) = link("attach-passing", &importer, &module, idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (_, one) = read(&export, "one", "theirs", "who.txt").await;
    assert!(one.as_str().unwrap().starts_with("box "), "{one}");
    // Its importer's `fs` is the host's files, with no `who.txt`.
    let (terminal, error) = read(&export, "one", "own", "who.txt").await;
    assert_eq!(terminal, "failed", "{error}");
    let (terminal, _) = read(&export, "one", "own", "iv.kdl").await;
    assert_eq!(terminal, "done");
    close(&export, &runtime).await;
}

/// A profile may pass some of its patch's inputs and leave the rest open,
/// and a call fills each by name.
#[tokio::test]
async fn test_a_call_fills_the_inputs_left_open() {
    let source = |left: &str, right: &str| {
        format!(
            r#"
world plain {{
    profile files "ReadFs"
}}
world box {{
    profile files "ReadFs"
}}
world tools {{
    profile pair "patch:pair"
    profile half "patch:pair" {{ passing left "one"; as "half" }}
}}
instance one "box"
instance two "plain"
instance tools "tools"
export {{
    profile pair "patch:choose"
}}
patch choose {{
    hook both {{
        param path "string"
        out "all"
    }}
    hook half {{
        param path "string"
        out "some"
    }}
    call all "tools/pair/start" {{
        passing left "{left}"
        passing right "{right}"
        success "done"
        error "failed"
    }}
    call some "tools/half/start" {{
        passing right "{right}"
        success "done"
        error "failed"
    }}
    terminal done {{
        returns "any"
    }}
    terminal failed {{
        param error "string"
    }}
}}
patch pair {{
    input left "plain"
    input right "plain"
    hook start {{
        param path "string"
        out "left" "right"
    }}
    call left "left/files/read_file" {{
        success "text"
        error "failed"
    }}
    call right "right/files/read_file" {{
        success "text"
        error "failed"
    }}
    wait text {{
        out "done"
    }}
    terminal done {{
        returns "any"
    }}
    terminal failed {{
        param error "string"
    }}
}}
"#
        )
    };
    let (_, _, runtime) = link("call-pair", &source("one", "two"), "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    for hook in ["both", "half"] {
        let (terminal, read) = read(&export, "pair", hook, "who.txt").await;
        assert_eq!(terminal, "done", "{read}");
        let text = |edge: &str| {
            let arrived = read["results"].as_array().unwrap();
            let one = arrived.iter().find(|one| one["edge"] == edge).unwrap();
            one["data"].as_str().unwrap().to_owned()
        };
        assert!(text("left.success").starts_with("box "), "{hook}: {read}");
        assert!(
            text("right.success").starts_with("plain "),
            "{hook}: {read}"
        );
    }
    close(&export, &runtime).await;
}

/// A world attached to one instance is passed another, which its patches
/// use beside it.
#[tokio::test]
async fn test_an_attached_world_is_passed_its_other_inputs() {
    let source = r#"
world files {
    profile files "ReadFs"
}
world plain {
    profile files "ReadFs"
}
world both {
    input here "files"
    input there "files"
    profile keep "patch:keep" { passing theirs "here"; passing own "there"; }
}
world box {
    profile files "ReadFs"
    instance {
        with both here { passing there "two"; }
    }
}
instance one "box"
instance two "plain"
export {
    profile one "patch:one" { passing box "one"; }
}
"#;
    let one = &IMPORTER[IMPORTER.find("patch one").unwrap()..IMPORTER.find("patch two").unwrap()];
    let keep = &MODULE[MODULE.find("patch keep").unwrap()..];
    let source = format!("{source}{}{keep}", one.replace("lib_keep", "keep"));
    let (_, _, runtime) = link("attach-both", &source, "", idle());
    let export = runtime
        .instantiate(
            &ivcore::spawn(None),
            ivcore::Principal::local(),
            IndexMap::new(),
        )
        .unwrap();
    let (_, theirs) = read(&export, "one", "theirs", "who.txt").await;
    let (_, own) = read(&export, "one", "own", "who.txt").await;
    assert!(theirs.as_str().unwrap().starts_with("box "), "{theirs}");
    assert!(own.as_str().unwrap().starts_with("plain "), "{own}");
    close(&export, &runtime).await;
}

/// A module attached to a world can't be passed an instance of it, which
/// would be made with a module of its own.
#[test]
fn test_an_attached_module_isnt_passed_what_its_attached_to() {
    let dir = scratch("attach-cycle");
    let importer = IMPORTER.replace("as=\"lib_*\"\n", "as=\"lib_*\" { passing own \"one\"; }\n");
    let importer = importer.replace("with lib fs\n", "with lib fs { passing own \"one\"; }\n");
    let module = MODULE.replace("instance own", "input own");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lib.kdl"), module).unwrap();
    let error = Config::parse(&importer, &dir.join("iv.kdl"))
        .and_then(|config| build(&config))
        .map(|image| image.hash())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("`with lib` is passed instance `one`, which would be made with one too"),
        "{error}"
    );
}
