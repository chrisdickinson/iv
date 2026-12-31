//! What outlasts the harness serving it: detached instances, and the calls
//! into them.
//!
//! The Activation Tree and the conversations are stored as calls run. This
//! adds which calls clients made and into what, so the next harness can go on
//! with them.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ivcore::{CallOutcome, InstanceId, Principal, RecordId, StoredRecord};

use super::protocol::{CallInfo, InstanceRef};

/// Where a harness keeps its detached instances for the one after it.
///
/// Only one harness uses a store's work at a time.
#[async_trait]
pub trait WorkStore: Send + Sync {
    async fn keep_instance(&self, instance: &KeptInstance) -> anyhow::Result<()>;

    /// Forgets an instance, with its calls and what was made for it.
    async fn forget_instance(&self, instance: &InstanceRef) -> anyhow::Result<()>;

    async fn keep_call(&self, instance: &InstanceRef, call: &CallInfo) -> anyhow::Result<()>;

    /// Records how the call `root` ended.
    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()>;

    /// Records how the call `root` ended, and removes the records it left: no
    /// harness is running them.
    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()>;

    /// Records that `made`, an instance named `name`, was made for a call into
    /// `instance`, and would be lost with the harness.
    async fn keep_made(
        &self,
        instance: &InstanceRef,
        made: InstanceId,
        name: &str,
    ) -> anyhow::Result<()>;

    /// Records that `made` is disposed.
    async fn forget_made(&self, made: InstanceId) -> anyhow::Result<()>;

    /// Forgets everything made for calls into `instance`.
    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()>;

    /// Returns what the last harness left, oldest first.
    async fn left(&self) -> anyhow::Result<Vec<Left>>;
}

/// A detached instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptInstance {
    pub instance: InstanceRef,
    pub owner: Principal,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// An instance a harness left when it stopped.
#[derive(Clone, Debug)]
pub struct Left {
    pub instance: KeptInstance,
    /// Its calls, oldest first, each with the records of its tree if it was
    /// still running.
    pub calls: Vec<(CallInfo, Vec<StoredRecord>)>,
    /// The names of the instances made for it, which are gone.
    pub made: Vec<String>,
}
