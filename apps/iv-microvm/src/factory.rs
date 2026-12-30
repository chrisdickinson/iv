//! The MCP server: `request`, `ready` and `dispose`, and the instances' own
//! tools.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as SyncMutex, MutexGuard};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use async_trait::async_trait;
use ivagent::mcp::server::{self, Handler, meta, tool_result};
use ivagent::mcp::{
    Auth, Client, Headers, INSTANCE_CALL_TIMEOUT, LIST_TIMEOUT, McpServer, RpcError, Transport,
};
use ivagent::{Route, Scope};
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinSet;

use crate::{Backend, Vm};

/// How long a VM may take to boot and answer. It's under iv's limit on a
/// call, so this error is the one reported.
const BOOT: Duration = Duration::from_secs(240);
/// How often a booting VM is asked after.
const POLL: Duration = Duration::from_millis(500);
/// How long headers from [`Backend::authorize`] are used for.
pub(crate) const TOKEN_USE: Duration = Duration::from_secs(45 * 60);

/// Makes a VM of `backend` for each instance.
pub struct MicrovmFactory {
    backend: Arc<dyn Backend>,
    /// Connections into VMs, by VM id.
    links: SyncMutex<HashMap<String, Arc<Link>>>,
    /// The VMs started here and not yet disposed.
    live: Arc<SyncMutex<HashSet<String>>>,
    /// The starts in flight, which outlive a cancelled `request`: a VM
    /// nobody was told of would run until its lifetime ends.
    starts: Mutex<JoinSet<()>>,
}

/// A connection to the MCP server in a VM.
struct Link {
    token: Arc<Token>,
    client: Mutex<Option<Arc<Client>>>,
}

/// Authorizes requests to a VM.
struct Token {
    backend: Arc<dyn Backend>,
    vm: String,
    issued: Mutex<Option<Issued>>,
}

/// The headers last issued for a VM.
struct Issued {
    /// Wall-clock time, since a laptop's monotonic clock may stop while it
    /// sleeps and the token's doesn't.
    at: SystemTime,
    headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("vm", &self.vm)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Headers for Token {
    async fn headers(&self) -> anyhow::Result<Vec<(String, String)>> {
        let mut issued = self.issued.lock().await;
        if let Some(Issued { at, headers }) = issued.as_ref()
            && at.elapsed().is_ok_and(|age| age < TOKEN_USE)
        {
            return Ok(headers.clone());
        }
        let headers = self
            .backend
            .authorize(&self.vm)
            .await
            .with_context(|| format!("authorizing requests to VM `{}`", self.vm))?;
        *issued = Some(Issued {
            at: SystemTime::now(),
            headers: headers.clone(),
        });
        Ok(headers)
    }
}

fn lock<T>(mutex: &SyncMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// Returns the VM a handle names. It's `None` for an instance whose
/// `request` never finished.
fn vm_of(handle: Option<&Value>) -> Option<&str> {
    handle?.get("vm")?.as_str()
}

impl MicrovmFactory {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self {
            backend,
            links: SyncMutex::default(),
            live: Arc::default(),
            starts: Mutex::default(),
        }
    }

    /// Ends every VM started here that wasn't disposed, for when the
    /// harness that asked for them is gone.
    pub async fn shutdown(&self) {
        let mut starts = self.starts.lock().await;
        while starts.join_next().await.is_some() {}
        let live = std::mem::take(&mut *lock(&self.live));
        let ends = live.iter().map(|vm| async move {
            match self.backend.terminate(vm).await {
                Ok(()) => tracing::info!(%vm, "ended a VM its harness left"),
                Err(error) => tracing::error!(%vm, "couldn't end a VM: {error:#}"),
            }
        });
        futures::future::join_all(ends).await;
    }

    async fn request(&self, instance: &str, name: &str) -> anyhow::Result<Value> {
        let (sender, started) = oneshot::channel();
        let (backend, live) = (self.backend.clone(), self.live.clone());
        let mut starts = self.starts.lock().await;
        while starts.try_join_next().is_some() {}
        starts.spawn(async move {
            let result = backend.run().await;
            let vm = result.as_ref().ok().cloned();
            if let Some(vm) = &vm {
                lock(&live).insert(vm.clone());
            }
            // Refused if the request was cancelled meanwhile.
            if sender.send(result).is_err()
                && let Some(vm) = vm
            {
                match backend.terminate(&vm).await {
                    Ok(()) => drop(lock(&live).remove(&vm)),
                    Err(error) => tracing::error!(%vm, "couldn't end a VM: {error:#}"),
                }
            }
        });
        drop(starts);
        let vm = started.await.context("starting a VM")??;
        tracing::info!(%instance, %name, %vm, "started a VM");
        Ok(json!({"handle": {"vm": vm}}))
    }

    /// Waits until the VM runs and the server in it answers.
    async fn ready(&self, vm: &str) -> anyhow::Result<Value> {
        let mut waiting_for = "it to start".to_owned();
        let answers = async {
            loop {
                match self.backend.get(vm).await? {
                    Some(Vm::Running { url }) => match self.connect(vm, &url).await {
                        Ok(_) => return Ok(()),
                        Err(error) => waiting_for = format!("its server to answer: {error:#}"),
                    },
                    Some(Vm::Starting) => {}
                    Some(Vm::Stopped(reason)) => anyhow::bail!("VM `{vm}` stopped: {reason}"),
                    None => anyhow::bail!("VM `{vm}` is gone"),
                }
                tokio::time::sleep(POLL).await;
            }
        };
        match tokio::time::timeout(BOOT, answers).await {
            Ok(result) => result?,
            Err(_) => anyhow::bail!(
                "VM `{vm}` wasn't ready within {}s, waiting for {waiting_for}",
                BOOT.as_secs()
            ),
        }
        Ok(json!({}))
    }

    async fn dispose(&self, vm: Option<&str>) -> anyhow::Result<Value> {
        if let Some(vm) = vm {
            lock(&self.links).remove(vm);
            self.backend.terminate(vm).await?;
            lock(&self.live).remove(vm);
            tracing::info!(%vm, "ended a VM");
        }
        Ok(json!({}))
    }

    fn link(&self, vm: &str) -> Arc<Link> {
        lock(&self.links)
            .entry(vm.to_owned())
            .or_insert_with(|| {
                Arc::new(Link {
                    token: Arc::new(Token {
                        backend: self.backend.clone(),
                        vm: vm.to_owned(),
                        issued: Mutex::default(),
                    }),
                    client: Mutex::default(),
                })
            })
            .clone()
    }

    /// Returns a session with the server in `vm`, at `url`.
    async fn connect(&self, vm: &str, url: &str) -> anyhow::Result<Arc<Client>> {
        let link = self.link(vm);
        let mut held = link.client.lock().await;
        if let Some(client) = held.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        let server = McpServer::new(Transport::Http {
            url: format!("{}{}", url.trim_end_matches('/'), server::PATH),
            auth: Auth::None,
        })
        .with_headers(link.token.clone());
        let client = Arc::new(server.open(&Scope::Runner).await?);
        *held = Some(client.clone());
        Ok(client)
    }

    /// Returns the open session with `vm`, or opens one.
    async fn client(&self, vm: &str) -> anyhow::Result<Arc<Client>> {
        let open = self.link(vm).client.lock().await.clone();
        if let Some(client) = open.filter(|client| !client.is_closed()) {
            return Ok(client);
        }
        match self.backend.get(vm).await? {
            Some(Vm::Running { url }) => self.connect(vm, &url).await,
            Some(Vm::Starting) => anyhow::bail!("VM `{vm}` is still starting"),
            Some(Vm::Stopped(reason)) => anyhow::bail!("VM `{vm}` stopped: {reason}"),
            None => anyhow::bail!("VM `{vm}` is gone"),
        }
    }

    /// Makes a request of the instance it's for, or returns `None` if it's
    /// for the factory itself.
    async fn forward(
        &self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Option<anyhow::Result<Value>> {
        let mut meta = meta(params);
        if !meta.contains_key(Route::INSTANCE) {
            return None;
        }
        // It's between the harness and here.
        let handle = meta.remove(Route::HANDLE);
        let mut params = params.clone();
        params["_meta"] = Value::Object(meta);
        Some(
            async {
                let vm = vm_of(handle.as_ref()).context("the instance's handle names no VM")?;
                let result = self
                    .client(vm)
                    .await?
                    .request(method, params, timeout)
                    .await;
                match result {
                    Err(error) if !error.is::<RpcError>() => {
                        // The request didn't get an answer; the VM's state says
                        // more than the connection's.
                        match self.backend.get(vm).await {
                            Ok(Some(Vm::Stopped(reason))) => {
                                Err(error.context(format!("VM `{vm}` stopped: {reason}")))
                            }
                            Ok(None) => Err(error.context(format!("VM `{vm}` is gone"))),
                            _ => Err(error),
                        }
                    }
                    result => result,
                }
            }
            .await,
        )
    }

    async fn invoke(&self, params: &Value) -> anyhow::Result<Value> {
        let arguments = &params["arguments"];
        let instance = arguments["instance"]
            .as_str()
            .context("`instance` must be a string")?;
        let vm = vm_of(arguments.get("handle"));
        match params["name"].as_str().unwrap_or_default() {
            "request" => {
                let name = arguments["name"].as_str().unwrap_or_default();
                self.request(instance, name).await
            }
            "ready" => self.ready(vm.context("the handle names no VM")?).await,
            "dispose" => self.dispose(vm).await,
            name => anyhow::bail!("there's no tool `{name}`"),
        }
    }
}

#[async_trait]
impl Handler for MicrovmFactory {
    fn name(&self) -> &str {
        "iv-microvm"
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        self.backend.check().await
    }

    async fn list(&self, params: Value) -> anyhow::Result<Value> {
        if let Some(result) = self.forward("tools/list", &params, LIST_TIMEOUT).await {
            return result;
        }
        let instance = json!({"type": "string"});
        let made = json!({
            "type": "object",
            "properties": {"instance": instance, "handle": {}},
            "required": ["instance", "handle"],
        });
        Ok(json!({"tools": [
            {
                "name": "request",
                "description": "Starts a MicroVM for an instance.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "instance": instance,
                        "name": {"type": "string"},
                        "world": {"type": "string"},
                    },
                    "required": ["instance", "name", "world"],
                },
                "outputSchema": {
                    "type": "object",
                    "properties": {"handle": {}},
                    "required": ["handle"],
                },
            },
            {
                "name": "ready",
                "description": "Waits until the instance's MicroVM answers.",
                "inputSchema": made,
                "outputSchema": {"type": "object"},
            },
            {
                "name": "dispose",
                "description": "Terminates the instance's MicroVM.",
                "inputSchema": made,
                "outputSchema": {"type": "object"},
            },
        ]}))
    }

    async fn call(&self, params: Value) -> anyhow::Result<Value> {
        match self
            .forward("tools/call", &params, INSTANCE_CALL_TIMEOUT)
            .await
        {
            Some(result) => result,
            None => Ok(tool_result(self.invoke(&params).await)),
        }
    }
}
