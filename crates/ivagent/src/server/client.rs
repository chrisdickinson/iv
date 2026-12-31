//! A client's end of a harness.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Context;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::mcp::RpcError;

use super::Link;
use super::protocol::{Hello, Method, Notice, VERSION, Welcome};

type Response = Result<Value, RpcError>;

/// The requests waiting for an answer, by id; `None` once the harness hung
/// up.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Response>>>>>;

/// A connection to a harness. The harness closes what lasts as long as the
/// connection once every clone of it is dropped.
#[derive(Clone)]
pub struct Client {
    sender: mpsc::Sender<Value>,
    pending: Pending,
    next: Arc<AtomicU64>,
    welcome: Arc<Welcome>,
}

/// Notices of the instances a client is attached to, until the harness hangs
/// up. It's unbounded, so a client may wait for an answer without reading it.
pub type Notices = mpsc::UnboundedReceiver<Notice>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Client {
    /// Greets the harness at the other end of `link` as `name`.
    pub async fn connect(link: Link, name: &str) -> anyhow::Result<(Self, Notices)> {
        let Link {
            sender,
            mut receiver,
            ..
        } = link;
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (notify, notices) = mpsc::unbounded_channel();
        let answered = pending.clone();
        tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                receive(message, &answered, &notify);
            }
            // Fails what's waiting.
            lock(&answered).take();
        });
        let next = Arc::new(AtomicU64::new(1));
        let hello = Hello {
            version: VERSION,
            client: name.to_owned(),
        };
        let welcome = request(&sender, &pending, &next, hello).await?;
        let client = Self {
            sender,
            pending,
            next,
            welcome: Arc::new(welcome),
        };
        Ok((client, notices))
    }

    /// Who the harness takes the client for, and what it can call.
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Whether the harness is still there, as far as is known.
    pub fn is_connected(&self) -> bool {
        lock(&self.pending).is_some()
    }

    /// Makes a request and returns the harness's reply.
    pub async fn request<M: Method>(&self, params: M) -> anyhow::Result<M::Reply> {
        request(&self.sender, &self.pending, &self.next, params).await
    }
}

async fn request<M: Method>(
    sender: &mpsc::Sender<Value>,
    pending: &Pending,
    next: &AtomicU64,
    params: M,
) -> anyhow::Result<M::Reply> {
    const GONE: &str = "the harness disconnected";
    let id = next.fetch_add(1, Ordering::Relaxed);
    let (answer, answered) = oneshot::channel();
    lock(pending).as_mut().context(GONE)?.insert(id, answer);
    let message = json!({"jsonrpc": "2.0", "id": id, "method": M::NAME, "params": params});
    sender.send(message).await.ok().context(GONE)?;
    let reply = answered.await.ok().context(GONE)??;
    serde_json::from_value(reply).with_context(|| format!("reading the reply to `{}`", M::NAME))
}

/// Passes a message on to whoever waits for it.
fn receive(mut message: Value, pending: &Pending, notify: &mpsc::UnboundedSender<Notice>) {
    if message.get("method").is_some() {
        match serde_json::from_value(message) {
            // The client may only be making requests.
            Ok(notice) => drop(notify.send(notice)),
            Err(error) => tracing::warn!(%error, "ignoring a notice"),
        }
        return;
    }
    let waiting = message.get("id").and_then(Value::as_u64).and_then(|id| {
        let mut pending = lock(pending);
        pending.as_mut()?.remove(&id)
    });
    let Some(waiting) = waiting else {
        return;
    };
    let response = match message.get("error") {
        Some(error) => Err(RpcError {
            code: error["code"].as_i64().unwrap_or(-32603),
            message: error["message"].as_str().unwrap_or("it failed").to_owned(),
        }),
        None => Ok(message
            .get_mut("result")
            .map(Value::take)
            .unwrap_or_default()),
    };
    // Whoever asked may have stopped waiting.
    let _ = waiting.send(response);
}
