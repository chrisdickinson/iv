//! The harness's end of what clients lend: passes an instance's calls to
//! whichever client lent it what they're for, and its answers back.
//!
//! MCP has a server ask nothing of a client, so the calls wait in the
//! [`WorkStore`]. The client follows them, on any server; it takes each before
//! making it, so that only one process does, and answers it when it's done. It
//! needn't stay connected meanwhile, only be heard from.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use indexmap::IndexMap;
use ivcore::ActionContext;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

use crate::lend::{Lender, LentCall};
use crate::mcp::RpcError;
use crate::mcp::oauth::random;
use crate::mint::Mint;

use super::access::{Access, no_instance};
use super::host::{BEAT, FOLLOW, Host, failed, invalid};
use super::protocol::{
    AnswerLoanCall, InstanceRef, Loan, LoanAnswer, LoanCallId, LoanNotice, LoanSecret, Returned,
    TakeLoanCalls,
};
use super::work::{KeptLoan, LoanCall, LoanState, Lost, WorkStore};

/// How often a lender says it's still making the calls it took.
pub const RENEW: Duration = Duration::from_secs(15);

/// How long a lender that took a call may go without saying so.
const SILENCE: Duration = Duration::from_secs(60);

/// How long a call waits for a lender to take it, unless the image says
/// otherwise.
const AWAY: Duration = Duration::from_secs(60);

/// How many notices wait for a lender to read them.
const QUEUE: usize = 64;

/// Returns a new secret, and the hash of it to keep.
pub(super) fn secret() -> anyhow::Result<(LoanSecret, String)> {
    let secret = LoanSecret::from(random(32)?);
    let hash = hash(&secret);
    Ok((secret, hash))
}

fn hash(secret: &LoanSecret) -> String {
    let hash = Sha256::digest(secret.as_str());
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

// MARK: Calls

/// Whoever lent an instance one of its inputs, as its calls see them.
struct Borrowing {
    work: Arc<dyn WorkStore>,
    instance: InstanceRef,
    input: String,
    /// How long a call waits to be taken.
    wait: Duration,
    /// Told when a call may have changed on this server.
    changed: Arc<Notify>,
}

impl Host {
    /// Returns an instance for each input that `loans` lend instance `name`,
    /// but for what the image doesn't take any longer.
    pub(super) fn borrow(
        &self,
        name: &InstanceRef,
        loans: &[KeptLoan],
    ) -> IndexMap<String, Arc<Mint>> {
        let exports = &self.options.runtime.exports;
        let mut borrowed = IndexMap::new();
        for KeptLoan { input, lent, .. } in loans {
            let lender: Arc<dyn Lender> = Arc::new(Borrowing {
                work: self.options.work.clone(),
                instance: name.clone(),
                input: input.clone(),
                wait: exports.wait(input).unwrap_or(AWAY),
                changed: self.loans.clone(),
            });
            match exports.lend(input, lent, &lender) {
                Ok(mint) => {
                    borrowed.insert(input.clone(), mint);
                }
                Err(error) => {
                    tracing::warn!(instance = %name, "going on without what was lent: {error}");
                }
            }
        }
        borrowed
    }
}

/// Says what in the harness makes the call `ctx`.
fn caller(ctx: &ActionContext) -> Option<String> {
    let tree = ctx.harness.tree();
    let tree = tree.borrow();
    let record = tree.records.iter().find(|record| record.id == ctx.record);
    record.map(|record| record.label.clone())
}

#[async_trait]
impl Lender for Borrowing {
    async fn call(
        &self,
        ctx: &ActionContext,
        profile: &str,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<Value> {
        let call = LoanCall {
            id: Uuid::now_v7(),
            call: LentCall {
                profile: profile.to_owned(),
                tool: tool.to_owned(),
                arguments,
                by: caller(ctx),
            },
        };
        let input = &self.input;
        let _withdrawing = Withdrawing {
            work: self.work.clone(),
            changed: self.changed.clone(),
            call: call.id,
        };
        let asked = self.work.ask_lender(&self.instance, input, &call).await?;
        anyhow::ensure!(asked, "`{input}` isn't lent any longer");
        self.changed.notify_waiters();
        match self.answered(call.id, tool).await? {
            LoanAnswer::Result(result) => Ok(result),
            LoanAnswer::Error(error) => anyhow::bail!(error),
        }
    }
}

impl Borrowing {
    /// Waits for the answer to `call`, for as long as whoever is to give it is
    /// heard from.
    async fn answered(&self, call: LoanCallId, tool: &str) -> anyhow::Result<LoanAnswer> {
        let (work, input) = (&self.work, &self.input);
        let mut heard = Instant::now();
        let mut last = None;
        loop {
            let changed = self.changed.notified();
            match work.loan_call(call).await {
                Ok(Some(LoanState::Answered(answer))) => return Ok(answer),
                Ok(Some(LoanState::Taken(at))) if last != Some(at) => {
                    last = Some(at);
                    heard = Instant::now();
                }
                Ok(Some(LoanState::Taken(_))) if heard.elapsed() > SILENCE => anyhow::bail!(
                    "the client that lends `{input}` hasn't been heard from for {} seconds; \
                     `{tool}` may have partly run",
                    SILENCE.as_secs()
                ),
                // It may be taken just now.
                Ok(Some(LoanState::Waiting))
                    if heard.elapsed() > self.wait && work.withdraw(call, true).await? =>
                {
                    anyhow::bail!(
                        "the client that lends `{input}` is away, and didn't come back within {} \
                         seconds; `{tool}` didn't run",
                        self.wait.as_secs()
                    )
                }
                Ok(Some(_)) => {}
                Ok(None) => anyhow::bail!("`{input}` isn't lent any longer"),
                Err(error) if error.is::<Lost>() => return Err(error),
                // Nobody could have said anything meanwhile.
                Err(error) => {
                    tracing::debug!("couldn't look for a lender's answer: {error:#}");
                    heard = Instant::now();
                }
            }
            // Another server may have the lender's connection.
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep(FOLLOW) => {}
            }
        }
    }
}

/// Removes a call once nothing waits for it, whose lender then stops making it.
struct Withdrawing {
    work: Arc<dyn WorkStore>,
    changed: Arc<Notify>,
    call: LoanCallId,
}

impl Drop for Withdrawing {
    fn drop(&mut self) {
        // Without one, the process is ending.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (work, changed, call) = (self.work.clone(), self.changed.clone(), self.call);
        runtime.spawn(async move {
            while let Err(error) = work.withdraw(call, false).await {
                // Whoever took this one's place does it.
                if error.is::<Lost>() {
                    return;
                }
                tracing::warn!("couldn't withdraw a call to something lent: {error:#}");
                tokio::time::sleep(BEAT).await;
            }
            changed.notify_waiters();
        });
    }
}

// MARK: Lenders

impl Access {
    /// Checks that the client may lend what it says it does.
    async fn lends(&self, loan: &Loan) -> Result<(), RpcError> {
        self.find(&loan.instance).await?;
        let loans = self.host.options.work.loans(&loan.instance).await;
        let loans = loans.map_err(failed)?;
        let kept = loans.iter().find(|kept| kept.input == loan.input);
        match kept.is_some_and(|kept| kept.secret == hash(&loan.secret)) {
            true => Ok(()),
            false => Err(invalid(format!(
                "you don't lend instance `{}` its `{}`",
                loan.instance, loan.input
            ))),
        }
    }

    pub(super) async fn take_loan_calls(
        &self,
        take: TakeLoanCalls,
    ) -> Result<Vec<LoanCallId>, RpcError> {
        let TakeLoanCalls { loan, calls } = take;
        self.lends(&loan).await?;
        let work = &self.host.options.work;
        let taken = work.take(&loan.instance, &loan.input, loan.lender, &calls);
        let taken = taken.await.map_err(failed)?;
        self.host.loans.notify_waiters();
        Ok(taken)
    }

    pub(super) async fn answer_loan_call(&self, answer: AnswerLoanCall) -> Result<bool, RpcError> {
        let AnswerLoanCall { loan, call, answer } = answer;
        self.lends(&loan).await?;
        let work = &self.host.options.work;
        let answered = work.answer(&loan.instance, &loan.input, loan.lender, call, &answer);
        let answered = answered.await.map_err(failed)?;
        self.host.loans.notify_waiters();
        Ok(answered)
    }

    /// Makes the client the one that lends `loan`, and returns what it's told
    /// until that's over, as [`LoanNotice`]s.
    pub(super) async fn follow_loan(
        &self,
        loan: Loan,
    ) -> Result<BoxStream<'static, LoanNotice>, RpcError> {
        self.lends(&loan).await?;
        let why = format!(
            "the client that lends `{}` started again, so this may have partly run",
            loan.input
        );
        let work = &self.host.options.work;
        let lends = work.lend(&loan.instance, &loan.input, loan.lender, &why);
        if !lends.await.map_err(failed)? {
            return Err(no_instance(&loan.instance));
        }
        self.host.loans.notify_waiters();
        let (sender, receiver) = mpsc::channel(QUEUE);
        let mut telling = JoinSet::new();
        telling.spawn(tell(
            self.host.options.work.clone(),
            self.host.loans.clone(),
            loan,
            sender,
        ));
        let notices = stream::unfold((receiver, telling), |(mut receiver, telling)| async {
            Some((receiver.recv().await?, (receiver, telling)))
        });
        Ok(notices.boxed())
    }
}

/// Tells a lender of the calls to what it lends, until it hangs up or doesn't
/// lend that any longer.
async fn tell(
    work: Arc<dyn WorkStore>,
    changed: Arc<Notify>,
    loan: Loan,
    sender: mpsc::Sender<LoanNotice>,
) {
    let Loan {
        instance,
        input,
        lender,
        ..
    } = &loan;
    let mut told = HashSet::new();
    let mut notices = vec![LoanNotice::Lending {}];
    loop {
        for notice in notices.drain(..) {
            if sender.send(notice).await.is_err() {
                return;
            }
        }
        let change = changed.notified();
        match work.lent(instance, input, *lender).await {
            Ok(Some(calls)) => {
                let now: HashSet<LoanCallId> = calls.iter().map(|call| call.id).collect();
                let over = told.difference(&now).copied();
                notices.extend(over.map(|id| LoanNotice::Cancel { id }));
                let new = calls.into_iter().filter(|call| !told.contains(&call.id));
                notices.extend(new.map(|LoanCall { id, call }| LoanNotice::Call { id, call }));
                told = now;
                if !notices.is_empty() {
                    continue;
                }
            }
            Ok(None) => {
                // If it can't say which, the lender finds out as it comes back.
                let reason = match work.instance(instance).await {
                    Ok(Some(_)) => Returned::Replaced,
                    Ok(None) => Returned::Closed,
                    Err(_) => return,
                };
                let _ = sender.send(LoanNotice::Returned { reason }).await;
                return;
            }
            Err(error) => tracing::debug!("couldn't look for calls to what's lent: {error:#}"),
        }
        tokio::select! {
            () = sender.closed() => return,
            () = change => {}
            () = tokio::time::sleep(FOLLOW) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;

    use super::*;
    use crate::lend::Lent;
    use crate::server::work::{KeptInstance, MemoryWork};

    #[tokio::test(start_paused = true)]
    async fn test_a_silent_lenders_call_fails() {
        let work = Arc::new(MemoryWork::new(Duration::ZERO));
        let instance = InstanceRef::from("instance".to_owned());
        let kept = KeptInstance {
            instance: instance.clone(),
            owner: "ana".into(),
            created_at: Utc::now(),
            expires_at: None,
            single: false,
            running: 0,
            closing: None,
        };
        let loan = KeptLoan {
            input: "desk".to_owned(),
            lent: Lent::default(),
            secret: String::new(),
        };
        work.keep(&kept, Uuid::now_v7(), &[loan]).await.unwrap();
        let lender = Uuid::now_v7();
        assert!(work.lend(&instance, "desk", lender, "").await.unwrap());
        let borrowing = Borrowing {
            work: work.clone(),
            instance: instance.clone(),
            input: "desk".to_owned(),
            wait: AWAY,
            changed: Arc::default(),
        };
        let call = LoanCall {
            id: Uuid::now_v7(),
            call: LentCall {
                profile: "files".to_owned(),
                tool: "read_file".to_owned(),
                arguments: json!({}),
                by: None,
            },
        };
        assert!(work.ask_lender(&instance, "desk", &call).await.unwrap());
        let began = Instant::now();
        let renewing = async {
            // For far longer than it may be silent.
            for _ in 0..12 {
                let calls = [call.id];
                let taken = work.take(&instance, "desk", lender, &calls).await;
                assert_eq!(taken.unwrap(), calls);
                tokio::time::sleep(RENEW).await;
            }
        };
        let (answer, ()) = tokio::join!(borrowing.answered(call.id, "read_file"), renewing);
        let error = answer.unwrap_err().to_string();
        assert!(error.contains("may have partly run"), "{error}");
        let silent = began.elapsed() - RENEW * 11;
        assert!(silent > SILENCE && silent < SILENCE + RENEW, "{silent:?}");
    }
}
