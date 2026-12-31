//! Shared fixtures for the workspace's integration tests.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivagent::mcp::server::{self, Handler};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::serve::Workspace;
use ivagent::server::protocol::{CallInfo, InstanceRef};
use ivagent::server::{KeptInstance, Left, WorkStore};
use ivagent::{ExportInstance, FactoryBinding, Makes, RemoteFactory, Runtime};
use ivcore::{
    CallOutcome, HarnessHandle, InstanceId, Principal, RecordId, Schema, StoredRecord, TreeChange,
    TreeStore,
};
use ivllm::{FinishReason, Message, Provider, ProviderError, Request, Response, ToolChoice, Usage};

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

/// Keeps the Activation Tree and detached instances in memory, for one harness
/// after another.
#[derive(Debug, Default)]
pub struct Kept {
    pub records: Mutex<IndexMap<RecordId, StoredRecord>>,
    pub instances: Mutex<Vec<Left>>,
}

#[async_trait]
impl TreeStore for Kept {
    async fn apply(&self, changes: &[TreeChange]) -> anyhow::Result<()> {
        let mut records = self.records.lock().unwrap();
        for change in changes {
            match change {
                TreeChange::Insert(record) => {
                    records.insert(record.id, record.clone());
                }
                TreeChange::State { id, state } => records[id].state = *state,
                TreeChange::Remove { id, .. } => {
                    records.shift_remove(id);
                }
                TreeChange::Resume { id } => assert!(records.contains_key(id)),
            }
        }
        Ok(())
    }
}

impl Kept {
    /// Returns the records of the call `root`.
    pub fn tree(&self, root: RecordId) -> Vec<StoredRecord> {
        let records = self.records.lock().unwrap();
        let within = |record: &&StoredRecord| {
            let mut top = *record;
            while let Some(parent) = top.parent.and_then(|parent| records.get(&parent)) {
                top = parent;
            }
            top.id == root
        };
        records.values().filter(within).cloned().collect()
    }

    fn on<T>(&self, instance: &InstanceRef, act: impl FnOnce(&mut Left) -> T) -> Option<T> {
        let mut instances = self.instances.lock().unwrap();
        let mut kept = instances.iter_mut();
        kept.find(|left| left.instance.instance == *instance)
            .map(act)
    }
}

#[async_trait]
impl WorkStore for Kept {
    async fn keep_instance(&self, instance: &KeptInstance) -> anyhow::Result<()> {
        self.instances.lock().unwrap().push(Left {
            instance: instance.clone(),
            calls: Vec::new(),
            made: Vec::new(),
        });
        Ok(())
    }

    async fn forget_instance(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        let mut instances = self.instances.lock().unwrap();
        instances.retain(|left| left.instance.instance != *instance);
        Ok(())
    }

    async fn keep_call(&self, instance: &InstanceRef, call: &CallInfo) -> anyhow::Result<()> {
        self.on(instance, |left| left.calls.push((call.clone(), Vec::new())));
        Ok(())
    }

    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        let mut instances = self.instances.lock().unwrap();
        let mut calls = instances.iter_mut().flat_map(|left| &mut left.calls);
        if let Some((call, _)) = calls.find(|(call, _)| call.root == root) {
            call.outcome = Some(outcome.clone());
        }
        Ok(())
    }

    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        let gone = self.tree(root);
        let gone: Vec<_> = gone.iter().map(|record| record.id).collect();
        self.records
            .lock()
            .unwrap()
            .retain(|id, _| !gone.contains(id));
        self.end_call(root, outcome).await
    }

    async fn keep_made(
        &self,
        instance: &InstanceRef,
        _made: InstanceId,
        name: &str,
    ) -> anyhow::Result<()> {
        self.on(instance, |left| left.made.push(name.to_owned()));
        Ok(())
    }

    async fn forget_made(&self, _made: InstanceId) -> anyhow::Result<()> {
        panic!("a suspended instance's are left for the next harness to hear of")
    }

    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        self.on(instance, |left| left.made.clear());
        Ok(())
    }

    async fn left(&self) -> anyhow::Result<Vec<Left>> {
        let mut left = self.instances.lock().unwrap().clone();
        for (call, records) in left.iter_mut().flat_map(|left| &mut left.calls) {
            *records = self.tree(call.root);
        }
        Ok(left)
    }
}
