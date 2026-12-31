//! The TUI as a harness's client, and what clients leave running.

use anyhow::Context;
use chrono::Local;
use ivagent::server::protocol::{
    AttachInstance, CloseInstance, CreateInstance, InstanceRef, Lifetime, ListInstances,
};
use ivagent::server::{self, Client, Notices};
use ivtui::{Connected, Dial, Ended, Redial};

/// The instance the TUI calls into.
pub enum Using {
    New(Lifetime),
    /// One left running.
    Existing(InstanceRef),
}

/// Runs the TUI until the user quits, returning the instance it used if that's
/// still there. One that lasts as long as the connection is closed. If the
/// connection drops, the TUI connects again with `dial`, if given.
pub async fn run(
    (client, notices): (Client, Notices),
    own: anyhow::Result<Option<Connected>>,
    patch: String,
    using: Using,
    dial: Option<Dial>,
) -> anyhow::Result<Option<InstanceRef>> {
    let made = matches!(using, Using::New(_));
    let lasts = !matches!(using, Using::New(Lifetime::Connection));
    let attached = match using {
        Using::New(lifetime) => client.request(CreateInstance { lifetime }).await?,
        Using::Existing(instance) => client.request(AttachInstance { instance }).await?,
    };
    let instance = attached.info.instance.clone();
    let ended = ivtui::run(ivtui::Options {
        server: Connected {
            client: client.clone(),
            notices,
            attached,
        },
        own,
        patch,
        redial: dial.map(|dial| Redial { dial, made }),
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
    Ok(left
        .into_iter()
        .map(|info| info.instance)
        .find(|left| *left == instance))
}

/// Runs the TUI against the harness at `url`.
pub async fn tui(
    url: &str,
    own: anyhow::Result<Option<Connected>>,
    patch: String,
    using: Using,
) -> anyhow::Result<()> {
    let connected = connect(url, "ivtui").await?;
    let address = url.to_owned();
    let dial: Dial = Box::new(move || {
        let url = address.clone();
        Box::pin(async move { connect(&url, "ivtui").await })
    });
    if let Some(instance) = run(connected, own, patch, using, Some(dial)).await? {
        eprintln!("still running; to return:\n  ivcli tui --server {url} --attach {instance}");
    }
    Ok(())
}

/// Lists the instances left at `url`, or closes `close`.
pub async fn instances(url: &str, close: Option<InstanceRef>) -> anyhow::Result<()> {
    let (client, _notices) = connect(url, "ivcli").await?;
    if let Some(instance) = close {
        return client.request(CloseInstance { instance }).await;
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

async fn connect(url: &str, name: &str) -> anyhow::Result<(Client, Notices)> {
    let link = server::dial(url).await?;
    Client::connect(link, name)
        .await
        .with_context(|| format!("greeting the harness at {url}"))
}
