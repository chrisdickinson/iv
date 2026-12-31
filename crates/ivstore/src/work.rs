//! Postgres storage for detached instances.

use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ivagent::Side;
use ivagent::server::protocol::{CallInfo, InstanceRef};
use ivagent::server::{KeptInstance, Left, WorkStore};
use ivcore::{CallOutcome, InstanceId, RecordId, RecordState, StoredRecord};
use serde_json::Value;
use sqlx::PgConnection;
use sqlx::types::Json;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::PgStore;

/// How long to wait for the database to notice that the last server at the
/// address is gone.
const PATIENCE: Duration = Duration::from_secs(5);

/// The records of a call: its Root Frame, `$1`, and everything under it.
const TREE: &str = "with recursive tree as ( \
       select * from activation_records where id = $1 \
       union all \
       select r.* from activation_records r join tree on r.parent_id = tree.id \
     )";

/// The detached instances of the server at one address.
#[derive(Debug)]
pub struct PgWork {
    store: PgStore,
    address: String,
    /// The connection whose session holds the address.
    _claim: Mutex<PgConnection>,
}

impl PgStore {
    /// Returns the detached instances of the server at `address`, for this
    /// process alone while it runs. Returns `None` if another has them: one
    /// at the same address of another machine.
    pub async fn work(&self, address: &str) -> anyhow::Result<Option<PgWork>> {
        // Its session holds the lock, so it never returns to the pool.
        let mut claim = self.pool.acquire().await?.detach();
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            let claimed: bool =
                sqlx::query_scalar("select pg_try_advisory_lock(hashtextextended($1, 0))")
                    .bind(format!("ivsrv {address}"))
                    .fetch_one(&mut claim)
                    .await?;
            if claimed {
                return Ok(Some(PgWork {
                    store: self.clone(),
                    address: address.to_owned(),
                    _claim: Mutex::new(claim),
                }));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[derive(sqlx::FromRow)]
struct InstanceRow {
    name: String,
    owner: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct CallRow {
    root: Uuid,
    side: String,
    profile: String,
    session_id: Option<Uuid>,
    outcome: Option<Json<CallOutcome>>,
}

impl TryFrom<CallRow> for CallInfo {
    type Error = anyhow::Error;

    fn try_from(row: CallRow) -> anyhow::Result<Self> {
        Ok(Self {
            root: row.root.into(),
            side: serde_json::from_value(row.side.into())?,
            profile: row.profile,
            session: row.session_id.map(Into::into),
            outcome: row.outcome.map(|outcome| outcome.0),
        })
    }
}

#[derive(sqlx::FromRow)]
struct RecordRow {
    id: Uuid,
    parent_id: Option<Uuid>,
    patch: String,
    node: Option<String>,
    hook: Option<String>,
    image: Option<String>,
    session_id: Option<Uuid>,
    caller: Option<String>,
    owner: Option<String>,
    actor: Option<String>,
    input: Json<Value>,
    causes: Vec<Uuid>,
    via: Option<String>,
    state: RecordState,
}

impl TryFrom<RecordRow> for StoredRecord {
    type Error = anyhow::Error;

    fn try_from(row: RecordRow) -> anyhow::Result<Self> {
        Ok(Self {
            id: row.id.into(),
            parent: row.parent_id.map(Into::into),
            patch: row.patch.into(),
            node: row.node.map(Into::into),
            hook: row.hook.map(Into::into),
            image: row.image.map(|image| image.parse()).transpose()?,
            session: row.session_id.map(Into::into),
            caller: row.caller,
            owner: row.owner.map(Into::into),
            actor: row.actor.map(Into::into),
            input: row.input.0,
            causes: row.causes.into_iter().map(Into::into).collect(),
            via: row.via,
            state: row.state,
        })
    }
}

/// How a call's side is written, as clients write it.
fn side(side: Side) -> anyhow::Result<String> {
    Ok(serde_json::from_value(serde_json::to_value(side)?)?)
}

#[async_trait]
impl WorkStore for PgWork {
    async fn keep_instance(&self, instance: &KeptInstance) -> anyhow::Result<()> {
        sqlx::query(
            "insert into detached_instances (name, address, owner, created_at, expires_at) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(instance.instance.as_str())
        .bind(&self.address)
        .bind(instance.owner.as_str())
        .bind(instance.created_at)
        .bind(instance.expires_at)
        .execute(&self.store.pool)
        .await?;
        Ok(())
    }

    async fn forget_instance(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        sqlx::query("delete from detached_instances where name = $1")
            .bind(instance.as_str())
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }

    async fn keep_call(&self, instance: &InstanceRef, call: &CallInfo) -> anyhow::Result<()> {
        sqlx::query(
            "insert into detached_calls (root, instance, side, profile, session_id) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(call.root.as_uuid())
        .bind(instance.as_str())
        .bind(side(call.side)?)
        .bind(&call.profile)
        .bind(call.session.map(|session| session.as_uuid()))
        .execute(&self.store.pool)
        .await?;
        Ok(())
    }

    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        sqlx::query("update detached_calls set outcome = $2 where root = $1")
            .bind(root.as_uuid())
            .bind(Json(outcome))
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }

    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        let mut tx = self.store.pool.begin().await?;
        sqlx::query("update detached_calls set outcome = $2 where root = $1")
            .bind(root.as_uuid())
            .bind(Json(outcome))
            .execute(&mut *tx)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "{TREE}, gone as ( \
               delete from activation_records where id in (select id from tree) returning id \
             ) \
             insert into activation_events (record_id, kind) select id, 'abandoned' from gone"
        )))
        .bind(root.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn keep_made(
        &self,
        instance: &InstanceRef,
        made: InstanceId,
        name: &str,
    ) -> anyhow::Result<()> {
        sqlx::query("insert into detached_made (id, instance, name) values ($1, $2, $3)")
            .bind(made.as_uuid())
            .bind(instance.as_str())
            .bind(name)
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }

    async fn forget_made(&self, made: InstanceId) -> anyhow::Result<()> {
        sqlx::query("delete from detached_made where id = $1")
            .bind(made.as_uuid())
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }

    async fn left(&self) -> anyhow::Result<Vec<Left>> {
        let instances: Vec<InstanceRow> = sqlx::query_as(
            "select name, owner, created_at, expires_at from detached_instances \
             where address = $1 order by created_at",
        )
        .bind(&self.address)
        .fetch_all(&self.store.pool)
        .await?;
        let mut left = Vec::with_capacity(instances.len());
        for row in instances {
            let made: Vec<String> = sqlx::query_scalar(
                "select name from detached_made where instance = $1 order by id",
            )
            .bind(&row.name)
            .fetch_all(&self.store.pool)
            .await?;
            let rows: Vec<CallRow> = sqlx::query_as(
                "select root, side, profile, session_id, outcome from detached_calls \
                 where instance = $1 order by root",
            )
            .bind(&row.name)
            .fetch_all(&self.store.pool)
            .await?;
            let mut calls = Vec::with_capacity(rows.len());
            for row in rows {
                let call = CallInfo::try_from(row)?;
                let records = match call.outcome {
                    Some(_) => Vec::new(),
                    None => self.records(call.root).await?,
                };
                calls.push((call, records));
            }
            left.push(Left {
                instance: KeptInstance {
                    instance: row.name.into(),
                    owner: row.owner.into(),
                    created_at: row.created_at,
                    expires_at: row.expires_at,
                },
                calls,
                made,
            });
        }
        Ok(left)
    }

    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        sqlx::query("delete from detached_made where instance = $1")
            .bind(instance.as_str())
            .execute(&self.store.pool)
            .await?;
        Ok(())
    }
}

impl PgWork {
    /// Returns the records of the call `root`.
    async fn records(&self, root: RecordId) -> anyhow::Result<Vec<StoredRecord>> {
        let rows: Vec<RecordRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{TREE} select * from tree order by id"
        )))
        .bind(root.as_uuid())
        .fetch_all(&self.store.pool)
        .await?;
        rows.into_iter()
            .map(StoredRecord::try_from)
            .collect::<anyhow::Result<_>>()
            .with_context(|| format!("reading the records of call `{root}`"))
    }
}
