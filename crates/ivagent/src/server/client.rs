//! A client's end of a harness.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use indexmap::IndexMap;
use ivcore::RecordId;
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::address::Side;
use crate::mcp::RpcError;
use crate::mcp::stateless::{Channel, Message, Messages, Stateless};

use super::controls::RUNNER;
use super::exports::tool_name;
use super::protocol::{
    AttachInstance, Attached, CancelCall, CreateInstance, Describe, FollowLoan, INSTANCE_EVENT,
    InstanceRef, LOAN_EVENT, LendInstance, Lifetime, LoanNotice, LoanSecret, Made, MakeInstance,
    Method, Notice, ResumeInstance, Snapshot, StartCall, Subscribe, VERSION, Welcome, meta,
};
use super::tasks::TaskId;

/// How long the harness may be silent before it's taken to be gone, until it
/// says how often it will be heard from.
const SILENCE: Duration = Duration::from_secs(45);

/// Where notices go, until the harness hangs up.
type Notify = Arc<Mutex<Option<mpsc::UnboundedSender<Notice>>>>;

/// A harness, as a client uses it. Instances that last as long as the
/// connection are let go of once every clone of it is dropped.
#[derive(Clone)]
pub struct Client(Arc<Connected>);

struct Connected {
    /// Where the image's exports are.
    exports: Stateless,
    /// Where everything else is.
    control: Stateless,
    welcome: Welcome,
    notify: Notify,
    /// Whether the harness only stopped telling, as it does once the token it
    /// was asked with has expired.
    lapsed: Arc<AtomicBool>,
    /// Reads what happens in each instance the client is attached to.
    attached: Mutex<JoinSet<()>>,
}

/// Notices of the instances a client is attached to, until the harness hangs
/// up. It's unbounded, so a client may wait for an answer without reading it.
pub type Notices = mpsc::UnboundedReceiver<Notice>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Something a client asks of a harness.
pub trait Ask: Send {
    type Reply: Send;

    /// Asks it, and returns the harness's reply.
    fn ask(self, client: &Client) -> impl Future<Output = anyhow::Result<Self::Reply>> + Send;
}

impl Client {
    /// Connects to the harness at the other end of `exports` and `control`, as
    /// `name`.
    pub(super) async fn connect(
        exports: impl Channel + 'static,
        control: impl Channel + 'static,
        name: &str,
    ) -> anyhow::Result<(Self, Notices)> {
        let control = Stateless::new(control, name);
        let welcome = tool(&control, Describe {}).await?;
        anyhow::ensure!(
            welcome.version == VERSION,
            "the harness speaks version {} of its protocol, and this client {VERSION}",
            welcome.version
        );
        let (notify, notices) = mpsc::unbounded_channel();
        let client = Self(Arc::new(Connected {
            exports: Stateless::new(exports, name),
            control,
            welcome,
            notify: Arc::new(Mutex::new(Some(notify))),
            lapsed: Arc::default(),
            attached: Mutex::default(),
        }));
        Ok((client, notices))
    }

    /// Who the harness takes the client for, and what it can call.
    pub fn welcome(&self) -> &Welcome {
        &self.0.welcome
    }

    /// Whether the harness is still there, as far as is known.
    pub fn is_connected(&self) -> bool {
        lock(&self.0.notify).is_some()
    }

    /// Whether it's disconnected only because its login was due to be renewed,
    /// which connecting again does.
    pub fn lapsed(&self) -> bool {
        self.0.lapsed.load(Ordering::SeqCst)
    }

    /// Asks something of the harness, and returns its reply. If it refuses,
    /// that's an [`RpcError`].
    pub async fn request<A: Ask>(&self, ask: A) -> anyhow::Result<A::Reply> {
        ask.ask(self).await
    }

    async fn subscribe(
        &self,
        event: &str,
        arguments: impl Serialize,
    ) -> anyhow::Result<Subscription> {
        let params = json!({"name": event, "arguments": arguments});
        Ok(Subscription {
            messages: self.0.control.open("events/stream", params).await?,
            silence: SILENCE,
        })
    }

    /// Attaches to an instance, which is held if it lasts as long as a
    /// connection and it's to `hold` it.
    async fn attach(&self, instance: InstanceRef, hold: bool) -> anyhow::Result<Attached> {
        let arguments = Subscribe { instance, hold };
        let mut events = self.subscribe(INSTANCE_EVENT, arguments).await?;
        let first = events.next().await?;
        let first = first.context("the harness hung up instead of attaching")?;
        let Snapshot::Attached(attached) = serde_json::from_value(first)?;
        let (notify, lapsed) = (self.0.notify.clone(), self.0.lapsed.clone());
        let mut attached_to = lock(&self.0.attached);
        while attached_to.try_join_next().is_some() {}
        attached_to.spawn(async move {
            if let Err(error) = events.tell(&notify).await {
                tracing::debug!("the harness disconnected: {error:#}");
                // Only the first says why: the rest end because of it.
                if lock(&notify).is_some() {
                    lapsed.store(error.is::<Lapsed>(), Ordering::SeqCst);
                }
                // The others will find that it's gone too.
                lock(&notify).take();
            }
        });
        Ok(attached)
    }
}

/// Calls a control tool.
async fn tool<M: Method>(control: &Stateless, arguments: M) -> anyhow::Result<M::Reply> {
    let params = json!({"name": M::NAME, "arguments": arguments});
    let mut result = control.request("tools/call", params).await?;
    let reply = result["structuredContent"]["reply"].take();
    serde_json::from_value(reply).with_context(|| format!("reading the reply to `{}`", M::NAME))
}

/// The harness stopped telling of an instance that's still there.
#[derive(Debug, Error)]
#[error("the login it was listening with has expired")]
struct Lapsed;

/// Events of one type.
struct Subscription {
    messages: Messages,
    silence: Duration,
}

impl Subscription {
    /// Returns what the next event says, or `None` if the harness is done. Fails
    /// if it's gone.
    async fn next(&mut self) -> anyhow::Result<Option<Value>> {
        loop {
            let message = tokio::time::timeout(self.silence, self.messages.next());
            let message = message.await.context("it's been silent for too long")??;
            let (method, mut params) = match message.context("the connection ended")? {
                Message::Notification { method, params } => (method, params),
                Message::Response(response) => return response.map(|_| None).map_err(Into::into),
            };
            match method.as_str() {
                "notifications/events/active" => {
                    if let Some(heartbeat) = params["heartbeatMs"].as_u64() {
                        self.silence = Duration::from_millis(heartbeat.saturating_mul(3));
                    }
                }
                "notifications/events/event" => return Ok(Some(params["data"].take())),
                "notifications/events/terminated" => {
                    return Err(RpcError::from(&params["error"]).into());
                }
                _ => {}
            }
        }
    }

    /// Passes on notices until the instance closes. Fails if the harness is gone
    /// first.
    async fn tell(mut self, notify: &Notify) -> anyhow::Result<()> {
        loop {
            let data = self.next().await?;
            let data = data.ok_or(Lapsed)?;
            let notice: Notice = match serde_json::from_value(data) {
                Ok(notice) => notice,
                Err(error) => {
                    tracing::warn!(%error, "ignoring a notice");
                    continue;
                }
            };
            let last = matches!(notice, Notice::Closed { .. });
            if let Some(notify) = &*lock(notify) {
                // The client may only be making requests.
                let _ = notify.send(notice);
            }
            if last {
                return Ok(());
            }
        }
    }
}

/// What a lender is told, until the harness hangs up.
pub struct LoanNotices(Subscription);

impl LoanNotices {
    /// Returns what it's told next. Fails once it can only be told more over
    /// another subscription.
    pub async fn next(&mut self) -> anyhow::Result<LoanNotice> {
        let data = self.0.next().await?.ok_or(Lapsed)?;
        serde_json::from_value(data).context("reading what a lender is told")
    }
}

// MARK: Requests

impl<M: Method> Ask for M {
    type Reply = M::Reply;

    async fn ask(self, client: &Client) -> anyhow::Result<M::Reply> {
        tool(&client.0.control, self).await
    }
}

impl Ask for CreateInstance {
    type Reply = Attached;

    async fn ask(self, client: &Client) -> anyhow::Result<Attached> {
        let Self { lifetime } = self;
        let lends = IndexMap::new();
        let (attached, _) = client.request(LendInstance { lifetime, lends }).await?;
        Ok(attached)
    }
}

impl Ask for LendInstance {
    /// The instance, and the secret to lend each input with.
    type Reply = (Attached, IndexMap<String, LoanSecret>);

    async fn ask(self, client: &Client) -> anyhow::Result<Self::Reply> {
        let Self { lifetime, lends } = self;
        let Made { info, secrets } = client.request(MakeInstance { lifetime, lends }).await?;
        let hold = lifetime == Lifetime::Connection;
        let attached = client.attach(info.instance, hold).await?;
        Ok((attached, secrets))
    }
}

impl Ask for FollowLoan {
    type Reply = LoanNotices;

    async fn ask(self, client: &Client) -> anyhow::Result<LoanNotices> {
        let mut notices = LoanNotices(client.subscribe(LOAN_EVENT, self).await?);
        match notices.next().await? {
            LoanNotice::Lending {} => Ok(notices),
            _ => anyhow::bail!("the harness didn't begin as it should"),
        }
    }
}

impl Ask for AttachInstance {
    type Reply = Attached;

    async fn ask(self, client: &Client) -> anyhow::Result<Attached> {
        client.attach(self.instance, false).await
    }
}

impl Ask for ResumeInstance {
    type Reply = Attached;

    async fn ask(self, client: &Client) -> anyhow::Result<Attached> {
        client.attach(self.instance, true).await
    }
}

impl Ask for StartCall {
    type Reply = RecordId;

    async fn ask(self, client: &Client) -> anyhow::Result<RecordId> {
        let Self {
            instance,
            side,
            profile,
            hook,
            input,
            session,
            caller,
        } = self;
        let Connected {
            exports,
            control,
            welcome,
            ..
        } = &*client.0;
        // One it doesn't have is for the harness to refuse.
        let patch = welcome.profiles(side).get(&profile);
        let name = patch.map_or_else(|| profile.clone(), |p| tool_name(&profile, p, &hook));
        let (server, name) = match side {
            Side::Image => (exports, name),
            Side::Runner => (control, format!("{RUNNER}{name}")),
        };
        let mut said = json!({meta::INSTANCE: instance, meta::SESSION: session});
        if let Some(caller) = caller {
            said[meta::CALLER] = json!(caller);
        }
        let params = json!({"name": name, "arguments": input, "_meta": said});
        let result = server.request("tools/call", params).await?;
        if let Some(task) = result["taskId"].as_str() {
            return Ok(task.parse::<TaskId>()?.root);
        }
        let why = result["content"][0]["text"].as_str();
        let why = why.unwrap_or("the harness didn't start the call");
        Err(RpcError::new(-32602, why).into())
    }
}

impl Ask for CancelCall {
    type Reply = ();

    async fn ask(self, client: &Client) -> anyhow::Result<()> {
        let Self { instance, root } = self;
        let id = TaskId { instance, root };
        let params = json!({"taskId": id.to_string()});
        client.0.control.request("tasks/cancel", params).await?;
        Ok(())
    }
}
