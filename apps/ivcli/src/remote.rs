//! The TUI as a harness's client, and what clients leave running.

use std::sync::Arc;

use anyhow::Context;
use chrono::Local;
use indexmap::IndexMap;
use ivagent::mcp::oauth::SystemBrowser;
use ivagent::server::protocol::{
    AttachInstance, CloseInstance, InstanceRef, LendInstance, Lifetime, ListInstances,
};
use ivagent::server::{Client, Lender, Notices, Reach, dial};
use ivcore::Principal;
use ivtui::{Connected, Dial, Ended, Keep, Lends, Redial};
use tokio::sync::mpsc;
use url::Url;

use crate::loans;
use crate::own::Own;

/// The instance the TUI calls into.
pub enum Using {
    New(Lifetime),
    /// One left running.
    Existing(InstanceRef),
}

/// Runs the TUI until the user quits, returning the instance it used if that's
/// still there. One that lasts as long as the connection is closed.
pub async fn run(
    (client, notices): (Client, Notices),
    own: anyhow::Result<Option<Own>>,
    patch: String,
    using: Using,
    url: Option<&str>,
) -> anyhow::Result<Option<InstanceRef>> {
    let made = matches!(using, Using::New(_));
    let lasts = !matches!(using, Using::New(Lifetime::Connection));
    let (own, lending) = match own {
        Ok(Some(own)) => {
            let lending = lending(&own, &client, url).await?;
            (Ok(Some(own.connected)), lending)
        }
        Ok(None) => (Ok(None), None),
        Err(error) => (Err(error), None),
    };
    let lender = lending.as_ref().map(|(lender, _)| lender.clone());
    let (attached, secrets) = match using {
        Using::New(lifetime) => {
            let inputs = &client.welcome().inputs;
            let lends = lender.as_ref().map(|lender| lender.offers(inputs));
            let lends = lends.unwrap_or_default();
            let (attached, secrets) = client.request(LendInstance { lifetime, lends }).await?;
            if let Some(url) = url {
                loans::keep(url, &attached.info, &secrets);
            }
            (attached, secrets)
        }
        Using::Existing(instance) => {
            let secrets = url.map(|url| loans::kept(url, &instance));
            let secrets = secrets.unwrap_or_else(|| Ok(IndexMap::new()));
            let secrets = secrets.unwrap_or_else(|directory| {
                if let Some(lender) = &lender {
                    lender.say(format!(
                        "nothing is lent from here: only ivcli started in `{}`, where this \
                         instance was made, lends it anything",
                        directory.display()
                    ));
                }
                IndexMap::new()
            });
            let attached = client.request(AttachInstance { instance }).await?;
            (attached, secrets)
        }
    };
    let instance = attached.info.instance.clone();
    let address = url.map(str::to_owned);
    let keep: Keep = Box::new(move |made, secrets| {
        if let Some(url) = &address {
            loans::keep(url, made, secrets);
        }
    });
    let lends = lending.map(|(lender, news)| Lends {
        lender,
        news,
        secrets,
        keep,
    });
    let ended = ivtui::run(ivtui::Options {
        server: Connected {
            client: client.clone(),
            notices,
            attached,
        },
        own,
        patch,
        redial: url.map(|url| Redial {
            dial: dialing(url),
            made,
            lender,
        }),
        lends,
    })
    .await;
    let Ended {
        client,
        instance,
        result,
    } = ended.unwrap_or_else(|error| Ended {
        client,
        instance,
        result: Err(error),
    });
    if !lasts {
        // Asked for rather than left to hanging up, to wait until it's done.
        // The harness may be what's gone.
        let closed = client.request(CloseInstance { instance }).await;
        result?;
        closed.context("closing what was running, which the harness will soon by itself")?;
        return Ok(None);
    }
    result?;
    if !client.is_connected() {
        eprintln!("the harness disconnected, so this may have ended:");
        return Ok(Some(instance));
    }
    let left = client.request(ListInstances {}).await?;
    if left.iter().any(|info| info.instance == instance) {
        return Ok(Some(instance));
    }
    if let Some(url) = url {
        loans::forget(url, &instance);
    }
    Ok(None)
}

/// Returns what connects to the harness at `url` again.
fn dialing(url: &str) -> Dial {
    let url = url.to_owned();
    Box::new(move || {
        let url = url.clone();
        Box::pin(async move { dial(&url, "ivtui").await })
    })
}

/// Returns what `own` lends the harness `server`, which is at `url` if it isn't
/// in this process, and what there is to say of it.
async fn lending(
    own: &Own,
    server: &Client,
    url: Option<&str>,
) -> anyhow::Result<Option<(Arc<Lender>, mpsc::UnboundedReceiver<String>)>> {
    let url = url.map(str::parse::<Url>).transpose()?;
    let lends = own.lends.iter().filter(|lend| lend.to == url);
    let names: Vec<&str> = lends.map(|lend| lend.instance.as_str()).collect();
    if names.is_empty() {
        return Ok(None);
    }
    let instance = &own.connected.attached.info.instance;
    let inputs = &server.welcome().inputs;
    Ok(Some(
        ivtui::lender(&own.host, instance, names, inputs).await,
    ))
}

/// Runs the TUI against the harness at `url`.
pub async fn tui(
    url: &str,
    own: anyhow::Result<Option<Own>>,
    patch: String,
    using: Using,
) -> anyhow::Result<()> {
    let connected = dial(url, "ivtui").await?;
    if let Some(instance) = run(connected, own, patch, using, Some(url)).await? {
        eprintln!("still running; to return:\n  ivcli tui --server {url} --attach {instance}");
    }
    Ok(())
}

/// Logs in to the harness at `url`, keeping the login for other commands.
pub async fn login(url: &str, client: Option<String>) -> anyhow::Result<()> {
    let browser = Arc::new(SystemBrowser { announce: true });
    let (client, _notices) = Reach::new(url)?.login("ivcli", client, browser).await?;
    let owner = &client.welcome().owner;
    if *owner == Principal::local() {
        eprintln!("{url} has you as `{owner}`, whoever runs it");
    } else {
        eprintln!("logged in to {url}, as {owner}");
    }
    Ok(())
}

/// Lists the instances left at `url`, or closes `close`.
pub async fn instances(url: &str, close: Option<InstanceRef>) -> anyhow::Result<()> {
    let (client, _notices) = dial(url, "ivcli").await?;
    if let Some(instance) = close {
        let close = CloseInstance {
            instance: instance.clone(),
        };
        client.request(close).await?;
        loans::forget(url, &instance);
        return Ok(());
    }
    for info in client.request(ListInstances {}).await? {
        let until = info.expires_at.map_or_else(
            || "while its client is connected".to_owned(),
            |at| format!("until {}", at.with_timezone(&Local).format("%F %H:%M")),
        );
        println!("{}  {} running, {until}", info.instance, info.running);
    }
    Ok(())
}
