//! A client's end of what it lends: makes another harness's calls in its own.
//!
//! It follows each loan for as long as it lasts, over whichever connection it
//! has to the other harness. A call goes on while there's none: it's answered by
//! its id, over the next.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use indexmap::IndexMap;
use ivcore::{CallOutcome, RecordId};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::address::Side;
use crate::agent::START;
use crate::call::SUCCESS;
use crate::lend::{LEND_PATCH, Lent, LentCall};
use crate::mcp::RpcError;

use super::client::{Ask, Client};
use super::host::{Host, Identity};
use super::loans::RENEW;
use super::protocol::{
    AnswerLoanCall, AttachInstance, Attached, CancelCall, FollowLoan, Input, InstanceRef, Loan,
    LoanAnswer, LoanCallId, LoanNotice, LoanSecret, Notice, Returned, StartCall, TakeLoanCalls,
};

/// How long it waits to ask again over a connection that failed it, unless
/// there's a new one first.
const AGAIN: Duration = Duration::from_secs(1);

/// How long a request gets, in case the connection is gone and nobody's said.
const PATIENCE: Duration = Duration::from_secs(10);

/// How long stopping takes at most, if the other harness doesn't answer.
const LEAVING: Duration = Duration::from_secs(3);

/// What a harness has to lend, and the instance of its own that it lends from.
pub struct Lender {
    own: Own,
    offers: IndexMap<String, Lent>,
    /// This process, among those that may have a loan's secret.
    id: Uuid,
    /// Told when it stops lending something before it's asked to.
    news: mpsc::UnboundedSender<String>,
}

/// The harness that makes the calls.
#[derive(Clone)]
struct Own {
    host: Arc<Host>,
    instance: InstanceRef,
}

/// Everything lent to one instance, until it's dropped or stopped.
pub struct Lending {
    server: watch::Sender<Client>,
    loans: Vec<Arc<Lends>>,
    _following: JoinSet<()>,
}

/// One input's loan.
struct Lends {
    own: Own,
    lent: Lent,
    loan: Loan,
    server: watch::Receiver<Client>,
    /// The calls it's making. Removing one cancels it.
    calls: Mutex<HashMap<LoanCallId, oneshot::Sender<Infallible>>>,
}

impl Lender {
    /// Returns what lends `offers` from `instance` of `host`, and tells the
    /// user of it through `news`.
    pub fn new(
        host: Arc<Host>,
        instance: InstanceRef,
        offers: IndexMap<String, Lent>,
        news: mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            own: Own { host, instance },
            offers,
            id: Uuid::now_v7(),
            news,
        }
    }

    /// Calls a tool it offers, to see whether it can.
    pub async fn try_call(
        &self,
        input: &str,
        profile: &str,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let offer = self.offers.get(input);
        let offer = offer.with_context(|| format!("`{input}` isn't lent"))?;
        let call = LentCall {
            profile: profile.to_owned(),
            tool: tool.to_owned(),
            arguments,
            by: None,
        };
        match self.own.call(input, offer, call).await? {
            LoanAnswer::Result(result) => Ok(result),
            LoanAnswer::Error(error) => anyhow::bail!(error),
        }
    }

    /// Tells the user something of what it lends.
    pub fn say(&self, what: String) {
        let _ = self.news.send(what);
    }

    /// Whether it lends `profile` with `input`.
    pub fn has(&self, input: &str, profile: &str) -> bool {
        let offer = self.offers.get(input);
        offer.is_some_and(|offer| offer.profiles.contains_key(profile))
    }

    /// Doesn't lend `profile` with `input` after all.
    pub fn leave_out(&mut self, input: &str, profile: &str) {
        if let Some(offer) = self.offers.get_mut(input) {
            offer.profiles.shift_remove(profile);
        }
    }

    /// Returns what it lends a harness that takes `inputs`, which is told of
    /// nothing else.
    pub fn offers(&self, inputs: &IndexMap<String, Input>) -> IndexMap<String, Lent> {
        let mut offers = self.offers.clone();
        offers.retain(|name, offer| {
            let Some(input) = inputs.get(name) else {
                return false;
            };
            offer.profiles.retain(|p, _| input.profiles.contains_key(p));
            true
        });
        offers
    }

    /// Lends `instance` of `server` what it gave it `secrets` for.
    pub fn lend(
        &self,
        server: Client,
        instance: &InstanceRef,
        secrets: &IndexMap<String, LoanSecret>,
    ) -> Lending {
        let offers = self.offers(&server.welcome().inputs);
        let (sender, server) = watch::channel(server);
        let mut following = JoinSet::new();
        let mut loans = Vec::new();
        for (input, secret) in secrets {
            let Some(lent) = offers.get(input) else {
                self.say(format!(
                    "the harness was lent `{input}`, but isn't now: there's no `lend` for it"
                ));
                continue;
            };
            let lends = Arc::new(Lends {
                own: self.own.clone(),
                lent: lent.clone(),
                loan: Loan {
                    instance: instance.clone(),
                    input: input.clone(),
                    secret: secret.clone(),
                    lender: self.id,
                },
                server: server.clone(),
                calls: Mutex::default(),
            });
            loans.push(lends.clone());
            let news = self.news.clone();
            following.spawn(async move {
                let over = tokio::select! {
                    over = lends.follow() => over,
                    () = lends.renew() => unreachable!("it goes on renewing"),
                };
                lends.calls().clear();
                if let Some(over) = over {
                    let _ = news.send(over);
                }
            });
        }
        Lending {
            server: sender,
            loans,
            _following: following,
        }
    }
}

impl Lending {
    /// Goes on over `server`, another connection to the same harness.
    pub fn reconnected(&self, server: Client) {
        self.server.send_replace(server);
    }

    /// Stops lending, and what it was doing, and says so to whatever's waiting
    /// for that.
    pub async fn stop(self) {
        let Self {
            server,
            loans,
            _following: following,
        } = self;
        drop(following);
        let server = server.borrow().clone();
        let answers = loans.iter().flat_map(|lends| {
            let calls = std::mem::take(&mut *lends.calls());
            let input = &lends.loan.input;
            let why = format!("the client that lends `{input}` quit, so this may have partly run");
            let answers = calls.into_keys().map(|call| AnswerLoanCall {
                loan: lends.loan.clone(),
                call,
                answer: LoanAnswer::Error(why.clone()),
            });
            answers.collect::<Vec<_>>()
        });
        let answering = futures::future::join_all(answers.map(|answer| server.request(answer)));
        if tokio::time::timeout(LEAVING, answering).await.is_err() {
            tracing::warn!("stopped lending without the harness's answer");
        }
    }
}

/// Whether the harness refused `error`'s request, rather than failing at it.
fn refused(error: &anyhow::Error) -> bool {
    let invalid = |error: &RpcError| error.code == -32602;
    error.downcast_ref::<RpcError>().is_some_and(invalid)
}

impl Lends {
    fn calls(&self) -> MutexGuard<'_, HashMap<LoanCallId, oneshot::Sender<Infallible>>> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Asks the harness until it answers, or refuses.
    async fn ask<A: Ask + Clone>(&self, ask: A) -> anyhow::Result<A::Reply> {
        let mut server = self.server.clone();
        loop {
            let client = server.borrow_and_update().clone();
            match tokio::time::timeout(PATIENCE, client.request(ask.clone())).await {
                Ok(Ok(reply)) => return Ok(reply),
                Ok(Err(error)) if refused(&error) => return Err(error),
                Ok(Err(error)) => tracing::debug!("lending: {error:#}"),
                Err(_) => tracing::debug!("lending: the harness didn't answer"),
            }
            self.wait(&mut server).await;
        }
    }

    /// Waits until it's worth asking again.
    async fn wait(&self, server: &mut watch::Receiver<Client>) {
        tokio::select! {
            Ok(()) = server.changed() => {}
            () = tokio::time::sleep(AGAIN) => {}
        }
    }

    /// Makes the calls it's told of, until the loan is over. Returns why, if
    /// that's for the user to know.
    async fn follow(self: &Arc<Self>) -> Option<String> {
        let input = &self.loan.input;
        loop {
            let loan = self.loan.clone();
            let mut notices = match self.ask(FollowLoan { loan }).await {
                Ok(notices) => notices,
                Err(error) => return Some(format!("`{input}` isn't lent any longer: {error:#}")),
            };
            // Some may have been cancelled unheard.
            self.take_again().await;
            let error = loop {
                match notices.next().await {
                    Ok(LoanNotice::Call { id, call }) => self.start(id, call),
                    Ok(LoanNotice::Cancel { id }) => {
                        self.calls().remove(&id);
                    }
                    Ok(LoanNotice::Lending {}) => {}
                    Ok(LoanNotice::Returned { reason }) => {
                        return match reason {
                            Returned::Replaced => Some(format!(
                                "`{input}` is lent by another client now, which returned to this \
                                 instance"
                            )),
                            Returned::Closed => None,
                        };
                    }
                    Err(error) => break error,
                }
            };
            tracing::debug!("following what's lent again: {error:#}");
            self.wait(&mut self.server.clone()).await;
        }
    }

    /// Says from time to time that it's still making its calls.
    async fn renew(&self) {
        loop {
            tokio::time::sleep(RENEW).await;
            self.take_again().await;
        }
    }

    /// Takes the calls it's making again, and stops those that aren't its own
    /// any longer.
    async fn take_again(&self) {
        let calls: Vec<LoanCallId> = self.calls().keys().copied().collect();
        if calls.is_empty() {
            return;
        }
        // If it's refused, there's nothing to make them for.
        let taken = self.take(calls.clone()).await.unwrap_or_default();
        let mut making = self.calls();
        for call in calls {
            if !taken.contains(&call) {
                making.remove(&call);
            }
        }
    }

    async fn take(&self, calls: Vec<LoanCallId>) -> anyhow::Result<Vec<LoanCallId>> {
        let loan = self.loan.clone();
        self.ask(TakeLoanCalls { loan, calls }).await
    }

    /// Takes the call and makes it, unless it is already.
    fn start(self: &Arc<Self>, id: LoanCallId, call: LentCall) {
        let (cancel, cancelled) = oneshot::channel();
        {
            let mut calls = self.calls();
            if calls.contains_key(&id) {
                return;
            }
            calls.insert(id, cancel);
        }
        let lends = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = lends.make(id, call) => {}
                _ = cancelled => {}
            }
            lends.calls().remove(&id);
        });
    }

    async fn make(&self, id: LoanCallId, call: LentCall) {
        // Another process may have.
        if !self.take(vec![id]).await.is_ok_and(|taken| taken == [id]) {
            return;
        }
        let answer = match self.own.call(&self.loan.input, &self.lent, call).await {
            Ok(answer) => answer,
            Err(error) => LoanAnswer::Error(format!("{error:#}")),
        };
        let answer = AnswerLoanCall {
            loan: self.loan.clone(),
            call: id,
            answer,
        };
        if let Err(error) = self.ask(answer).await {
            tracing::debug!("nobody wants the answer to a call to what's lent: {error:#}");
        }
    }
}

impl Own {
    /// Makes `call` to instance `input`, if that's of what's `lent`.
    async fn call(&self, input: &str, lent: &Lent, call: LentCall) -> anyhow::Result<LoanAnswer> {
        let LentCall { profile, tool, .. } = &call;
        let lent = lent.profiles.get(profile);
        anyhow::ensure!(
            lent.is_some_and(|tools| tools.iter().any(|lent| lent.name == *tool)),
            "`{profile}/{tool}` isn't lent with `{input}`"
        );
        let Self { host, instance } = self;
        let (client, mut notices) = host.connect(Identity::local(), "lender").await?;
        let attach = || AttachInstance {
            instance: instance.clone(),
        };
        client.request(attach()).await?;
        let start = StartCall {
            instance: instance.clone(),
            side: Side::Runner,
            profile: format!("{LEND_PATCH}{input}"),
            hook: START.into(),
            input: serde_json::to_value(&call)?,
            session: None,
            caller: Some("loan".to_owned()),
        };
        let root = client.request(start).await?;
        let _cancelling = Cancelling {
            client: client.clone(),
            call: Some(CancelCall {
                instance: instance.clone(),
                root,
            }),
        };
        while let Some(notice) = notices.recv().await {
            let outcome = match notice {
                Notice::Ended {
                    root: ended,
                    outcome,
                    ..
                } if ended == root => Some(outcome),
                Notice::Missed { .. } => ended(&client.request(attach()).await?, root),
                _ => None,
            };
            if let Some(outcome) = outcome {
                return Ok(answer(outcome));
            }
        }
        anyhow::bail!("the client that lends `{input}` quit, so this may have partly run")
    }
}

/// Returns how the call `root` ended, if it did.
fn ended(attached: &Attached, root: RecordId) -> Option<CallOutcome> {
    let call = attached.calls.iter().find(|call| call.root == root)?;
    call.outcome.clone()
}

/// Returns what the lending patch's outcome says of the tool's.
fn answer(outcome: CallOutcome) -> LoanAnswer {
    match outcome {
        CallOutcome::Returned { terminal, data } if terminal.as_str() == SUCCESS => {
            LoanAnswer::Result(data)
        }
        CallOutcome::Returned { data, .. } => {
            let error = data["error"].as_str().map(str::to_owned);
            LoanAnswer::Error(error.unwrap_or_else(|| json!(data).to_string()))
        }
        CallOutcome::Failed { error, .. } => LoanAnswer::Error(error),
        CallOutcome::Exhausted => LoanAnswer::Error("it ended without an answer".to_owned()),
        CallOutcome::Cancelled => LoanAnswer::Error("it was cancelled where it's lent".to_owned()),
    }
}

/// Cancels a call when it's dropped, which does nothing if that's over.
struct Cancelling {
    client: Client,
    call: Option<CancelCall>,
}

impl Drop for Cancelling {
    fn drop(&mut self) {
        // Without one, the process is ending.
        let (Some(call), Ok(runtime)) = (self.call.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let client = self.client.clone();
        runtime.spawn(async move {
            let _ = client.request(call).await;
        });
    }
}
