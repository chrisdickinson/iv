//! Shared fixtures for the workspace's integration tests.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivagent::mcp::server::{self, Handler};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::serve::Workspace;
use ivagent::{ExportInstance, FactoryBinding, Makes, RemoteFactory, Runtime};
use ivcore::{HarnessHandle, Principal, Schema};
use ivllm::{FinishReason, Message, Provider, ProviderError, Request, Response, ToolChoice, Usage};
use tokio::net::{TcpListener, TcpStream};

pub mod login;
pub mod mcp;

/// Returns an empty directory named for `name`, unique to this process.
#[track_caller]
pub fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("iv-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Returns a factory making everything, whose instances are all the directory
/// `root` of this machine, as `ivsrv tools --root <root>` serves it.
#[track_caller]
pub fn host(root: impl Into<PathBuf>) -> IndexMap<String, FactoryBinding> {
    let workspace = Workspace::new(&ivconfig::prelude().unwrap(), root.into()).unwrap();
    let factory = RemoteFactory::new(Arc::new(serve(Arc::new(workspace))));
    let binding = FactoryBinding::new(Arc::new(factory), None, [Makes::Everything]);
    IndexMap::from([("host".to_owned(), binding)])
}

/// Instantiates `runtime`'s exported world, passing it a new instance for each
/// of its inputs.
#[track_caller]
pub fn instantiate(runtime: &Runtime, harness: &HarnessHandle) -> Arc<ExportInstance> {
    let owner = Principal::local();
    runtime.instantiate_minting(harness, owner).unwrap()
}

/// Serves `handler` on a local port, for as long as the test's runtime runs.
#[track_caller]
pub fn serve(handler: Arc<dyn Handler>) -> McpServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let url = format!("http://{}{}", listener.local_addr().unwrap(), server::PATH);
    tokio::spawn(async move { axum::serve(listener, server::router(handler)).await });
    McpServer::new(Transport::Http {
        url,
        auth: Auth::None,
    })
}

/// Passes connections on to `to`, until it's aborted: then both ends see them
/// fail, and nobody can connect. Returns where it listens.
pub async fn relay(to: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relaying = tokio::spawn(async move {
        let mut relays = tokio::task::JoinSet::new();
        loop {
            let (mut near, _) = listener.accept().await.unwrap();
            relays.spawn(async move {
                let mut far = TcpStream::connect(to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            });
        }
    });
    (address, relaying)
}

/// What a [`ScriptedProvider`] received in one request.
#[derive(Clone, Debug)]
pub struct Seen {
    pub messages: Vec<Message>,
    pub tools: Vec<String>,
    pub tool_choice: ToolChoice,
    pub format: Option<Schema>,
}

/// A provider that answers with a fixed sequence of assistant messages and
/// records each request.
#[derive(Debug, Default)]
pub struct ScriptedProvider {
    replies: Mutex<VecDeque<Response>>,
    seen: Mutex<Vec<Seen>>,
}

impl ScriptedProvider {
    /// Returns a provider that answers with `replies`, finishing each with
    /// `ToolCalls` if it calls tools and `Stop` otherwise.
    pub fn new(replies: impl IntoIterator<Item = Message>) -> Self {
        Self::responses(replies.into_iter().map(|message| {
            let finish = if message.tool_calls().is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            };
            Response {
                message,
                finish,
                usage: Usage::default(),
            }
        }))
    }

    /// Returns a provider that answers with `responses` as given.
    pub fn responses(responses: impl IntoIterator<Item = Response>) -> Self {
        Self {
            replies: Mutex::new(responses.into_iter().collect()),
            seen: Mutex::default(),
        }
    }

    #[track_caller]
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock is never poisoned").clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    fn model(&self) -> &str {
        "script"
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        self.seen
            .lock()
            .expect("lock is never poisoned")
            .push(Seen {
                messages: request.messages.to_vec(),
                tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
                tool_choice: request.tool_choice,
                format: request.format.cloned(),
            });
        self.replies
            .lock()
            .expect("lock is never poisoned")
            .pop_front()
            .ok_or_else(|| ProviderError::Decode("the script is exhausted".to_owned()))
    }
}
