//! Connecting again to a harness whose connection dropped.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use ivagent::mcp::RpcError;
use ivagent::server::protocol::{
    AttachInstance, Attached, InstanceRef, LendInstance, Lifetime, LoanSecret, ResumeInstance,
};
use ivagent::server::{Client, Lender, LoggedOut, NotAllowed, Notices};

/// The first wait between attempts, which doubles up to [`LONGEST_WAIT`].
const FIRST_WAIT: Duration = Duration::from_millis(250);
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// How long an attempt gets, in case something accepts the connection and
/// never answers.
const PATIENCE: Duration = Duration::from_secs(10);

/// Connects to the harness, and greets it.
pub type Dial =
    Box<dyn Fn() -> BoxFuture<'static, anyhow::Result<(Client, Notices)>> + Send + Sync>;

/// How to return to a harness.
pub struct Redial {
    pub dial: Dial,
    /// Whether the TUI's client made its instance, rather than joining one
    /// that's another's.
    pub made: bool,
    /// What it lends an instance it makes.
    pub lender: Option<Arc<Lender>>,
}

/// Returns the TUI to its instance, or to a new one if that's gone.
pub(crate) struct Reconnect {
    redial: Redial,
    instance: InstanceRef,
    expires_at: Option<DateTime<Utc>>,
    /// Whether the user's been told to log in again.
    told: bool,
}

/// A connection to a harness that had dropped.
pub(crate) struct Reconnected {
    pub(crate) client: Client,
    pub(crate) attached: Attached,
    /// Whether the instance is new: what ran in the last one is gone.
    pub(crate) fresh: bool,
    /// What lends a new one what it was made with.
    pub(crate) secrets: IndexMap<String, LoanSecret>,
}

impl Reconnect {
    pub(crate) fn new(redial: Redial, attached: &Attached) -> Self {
        Self {
            redial,
            instance: attached.info.instance.clone(),
            expires_at: attached.info.expires_at,
            told: false,
        }
    }

    /// Tries until the harness answers, however long that takes. Fails if it
    /// answers that the TUI can't come back, or the first time that it's
    /// [`LoggedOut`]: that's for the user to see to while this goes on trying.
    pub(crate) async fn run(mut self) -> (Self, anyhow::Result<(Reconnected, Notices)>) {
        let mut wait = FIRST_WAIT;
        loop {
            let attempt = tokio::time::timeout(PATIENCE, self.attempt()).await;
            match attempt {
                Ok(Ok(connected)) => {
                    self.told = false;
                    return (self, Ok(connected));
                }
                Ok(Err(error)) if error.is::<LoggedOut>() && !self.told => {
                    self.told = true;
                    return (self, Err(error));
                }
                Ok(Err(error)) if refused(&error) || error.is::<Expired>() => {
                    return (self, Err(error));
                }
                // It isn't back yet.
                Ok(Err(_)) | Err(_) => {}
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    async fn attempt(&mut self) -> anyhow::Result<(Reconnected, Notices)> {
        let (client, notices) = (self.redial.dial)().await?;
        let instance = self.instance.clone();
        let rejoined = if self.redial.made {
            client.request(ResumeInstance { instance }).await
        } else {
            client.request(AttachInstance { instance }).await
        };
        let mut secrets = IndexMap::new();
        let (attached, fresh) = match rejoined {
            Ok(attached) => (attached, false),
            Err(error) if refused(&error) => {
                let lifetime = self.left()?;
                let lender = self.redial.lender.as_ref();
                let lends = lender.map(|lender| lender.offers(&client.welcome().inputs));
                let lends = lends.unwrap_or_default();
                let created = client.request(LendInstance { lifetime, lends }).await;
                let (attached, lent) = created.context("making another instance")?;
                secrets = lent;
                (attached, true)
            }
            Err(error) => return Err(error),
        };
        if fresh {
            self.redial.made = true;
            self.instance = attached.info.instance.clone();
            self.expires_at = attached.info.expires_at;
        }
        let reconnected = Reconnected {
            client,
            attached,
            fresh,
            secrets,
        };
        Ok((reconnected, notices))
    }

    /// Returns the lifetime for an instance to replace one that's gone: what
    /// was left of its own.
    fn left(&self) -> anyhow::Result<Lifetime> {
        let Some(expires_at) = self.expires_at else {
            return Ok(Lifetime::Connection);
        };
        let left = (expires_at - Utc::now()).num_seconds();
        match u64::try_from(left) {
            Ok(seconds @ 1..) => Ok(Lifetime::Detached {
                seconds: Some(seconds),
            }),
            _ => Err(Expired.into()),
        }
    }
}

/// The instance's time limit was up before the TUI got back to it.
#[derive(Debug, thiserror::Error)]
#[error("the instance's time limit was up")]
struct Expired;

/// Whether the harness answered with `error`, rather than the connection
/// failing.
pub(crate) fn refused(error: &anyhow::Error) -> bool {
    let answers = |cause: &(dyn std::error::Error + 'static)| {
        cause.is::<RpcError>() || cause.is::<NotAllowed>()
    };
    error.chain().any(answers)
}
