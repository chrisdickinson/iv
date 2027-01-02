//! Lending the harness the TUI talks to instances of the TUI's own.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use ivagent::Lent;
use ivagent::server::protocol::{Input, InstanceInfo, InstanceRef, LoanSecret};
use ivagent::server::{Client, Host, Lender, Lending};
use serde_json::json;
use tokio::sync::mpsc;

/// How long Neovim gets to show it's there.
const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

/// Keeps the secrets of an instance that was lent something, in case the TUI
/// returns to it once it's been closed.
pub type Keep = Box<dyn Fn(&InstanceInfo, &IndexMap<String, LoanSecret>) + Send>;

/// What the TUI lends.
pub struct Lends {
    pub lender: Arc<Lender>,
    /// What to tell the user of it.
    pub news: mpsc::UnboundedReceiver<String>,
    /// What lends the server's instance each input.
    pub secrets: IndexMap<String, LoanSecret>,
    pub keep: Keep,
}

/// Returns what lends `names`, from `instance` of `host`, to a harness that
/// takes `inputs`. It lends only what that has a use for, and no Neovim there
/// isn't, if it can go without.
pub async fn lender(
    host: &Arc<Host>,
    instance: &InstanceRef,
    names: impl IntoIterator<Item = &str>,
    inputs: &IndexMap<String, Input>,
) -> (Arc<Lender>, mpsc::UnboundedReceiver<String>) {
    let (news, heard) = mpsc::unbounded_channel();
    let mut offers: IndexMap<String, Lent> = IndexMap::new();
    for name in names {
        if inputs.contains_key(name) {
            let offer = host.offer(name);
            offers.insert(name.to_owned(), offer.unwrap_or_default());
        } else {
            let _ = news.send(format!("the harness takes no `{name}`, so it isn't lent"));
        }
    }
    let mut lender = Lender::new(host.clone(), instance.clone(), offers, news);
    for (name, input) in inputs {
        for (profile, needs) in &input.profiles {
            if !needs.optional || needs.interface != "Neovim" || !lender.has(name, profile) {
                continue;
            }
            let asking = lender.try_call(name, profile, "windows", json!({}));
            let why = match tokio::time::timeout(ANSWERS_WITHIN, asking).await {
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => format!("{error:#}"),
                Err(_) => "Neovim didn't answer".to_owned(),
            };
            lender.say(format!("`{name}` is lent without its `{profile}`: {why}"));
            lender.leave_out(name, profile);
        }
    }
    (Arc::new(lender), heard)
}

/// What the TUI lends, while it runs.
pub(crate) struct Lenders {
    lender: Arc<Lender>,
    keep: Keep,
    lending: Lending,
}

impl Lenders {
    /// Lends `instance` of `server` what `lends` has the secrets for, returning
    /// what there is to tell the user as well.
    pub(crate) fn new(
        lends: Lends,
        server: &Client,
        instance: &InstanceRef,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        let Lends {
            lender,
            news,
            secrets,
            keep,
        } = lends;
        let lending = lender.lend(server.clone(), instance, &secrets);
        let lenders = Self {
            lender,
            keep,
            lending,
        };
        (lenders, news)
    }

    /// Goes on over `server`, another connection to the same instance.
    pub(crate) fn reconnected(&self, server: &Client) {
        self.lending.reconnected(server.clone());
    }

    /// Lends `made`, which took the last one's place.
    pub(crate) fn lend(
        &mut self,
        server: &Client,
        made: &InstanceInfo,
        secrets: &IndexMap<String, LoanSecret>,
    ) {
        (self.keep)(made, secrets);
        self.lending = self.lender.lend(server.clone(), &made.instance, secrets);
    }

    pub(crate) async fn stop(self) {
        self.lending.stop().await;
    }
}
