//! Calls as MCP tasks. A task is a call in an instance that the
//! [`WorkStore`](super::WorkStore) has, so any server can say how it's going,
//! whichever runs it.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use ivcore::{CallOutcome, RecordId};
use serde_json::{Value, json};

use crate::address::Side;
use crate::mcp::RpcError;

use super::access::Access;
use super::exports::{answer, continues};
use super::host::{failed, invalid};
use super::protocol::{CallInfo, InstanceRef};
use super::work::KeptInstance;

/// How often a client is to ask how a task is going, in milliseconds.
const POLL: u64 = 1000;

/// Names a call to clients: the instance, and the call's Root Frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TaskId {
    pub(super) instance: InstanceRef,
    pub(super) root: RecordId,
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.instance, self.root)
    }
}

impl FromStr for TaskId {
    type Err = RpcError;

    fn from_str(id: &str) -> Result<Self, RpcError> {
        let parts = id.rsplit_once('.');
        let parts = parts.and_then(|(instance, root)| {
            Some(Self {
                instance: instance.to_owned().into(),
                root: root.parse().ok()?,
            })
        });
        parts.ok_or_else(|| no_task(id))
    }
}

fn no_task(id: impl fmt::Display) -> RpcError {
    invalid(format!("no task `{id}`"))
}

/// Writes tasks as MCP has them.
pub(super) struct Task;

impl Task {
    /// Returns a task that's running.
    pub(super) fn working(id: &TaskId, kept: &KeptInstance) -> Value {
        // The id says when it was asked for.
        let asked = id.root.as_uuid().get_timestamp();
        let created = asked
            .and_then(|asked| {
                let (seconds, nanos) = asked.to_unix();
                DateTime::from_timestamp(seconds.try_into().ok()?, nanos)
            })
            .unwrap_or(kept.created_at);
        let limit = kept.expires_at;
        json!({
            "taskId": id.to_string(),
            "status": "working",
            "createdAt": created,
            "lastUpdatedAt": Utc::now(),
            "ttlMs": limit.map(|limit| (limit - created).num_milliseconds()),
            "pollIntervalMs": POLL,
        })
    }
}

impl Access {
    /// Answers a `tasks/…` request.
    pub(super) async fn task_request(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let id = || params["taskId"].as_str().unwrap_or_default().parse();
        match method {
            "tasks/get" => self.task(&id()?).await,
            "tasks/cancel" => {
                let TaskId { instance, root } = id()?;
                self.cancel(&instance, root).await?;
                Ok(json!({}))
            }
            // No task asks for anything, so whatever this answers is ignored.
            "tasks/update" => self.task(&id()?).await.map(|_| json!({})),
            _ => Err(RpcError::new(-32601, format!("`{method}` isn't supported"))),
        }
    }

    async fn task(&self, id: &TaskId) -> Result<Value, RpcError> {
        // A call that ends brings its instance's limit closer, so they're read in
        // this order: one that's ended comes with the limit it has now.
        let work = &self.host.options.work;
        let calls = work.calls(&id.instance).await.map_err(failed)?;
        // It's only told to the owner.
        let kept = self.find(&id.instance).await;
        let kept = kept.map_err(|error| match error.code {
            -32602 => no_task(id),
            _ => error,
        })?;
        let call = calls.into_iter().find(|call| call.root == id.root);
        let CallInfo {
            side,
            profile,
            session,
            outcome,
            ..
        } = call.ok_or_else(|| no_task(id))?;
        let mut task = Task::working(id, &kept);
        match outcome {
            None => {}
            Some(CallOutcome::Cancelled) => task["status"] = json!("cancelled"),
            Some(outcome) => {
                let mut signed = None;
                if let (Some(session), Side::Image) = (session, side)
                    && let Some(call) = work.call(id.root).await.map_err(failed)?
                    && let Some(patch) = self.describe().image_profiles.get(&profile)
                    && continues(patch, &call.asked.hook)
                {
                    signed = Some(self.sign(session).await?);
                }
                let mut result = answer(&profile, outcome, signed);
                result["resultType"] = json!("complete");
                task["status"] = json!("completed");
                task["result"] = result;
            }
        }
        Ok(task)
    }
}
