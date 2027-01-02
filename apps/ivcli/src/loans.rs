//! What ivcli keeps to lend an instance that's left running what it did, once
//! it returns: only from where it was lent, on this machine.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use ivagent::mcp::oauth::{digest, state_dir, store};
use ivagent::server::protocol::{InstanceInfo, InstanceRef, LoanSecret};
use serde::{Deserialize, Serialize};

type Secrets = IndexMap<String, LoanSecret>;

/// What was lent an instance.
#[derive(Serialize, Deserialize)]
struct Kept {
    server: String,
    instance: InstanceRef,
    /// Where ivcli was started.
    directory: PathBuf,
    /// When the instance's time is up, and these are of no more use.
    expires_at: DateTime<Utc>,
    secrets: Secrets,
}

fn dir() -> PathBuf {
    state_dir().join("loans")
}

/// Returns where what's kept of `instance` is. A server may call one anything.
fn path(server: &str, instance: &InstanceRef) -> PathBuf {
    dir().join(digest(&format!("{server} {instance}")) + ".json")
}

/// Keeps what lends `made` at `server`, if it's to outlast ivcli.
pub fn keep(server: &str, made: &InstanceInfo, secrets: &Secrets) {
    prune();
    let Some(expires_at) = made.expires_at.filter(|_| !secrets.is_empty()) else {
        return;
    };
    let kept = std::env::current_dir().and_then(|directory| {
        let kept = Kept {
            server: server.to_owned(),
            instance: made.instance.clone(),
            directory,
            expires_at,
            secrets: secrets.clone(),
        };
        store(&path(server, &made.instance), &kept)
    });
    if let Err(error) = kept {
        tracing::warn!("what's lent can't be lent again after ivcli quits: {error}");
    }
}

/// Returns what lends `instance` at `server`, if that was from here. If it was
/// from elsewhere, returns where.
pub fn kept(server: &str, instance: &InstanceRef) -> Result<Secrets, PathBuf> {
    let kept = std::fs::read_to_string(path(server, instance)).ok();
    let kept = kept.and_then(|text| serde_json::from_str::<Kept>(&text).ok());
    match kept {
        Some(kept) if std::env::current_dir().is_ok_and(|here| here == kept.directory) => {
            Ok(kept.secrets)
        }
        Some(kept) => Err(kept.directory),
        None => Ok(Secrets::new()),
    }
}

/// Forgets `instance`, which is gone.
pub fn forget(server: &str, instance: &InstanceRef) {
    let _ = std::fs::remove_file(path(server, instance));
}

/// Forgets instances whose time is up.
fn prune() {
    let files = std::fs::read_dir(dir()).into_iter().flatten().flatten();
    for file in files {
        let kept = std::fs::read_to_string(file.path()).ok();
        let kept = kept.and_then(|text| serde_json::from_str::<Kept>(&text).ok());
        if kept.is_some_and(|kept| kept.expires_at < Utc::now()) {
            let _ = std::fs::remove_file(file.path());
        }
    }
}
