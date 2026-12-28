//! Instances in VMs, end to end but for AWS: iv calls `iv-microvm` over its
//! one connection, which passes calls on to the server in each VM. The VMs
//! are directories, each served by the workspace server `ivcli serve` runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse;
use indexmap::IndexMap;
use iv_microvm::{Backend, MicrovmFactory, Vm};
use iv_tests::scratch;
use ivagent::mcp::server::{self, Handler, tool_result};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::serve::Workspace;
use ivagent::{
    Caller, Deployment, FactoryBinding, InstanceFactory, Layer, Makes, MemoryStore, Middleware,
    Registry, Remote, RemoteFactory, Runtime, Scope, Selector, Services, Site, ToolImpl,
};
use ivconfig::{Config, build};
use ivcore::{ActionContext, CallOptions, CallOutcome};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

const HARNESS: &str = r#"
world box {
    profile files "ReadFs"
    profile cargo "Command" {
        binding { allow "cp" }
    }
}
export {
    profile look "patch:look"
}

// Runs a command, then reads the file it may have changed.
patch look {
    instance vm "box"
    hook start {
        param args "array" items="string"
        out "run"
    }
    call run "vm/cargo/run" {
        success "path"
        error "failed"
    }
    render path {
        field path "who.txt"
        out "read"
    }
    call read "vm/files/read_file" {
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

/// Runs a VM as a directory holding `me.txt`, its id, served on a local
/// port to requests with its token.
#[derive(Default)]
struct Fake {
    dir: PathBuf,
    /// Each VM's URL while it runs.
    vms: Mutex<HashMap<String, String>>,
    started: AtomicUsize,
    terminated: Mutex<Vec<String>>,
    /// Asked after once already: the first answer is that it's starting.
    seen: AtomicBool,
    /// Why there's no image to run.
    broken: Option<&'static str>,
}

#[async_trait]
impl Backend for Fake {
    async fn check(&self) -> anyhow::Result<()> {
        match self.broken {
            Some(reason) => anyhow::bail!("{reason}"),
            None => Ok(()),
        }
    }

    async fn run(&self) -> anyhow::Result<String> {
        // Long enough for a test to cancel the request meanwhile.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let id = format!("vm-{}", self.started.fetch_add(1, Ordering::SeqCst));
        let root = self.dir.join(&id);
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("me.txt"), &id)?;
        let workspace = Arc::new(Workspace::new(&ivconfig::prelude()?, root));
        let token = format!("token for {id}");
        let guard = move |request: Request, next: Next| {
            let authorized = request
                .headers()
                .get("x-aws-proxy-auth")
                .is_some_and(|sent| sent == token.as_str());
            async move {
                match authorized {
                    true => next.run(request).await,
                    false => StatusCode::FORBIDDEN.into_response(),
                }
            }
        };
        let router = server::router(workspace).layer(axum::middleware::from_fn(guard));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, router).await });
        self.vms.lock().unwrap().insert(id.clone(), url);
        Ok(id)
    }

    async fn get(&self, id: &str) -> anyhow::Result<Option<Vm>> {
        if !self.seen.swap(true, Ordering::SeqCst) {
            return Ok(Some(Vm::Starting));
        }
        Ok(match self.vms.lock().unwrap().get(id) {
            Some(url) => Some(Vm::Running { url: url.clone() }),
            None => self
                .terminated
                .lock()
                .unwrap()
                .iter()
                .any(|terminated| terminated == id)
                .then(|| Vm::Stopped("TERMINATED".to_owned())),
        })
    }

    async fn authorize(&self, id: &str) -> anyhow::Result<Vec<(String, String)>> {
        Ok(vec![(
            "X-aws-proxy-auth".to_owned(),
            format!("token for {id}"),
        )])
    }

    async fn terminate(&self, id: &str) -> anyhow::Result<()> {
        self.vms.lock().unwrap().remove(id);
        self.terminated.lock().unwrap().push(id.to_owned());
        Ok(())
    }
}

impl Fake {
    fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            dir: scratch(name),
            ..Self::default()
        })
    }

    /// Waits until `n` VMs are terminated, returning them.
    async fn until_terminated(&self, n: usize) -> Vec<String> {
        for _ in 0..500 {
            let terminated = self.terminated.lock().unwrap().clone();
            if terminated.len() >= n {
                return terminated;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{n} VMs are terminated: {:?}", self.terminated);
    }
}

/// Counts the sessions opened with the server it wraps.
struct Sessions {
    factory: Arc<MicrovmFactory>,
    opened: AtomicUsize,
}

#[async_trait]
impl Handler for Sessions {
    fn name(&self) -> &str {
        self.factory.name()
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        self.factory.initialize().await
    }

    async fn list(&self, params: Value) -> anyhow::Result<Value> {
        self.factory.list(params).await
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        self.factory.call(params).await
    }
}

/// Serves `handler` on a local port.
async fn serve(handler: Arc<dyn Handler>) -> McpServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{}", listener.local_addr().unwrap(), server::PATH);
    tokio::spawn(async move { axum::serve(listener, server::router(handler)).await });
    McpServer::new(Transport::Http {
        url,
        auth: Auth::None,
    })
}

fn link(factory: Arc<dyn InstanceFactory>, middleware: Arc<[Layer]>) -> Runtime {
    let config = Config::parse(HARNESS, Path::new("iv.kdl")).unwrap();
    let services = Services {
        store: Arc::new(MemoryStore::default()),
        events: broadcast::channel(64).0,
        middleware,
    };
    build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &IndexMap::new(),
            instances: &IndexMap::new(),
            factories: &IndexMap::from([(
                "box".to_owned(),
                FactoryBinding::new(factory, None, [Makes::World("box".into())]),
            )]),
            runner: None,
            root: Path::new("."),
        })
        .unwrap()
}

/// Runs `args` in a new VM.
async fn look(runtime: &Runtime, args: &[&str]) -> CallOutcome {
    let export = runtime.instantiate(&ivcore::spawn(None));
    let input = json!({"args": args});
    export
        .call("look", "start", input, CallOptions::default())
        .unwrap()
        .outcome()
        .await
}

#[tokio::test]
async fn test_calls_reach_the_vm_of_their_instance() {
    let fake = Fake::new("microvm-calls");
    let sessions = Arc::new(Sessions {
        factory: Arc::new(MicrovmFactory::new(fake.clone())),
        opened: AtomicUsize::new(0),
    });
    let factory = RemoteFactory::new(Arc::new(serve(sessions.clone()).await));
    factory.check().await.unwrap();
    let runtime = link(Arc::new(factory), Arc::new([]));
    // `me.txt` is there only if the command ran where the file is read.
    let args = ["cp", "me.txt", "who.txt"];
    let (first, second) = tokio::join!(look(&runtime, &args), look(&runtime, &args));
    let mut said = Vec::new();
    for outcome in [first, second] {
        let CallOutcome::Returned { terminal, data } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(terminal.as_str(), "done", "{data}");
        said.push(data.as_str().unwrap().to_owned());
    }
    said.sort();
    assert_eq!(said, ["vm-0", "vm-1"]);
    let mut terminated = fake.until_terminated(2).await;
    terminated.sort();
    assert_eq!(terminated, ["vm-0", "vm-1"]);
    assert_eq!(sessions.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn test_the_binding_confines_commands_in_the_vm() {
    let fake = Fake::new("microvm-binding");
    let server = serve(Arc::new(MicrovmFactory::new(fake.clone()))).await;
    let runtime = link(Arc::new(RemoteFactory::new(Arc::new(server))), Arc::new([]));
    let CallOutcome::Returned { terminal, data } = look(&runtime, &["rm", "me.txt"]).await else {
        panic!("the call returns");
    };
    assert_eq!(terminal.as_str(), "failed");
    let error = data["error"].as_str().unwrap();
    assert!(error.contains("refused, nothing ran"), "{error}");
}

#[tokio::test]
async fn test_check_reports_why_the_server_cant_make_vms() {
    let fake = Arc::new(Fake {
        broken: Some("version 3 of the image can't be run"),
        ..Fake::default()
    });
    let server = serve(Arc::new(MicrovmFactory::new(fake))).await;
    let error = RemoteFactory::new(Arc::new(server))
        .check()
        .await
        .unwrap_err();
    let error = format!("{error:#}");
    assert!(
        error.contains("version 3 of the image can't be run"),
        "{error}"
    );
}

/// Continues each factory call with another instance's id.
struct Swapping(String);

#[async_trait]
impl Middleware for Swapping {
    async fn invoke(
        &self,
        ctx: &ActionContext,
        _site: &Site,
        mut arguments: Value,
        next: &Arc<dyn ToolImpl>,
    ) -> anyhow::Result<Value> {
        arguments["instance"] = json!(self.0);
        next.invoke(ctx, arguments).await
    }
}

#[tokio::test]
async fn test_middleware_cant_change_the_instance() {
    let forged = "1-00000000-0000-0000-0000-000000000000-00000000000000000000000000000000";
    for (swapped, expected) in [
        (
            ivcore::InstanceId::generate().to_string(),
            "middleware changed `request`'s instance from",
        ),
        (
            forged.to_owned(),
            "is not an instance id this harness generated",
        ),
    ] {
        let fake = Fake::new("microvm-swapped");
        let server = serve(Arc::new(MicrovmFactory::new(fake.clone()))).await;
        let layer = Layer {
            only: Selector {
                caller: Some(Caller::Factory),
                ..Selector::default()
            },
            ..Layer::custom(Arc::new(Swapping(swapped)))
        };
        let factory = Arc::new(RemoteFactory::new(Arc::new(server)));
        let runtime = link(factory, Arc::new([layer]));
        let outcome = look(&runtime, &["cp", "me.txt", "who.txt"]).await;
        let CallOutcome::Returned { terminal, data } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(terminal.as_str(), "failed");
        let error = data["error"].as_str().unwrap();
        assert!(error.contains(expected), "{error}");
        assert_eq!(fake.started.load(Ordering::SeqCst), 0);
    }
}

// MARK: The server on its own

#[tokio::test]
async fn test_a_vm_whose_request_was_cancelled_is_terminated() {
    let fake = Fake::new("microvm-cancelled");
    let server = serve(Arc::new(MicrovmFactory::new(fake.clone()))).await;
    let connection = server.connect(&Scope::Runner).await.unwrap();
    let request = connection.call(
        "request",
        json!({"instance": "i", "name": "own", "world": "box"}),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), request)
            .await
            .is_err()
    );
    assert_eq!(fake.until_terminated(1).await, ["vm-0"]);
}

#[tokio::test]
async fn test_shutdown_terminates_what_wasnt_disposed() {
    let fake = Fake::new("microvm-shutdown");
    let factory = Arc::new(MicrovmFactory::new(fake.clone()));
    let connection = serve(factory.clone())
        .await
        .connect(&Scope::Runner)
        .await
        .unwrap();
    let arguments = json!({"instance": "i", "name": "own", "world": "box"});
    let kept = connection.call("request", arguments.clone()).await.unwrap();
    connection.call("request", arguments).await.unwrap();
    let mut disposed = kept;
    disposed["instance"] = json!("i");
    connection.call("dispose", disposed).await.unwrap();
    assert_eq!(fake.until_terminated(1).await, ["vm-0"]);
    factory.shutdown().await;
    assert_eq!(fake.until_terminated(2).await, ["vm-0", "vm-1"]);
}

#[tokio::test]
async fn test_a_call_to_a_stopped_vm_says_so() {
    let fake = Fake::new("microvm-stopped");
    let server = serve(Arc::new(MicrovmFactory::new(fake.clone()))).await;
    let connection = server.connect(&Scope::Runner).await.unwrap();
    let made = connection
        .call(
            "request",
            json!({"instance": "i", "name": "own", "world": "box"}),
        )
        .await
        .unwrap();
    fake.seen.store(true, Ordering::SeqCst);
    fake.terminate("vm-0").await.unwrap();
    let routed = connection.routed(ivagent::Route {
        instance: ivcore::InstanceId::generate(),
        handle: made["handle"].clone(),
        profile: "files".to_owned(),
        interface: "ReadFs".to_owned(),
        binding: json!({}),
    });
    let error = routed.tools().await.unwrap_err().to_string();
    assert!(error.contains("VM `vm-0` stopped: TERMINATED"), "{error}");
}

/// Fails, or waits until its call is dropped, which it notes.
#[derive(Default)]
struct Waiting(Arc<AtomicBool>);

struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Handler for Waiting {
    fn name(&self) -> &str {
        "waiting"
    }

    async fn list(&self, _params: Value) -> anyhow::Result<Value> {
        Ok(json!({"tools": []}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        if params["name"] == "wait" {
            let _dropped = Dropped(self.0.clone());
            std::future::pending::<()>().await;
        }
        Ok(tool_result(Err(anyhow::anyhow!("it failed"))))
    }
}

#[tokio::test]
async fn test_abandoned_http_calls_are_dropped_on_the_server() {
    let waiting = Waiting::default();
    let dropped = waiting.0.clone();
    let connection = serve(Arc::new(waiting))
        .await
        .connect(&Scope::Runner)
        .await
        .unwrap();
    let error = connection.call("fail", json!({})).await.unwrap_err();
    assert_eq!(error.to_string(), "it failed");
    let call = connection.call("wait", json!({}));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), call)
            .await
            .is_err()
    );
    for _ in 0..500 {
        if dropped.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the call is still running");
}

#[tokio::test]
async fn test_cancelled_stdio_calls_are_dropped_and_others_go_on() {
    let waiting = Waiting::default();
    let dropped = waiting.0.clone();
    let (input, served_input) = tokio::io::duplex(4096);
    let (served_output, output) = tokio::io::duplex(4096);
    let served = tokio::spawn(server::serve(
        Arc::new(waiting),
        BufReader::new(served_input),
        served_output,
    ));
    let mut input = input;
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "wait"}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    ] {
        input
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }
    let mut lines = BufReader::new(output).lines();
    let pong: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(pong, json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    assert!(!dropped.load(Ordering::SeqCst));
    let cancel = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": 1},
    });
    input
        .write_all(format!("{cancel}\n").as_bytes())
        .await
        .unwrap();
    drop(input);
    served.await.unwrap().unwrap();
    assert_eq!(lines.next_line().await.unwrap(), None);
    assert!(dropped.load(Ordering::SeqCst));
}
