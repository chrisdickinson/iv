//! Postgres storage for instances, and for the servers that run them.
//!
//! A server is a row, which its heartbeat keeps fresh. Whatever a server
//! stores, it stores in a transaction that locks its row against being deleted
//! (see [`PgStore::begin`]). So deleting the row waits for what the server is
//! storing, and it can store nothing after that: whoever takes over its
//! instances has them to itself.
//!
//! What has to happen at some later time is a Graphile Worker job, which any
//! server on the database can do: closing an instance at its deadline, and
//! giving up on a server whose heartbeat stops putting that off.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use graphile_worker::{IntoTaskHandlerResult, TaskHandler, Worker, WorkerContext, WorkerOptions};
use ivagent::server::protocol::{CallInfo, Closed, InstanceRef, LoanAnswer, LoanCallId};
use ivagent::server::work::{
    ANSWERED, AskedCall, Due, ENDED, FOLLOWING, KeptInstance, KeptLoan, LeftCall, LoanCall,
    LoanState, PUBLISHED, Published, Said, closed, place,
};
use ivagent::server::{Lost, WorkStore};
use ivagent::{Lent, LentCall, Side};
use ivcore::{CallOutcome, InstanceId, Principal, RecordId, RecordState, SessionId, StoredRecord};
use ivllm::{ConversationId, ConversationStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection, Postgres, Transaction};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::{IDLE, PgStore};

/// How long a server is silent before the others suspect it's gone.
const SILENCE: Duration = Duration::from_secs(6);

/// How long a server that's suspected has to be heard from. A machine that was
/// asleep wakes with every server on it silent.
const BENEFIT: Duration = Duration::from_secs(4);

/// How long a heartbeat may take before it's tried again on a new connection.
const PULSE: Duration = Duration::from_secs(4);

/// How often a server looks for jobs that are due.
const POLL: Duration = Duration::from_secs(1);

/// How long a server doing a job is silent before another does it instead.
const STUCK: Duration = Duration::from_secs(30);

/// The advisory lock a server holds while it creates or updates Graphile
/// Worker's tables.
const WORKER_TABLES: i64 = 0x6976_0002;

/// The records of a call: its Root Frame, `$1`, and everything under it.
const TREE: &str = "with recursive tree as ( \
       select * from activation_records where id = $1 \
       union all \
       select r.* from activation_records r join tree on r.parent_id = tree.id \
     )";

/// The records of the calls that a server is running, or that one will go on
/// with, to begin a recursive query.
pub(crate) const KEPT: &str = "with recursive kept as ( \
       select root as id from instance_calls where outcome is null \
       union all \
       select r.id from activation_records r join kept on r.parent_id = kept.id \
     )";

const INSTANCE: &str = "select i.name, i.owner, i.created_at, i.expires_at, i.single, i.closing, \
       (select count(*) from instance_calls c \
        where c.instance = i.name and c.outcome is null) as running \
     from instances i";

/// Where a server is among those on a database.
#[derive(Clone, Debug)]
pub struct Place {
    /// The servers that take over each other's instances.
    pub pool: String,
    /// Where it listens, which another of the pool can't.
    pub address: String,
    /// The image it runs.
    pub image: String,
    /// How long an instance whose connection dropped is kept.
    pub grace: Duration,
}

/// A server's place in a Postgres database.
#[derive(Clone, Debug)]
pub struct PgWork {
    store: PgStore,
    id: Uuid,
    place: Arc<Place>,
    /// The heartbeat's own connection, so it doesn't wait for one behind
    /// everything else the server stores.
    pulse: Arc<Mutex<Option<PgConnection>>>,
    /// Stops doing jobs once it's true, or dropped.
    stopped: Arc<watch::Sender<bool>>,
}

// MARK: Jobs

/// What a job needs of the server doing it.
#[derive(Clone, Debug)]
struct Doing {
    store: PgStore,
    id: Uuid,
    place: Arc<Place>,
}

/// Closes an instance if its time is up.
#[derive(Deserialize, Serialize)]
struct CloseInstance {
    instance: String,
}

impl TaskHandler for CloseInstance {
    const IDENTIFIER: &'static str = "iv_close_instance";

    async fn run(self, ctx: WorkerContext) -> impl IntoTaskHandlerResult {
        let doing = ctx.get_ext::<Doing>().ok_or("no server")?;
        let closed = close_late(&doing.store, &self.instance).await;
        closed.map_err(|error| format!("{error:#}"))
    }
}

/// Gives up on a server if it's still silent. Each heartbeat puts it off.
#[derive(Deserialize, Serialize)]
struct RemoveServer {
    server: Uuid,
}

impl TaskHandler for RemoveServer {
    const IDENTIFIER: &'static str = "iv_remove_server";

    async fn run(self, ctx: WorkerContext) -> impl IntoTaskHandlerResult {
        let doing = ctx.get_ext::<Doing>().ok_or("no server")?;
        let removed = doing.remove_silent(self.server).await;
        removed.map_err(|error| format!("{error:#}"))
    }
}

/// Schedules `job` for `wait` from now, in place of the one with the same `key`.
async fn schedule<J: TaskHandler + Serialize>(
    connection: &mut PgConnection,
    job: &J,
    key: &str,
    wait: Duration,
) -> anyhow::Result<()> {
    sqlx::query(
        "select graphile_worker.add_job( \
           $1, $2::json, run_at => now() + make_interval(secs => $3), job_key => $4)",
    )
    .bind(J::IDENTIFIER)
    .bind(Json(job))
    .bind(wait.as_secs_f64())
    .bind(key)
    .execute(connection)
    .await?;
    Ok(())
}

async fn schedule_close(
    connection: &mut PgConnection,
    instance: &str,
    wait: Duration,
) -> anyhow::Result<()> {
    let key = format!("iv:instance:{instance}");
    let instance = instance.to_owned();
    schedule(connection, &CloseInstance { instance }, &key, wait).await
}

async fn schedule_removal(
    connection: &mut PgConnection,
    server: Uuid,
    wait: Duration,
) -> anyhow::Result<()> {
    let key = format!("iv:server:{server}");
    schedule(connection, &RemoveServer { server }, &key, wait).await
}

/// Closes an instance if its time is up.
async fn close_late(store: &PgStore, instance: &str) -> anyhow::Result<()> {
    let mut tx = store.begin().await?;
    let late: Option<bool> = sqlx::query_scalar(
        "select expires_at is not null from instances \
         where name = $1 and close_at <= now() for update",
    )
    .bind(instance)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(limited) = late else {
        // Its client came back.
        return Ok(());
    };
    let reason = match limited {
        true => Closed::Expired,
        false => Closed::Disconnected,
    };
    close(&mut tx, instance, reason).await?;
    tx.commit().await?;
    Ok(())
}

impl Doing {
    async fn remove_silent(&self, server: Uuid) -> anyhow::Result<()> {
        // Another may see that this one is silent.
        if server == self.id {
            let mut tx = self.store.begin().await?;
            schedule_removal(&mut tx, server, SILENCE).await?;
            tx.commit().await?;
            return Ok(());
        }
        tokio::time::sleep(BENEFIT).await;
        let mut tx = self.store.begin().await?;
        // It's not gone if this one was as silent itself.
        let silent: Option<bool> = sqlx::query_scalar(
            "select beat_at < now() - make_interval(secs => $3) and exists ( \
               select from servers own \
               where own.id = $2 and own.beat_at > now() - make_interval(secs => $3)) \
             from servers where id = $1 for update",
        )
        .bind(server)
        .bind(self.id)
        .bind(SILENCE.as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
        match silent {
            Some(true) => {
                remove(&mut tx, server, self.place.grace).await?;
                tracing::warn!(%server, "a server is gone, and leaves its instances to the others");
            }
            // If it's back, its next heartbeat puts this off again.
            Some(false) => schedule_removal(&mut tx, server, SILENCE).await?,
            None => {}
        }
        tx.commit().await?;
        Ok(())
    }
}

/// Removes a server, whose row `tx` has locked, leaving its instances to the
/// others. Its clients have `grace` to come back to one of those.
async fn remove(
    tx: &mut Transaction<'_, Postgres>,
    server: Uuid,
    grace: Duration,
) -> anyhow::Result<()> {
    let left: Vec<String> = sqlx::query_scalar(
        "update instances set holder = null, holder_server = null, \
           close_at = now() + make_interval(secs => $2) \
         where holder_server = $1 returning name",
    )
    .bind(server)
    .bind(grace.as_secs_f64())
    .fetch_all(&mut **tx)
    .await?;
    for instance in left {
        schedule_close(tx, &instance, grace).await?;
    }
    // What its tools had started, which nothing goes on with.
    sqlx::query(AssertSqlSafe(format!(
        "{KEPT}, gone as ( \
           delete from activation_records r \
           where r.server = $1 and not exists (select from kept where kept.id = r.id) \
           returning r.id \
         ), settled as ( \
           update conversations set status = $2, updated_at = now() \
           where status = $3 and record_id in (select id from gone) \
         ) \
         insert into activation_events (record_id, kind) select id, 'abandoned' from gone"
    )))
    .bind(server)
    .bind(ConversationStatus::Inactive)
    .bind(ConversationStatus::InProgress)
    .execute(&mut **tx)
    .await?;
    sqlx::query("delete from servers where id = $1")
        .bind(server)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Asks the server running an instance to close it, or removes one that has
/// none.
pub(crate) async fn close(
    tx: &mut Transaction<'_, Postgres>,
    instance: &str,
    reason: Closed,
) -> anyhow::Result<()> {
    let claimed: Option<bool> =
        sqlx::query_scalar("select server is not null from instances where name = $1 for update")
            .bind(instance)
            .fetch_optional(&mut **tx)
            .await?;
    match claimed {
        None => {}
        Some(true) => {
            sqlx::query("update instances set closing = coalesce(closing, $2) where name = $1")
                .bind(instance)
                .bind(written(reason)?)
                .execute(&mut **tx)
                .await?;
        }
        Some(false) => {
            forget(tx, instance).await?;
            let notice = closed(&instance.to_owned().into(), reason);
            publish(tx, instance, &[notice]).await?;
        }
    }
    Ok(())
}

/// Removes an instance, with its calls and what's left of them.
async fn forget(tx: &mut Transaction<'_, Postgres>, instance: &str) -> anyhow::Result<()> {
    let roots: Vec<Uuid> =
        sqlx::query_scalar("select root from instance_calls where instance = $1")
            .bind(instance)
            .fetch_all(&mut **tx)
            .await?;
    for root in roots {
        abandon(tx, root).await?;
    }
    sqlx::query("delete from instances where name = $1")
        .bind(instance)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Removes the records of the call `root`, which no server is running.
async fn abandon(tx: &mut Transaction<'_, Postgres>, root: Uuid) -> anyhow::Result<()> {
    sqlx::query(AssertSqlSafe(format!(
        "{TREE}, gone as ( \
           delete from activation_records where id in (select id from tree) returning id \
         ), settled as ( \
           update conversations set status = $2, updated_at = now() \
           where status = $3 and record_id in (select id from gone) \
         ) \
         insert into activation_events (record_id, kind) select id, 'abandoned' from gone"
    )))
    .bind(root)
    .bind(ConversationStatus::Inactive)
    .bind(ConversationStatus::InProgress)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn publish(
    connection: &mut PgConnection,
    instance: &str,
    notices: &[Value],
) -> anyhow::Result<()> {
    sqlx::query(
        "insert into instance_notices (instance, body) \
         select $1, body from unnest($2::jsonb[]) with ordinality as n (body, at) order by at",
    )
    .bind(instance)
    .bind(notices)
    .execute(&mut *connection)
    .await?;
    sqlx::query(
        "delete from instance_notices where created_at < now() - make_interval(secs => $1)",
    )
    .bind(PUBLISHED.as_secs_f64())
    .execute(connection)
    .await?;
    Ok(())
}

/// Records how the call `root` ended, unless that's known.
pub(crate) async fn end_call(
    connection: &mut PgConnection,
    root: Uuid,
    outcome: &CallOutcome,
) -> anyhow::Result<()> {
    let ended =
        sqlx::query("update instance_calls set outcome = $2 where root = $1 and outcome is null")
            .bind(root)
            .bind(Json(outcome))
            .execute(&mut *connection)
            .await?
            .rows_affected();
    if ended > 0 {
        sqlx::query("delete from instance_messages where root = $1")
            .bind(root)
            .execute(&mut *connection)
            .await?;
        // One made for the call goes soon after it.
        let single: Option<(String, DateTime<Utc>)> = sqlx::query_as(
            "update instances set expires_at = soon, close_at = soon \
             from (select i.name as made, \
                     least(i.expires_at, now() + make_interval(secs => $2)) as soon \
                   from instances i join instance_calls c on c.instance = i.name \
                   where c.root = $1 and i.single) as ending \
             where name = made returning name, expires_at",
        )
        .bind(root)
        .bind(ANSWERED.as_secs_f64())
        .fetch_optional(&mut *connection)
        .await?;
        if let Some((instance, until)) = single {
            let wait = (until - Utc::now()).to_std().unwrap_or_default();
            schedule_close(connection, &instance, wait).await?;
        }
    }
    Ok(())
}

// MARK: Rows

/// How an enum is written, as clients write it.
fn written(value: impl Serialize) -> anyhow::Result<String> {
    Ok(serde_json::from_value(serde_json::to_value(value)?)?)
}

#[derive(sqlx::FromRow)]
struct InstanceRow {
    name: String,
    owner: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    single: bool,
    closing: Option<String>,
    running: i64,
}

impl TryFrom<InstanceRow> for KeptInstance {
    type Error = anyhow::Error;

    fn try_from(row: InstanceRow) -> anyhow::Result<Self> {
        let closing = row
            .closing
            .map(|reason| serde_json::from_value(reason.into()));
        Ok(Self {
            instance: row.name.into(),
            owner: row.owner.into(),
            created_at: row.created_at,
            expires_at: row.expires_at,
            single: row.single,
            running: row.running.try_into()?,
            closing: closing.transpose()?,
        })
    }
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
            side: serde_json::from_value::<Side>(row.side.into())?,
            profile: row.profile,
            session: row.session_id.map(Into::into),
            outcome: row.outcome.map(|outcome| outcome.0),
        })
    }
}

#[derive(sqlx::FromRow)]
struct AskedRow {
    #[sqlx(flatten)]
    call: CallRow,
    hook: String,
    input: Json<Value>,
    caller: Option<String>,
    actor: String,
    started: bool,
    cancelled: bool,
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

// MARK: Servers

impl PgStore {
    /// Makes this process a server of `place`, once. From then on it stores
    /// only what a server that isn't given up on may, whatever it stores.
    pub async fn join(&self, place: Place) -> anyhow::Result<PgWork> {
        let id = Uuid::now_v7();
        let place = Arc::new(place);
        let doing = Doing {
            store: self.clone(),
            id,
            place: place.clone(),
        };
        let worker = self.worker(doing.clone()).await;
        let worker = worker.context("starting its jobs")?;

        let mut tx = self.pool.begin().await?;
        // This one has their address, so they're gone.
        let gone: Vec<Uuid> = sqlx::query_scalar(
            "select id from servers where pool = $1 and address = $2 for update",
        )
        .bind(&place.pool)
        .bind(&place.address)
        .fetch_all(&mut *tx)
        .await?;
        for server in gone {
            remove(&mut tx, server, place.grace).await?;
        }
        sqlx::query("insert into servers (id, pool, address, image) values ($1, $2, $3, $4)")
            .bind(id)
            .bind(&place.pool)
            .bind(&place.address)
            .bind(&place.image)
            .execute(&mut *tx)
            .await?;
        schedule_removal(&mut tx, id, SILENCE).await?;
        tx.commit().await?;
        anyhow::ensure!(
            self.server.set(id).is_ok(),
            "this process is a server already"
        );

        let stopped = watch::Sender::new(false);
        tokio::spawn(self.clone().work(worker, doing, stopped.subscribe()));
        Ok(PgWork {
            store: self.clone(),
            id,
            place,
            pulse: Arc::default(),
            stopped: Arc::new(stopped),
        })
    }

    /// Does jobs until it's `stopped`. A worker ends when it can't reach the
    /// database, so this starts another once it can.
    async fn work(self, worker: Worker, doing: Doing, mut stopped: watch::Receiver<bool>) {
        let mut worker = Some(worker);
        while !*stopped.borrow() && stopped.has_changed().is_ok() {
            let current = match worker.take() {
                Some(worker) => worker,
                None => match self.worker(doing.clone()).await {
                    Ok(worker) => {
                        tracing::info!("doing jobs again");
                        worker
                    }
                    Err(_) => {
                        tokio::time::sleep(POLL).await;
                        continue;
                    }
                },
            };
            let mut running = std::pin::pin!(current.run());
            let ended = tokio::select! {
                ended = &mut running => ended,
                // Or dropped, which is an error.
                () = async { drop(stopped.wait_for(|stopped| *stopped).await) } => {
                    current.request_shutdown();
                    running.await
                }
            };
            if let Err(error) = ended {
                tracing::warn!("couldn't go on doing jobs: {error}");
                tokio::time::sleep(POLL).await;
            }
        }
    }

    /// Returns what does the jobs that are due. It polls for them: they're
    /// for some time from now, so there's nothing to be notified of.
    async fn worker(&self, doing: Doing) -> anyhow::Result<Worker> {
        // Its session holds the lock, so it never returns to the pool.
        let mut alone = self.pool.acquire().await?.detach();
        sqlx::query("select pg_advisory_lock($1)")
            .bind(WORKER_TABLES)
            .execute(&mut alone)
            .await?;
        let worker = WorkerOptions::default()
            .pg_pool(self.pool.clone())
            .concurrency(2)
            .poll_interval(POLL)
            .use_notification_delivery(false)
            .listen_os_shutdown_signals(false)
            .heartbeat_interval(STUCK / 3)
            .sweep_interval(STUCK / 3)
            .sweep_threshold(STUCK)
            .recovery_delay(Duration::ZERO)
            .add_extension(doing)
            .define_job::<CloseInstance>()
            .define_job::<RemoveServer>()
            .init()
            .await?;
        alone.close().await?;
        Ok(worker)
    }

    /// Begins to store something. If this process is a server, that fails with
    /// [`Lost`] once the others have given up on it, and they can't until it's
    /// stored.
    pub(crate) async fn begin(&self) -> anyhow::Result<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        if let Some(server) = self.server.get() {
            let there: Option<i32> =
                sqlx::query_scalar("select 1 from servers where id = $1 for key share")
                    .bind(server)
                    .fetch_optional(&mut *tx)
                    .await?;
            there.ok_or(Lost)?;
        }
        Ok(tx)
    }
}

impl PgWork {
    /// Returns the instances of the pool that `which` says, where `by` is `$1`.
    async fn select(
        &self,
        which: &str,
        by: impl Into<Bound<'_>>,
    ) -> anyhow::Result<Vec<KeptInstance>> {
        let query = sqlx::query_as::<_, InstanceRow>(AssertSqlSafe(format!(
            "{INSTANCE} where i.pool = $2 and {which} order by i.created_at, i.name"
        )));
        let query = match by.into() {
            Bound::Text(text) => query.bind(text),
            Bound::Id(id) => query.bind(id),
        };
        let query = query.bind(&self.place.pool);
        let rows = query.fetch_all(&self.store.pool).await?;
        rows.into_iter().map(KeptInstance::try_from).collect()
    }

    /// Returns the records of the call `root`.
    async fn records(&self, root: RecordId) -> anyhow::Result<Vec<StoredRecord>> {
        let rows: Vec<RecordRow> = sqlx::query_as(AssertSqlSafe(format!(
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

/// What a query is for.
enum Bound<'a> {
    Text(&'a str),
    Id(Uuid),
}

impl<'a> From<&'a str> for Bound<'a> {
    fn from(text: &'a str) -> Self {
        Self::Text(text)
    }
}

impl From<Uuid> for Bound<'_> {
    fn from(id: Uuid) -> Self {
        Self::Id(id)
    }
}

#[async_trait]
impl WorkStore for PgWork {
    fn outlasts(&self) -> bool {
        true
    }

    async fn beat(&self) -> anyhow::Result<()> {
        let mut pulse = self.pulse.lock().await;
        // Dropped unless it works, since it may be to a database that's gone.
        let connection = pulse.take();
        let beating = async {
            let mut connection = match connection {
                Some(connection) => connection,
                None => {
                    let options = self.store.pool.connect_options();
                    let mut connection = PgConnection::connect_with(&options).await?;
                    connection.execute(IDLE).await?;
                    connection
                }
            };
            let mut tx = connection.begin().await?;
            let there = sqlx::query("update servers set beat_at = now() where id = $1")
                .bind(self.id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if there == 0 {
                return Err(Lost.into());
            }
            schedule_removal(&mut tx, self.id, SILENCE).await?;
            tx.commit().await?;
            anyhow::Ok(connection)
        };
        let beaten = tokio::time::timeout(PULSE, beating).await;
        *pulse = Some(beaten.context("the database is slow to answer")??);
        Ok(())
    }

    async fn leave(&self) -> anyhow::Result<()> {
        self.stopped.send_replace(true);
        let mut tx = self.store.pool.begin().await?;
        let there: Option<Uuid> =
            sqlx::query_scalar("select id from servers where id = $1 for update")
                .bind(self.id)
                .fetch_optional(&mut *tx)
                .await?;
        if there.is_some() {
            remove(&mut tx, self.id, self.place.grace).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn keep(
        &self,
        instance: &KeptInstance,
        holder: Uuid,
        loans: &[KeptLoan],
    ) -> anyhow::Result<()> {
        let held = instance.expires_at.is_none();
        let mut tx = self.store.begin().await?;
        sqlx::query(
            "insert into instances \
               (name, pool, image, server, owner, created_at, expires_at, close_at, \
                holder, holder_server, single) \
             values ($1, $2, $3, $4, $5, $6, $7, $7, $8, $9, $10)",
        )
        .bind(instance.instance.as_str())
        .bind(&self.place.pool)
        .bind(&self.place.image)
        .bind(self.id)
        .bind(instance.owner.as_str())
        .bind(instance.created_at)
        .bind(instance.expires_at)
        .bind(held.then_some(holder))
        .bind(held.then_some(self.id))
        .bind(instance.single)
        .execute(&mut *tx)
        .await?;
        for KeptLoan {
            input,
            lent,
            secret,
        } in loans
        {
            sqlx::query(
                "insert into instance_loans (instance, input, lent, secret) \
                 values ($1, $2, $3, $4)",
            )
            .bind(instance.instance.as_str())
            .bind(input)
            .bind(Json(lent))
            .bind(secret)
            .execute(&mut *tx)
            .await?;
        }
        if let Some(expires_at) = instance.expires_at {
            let limit = (expires_at - Utc::now()).to_std().unwrap_or_default();
            schedule_close(&mut tx, instance.instance.as_str(), limit).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn instance(&self, instance: &InstanceRef) -> anyhow::Result<Option<KeptInstance>> {
        let which = "i.name = $1 and i.closing is null";
        Ok(self.select(which, instance.as_str()).await?.pop())
    }

    async fn instances(&self, owner: &Principal) -> anyhow::Result<Vec<KeptInstance>> {
        self.select("i.owner = $1 and i.closing is null", owner.as_str())
            .await
    }

    async fn hold(&self, instance: &InstanceRef, holder: Uuid) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let held = sqlx::query(
            "update instances set \
               holder = case when expires_at is null then $2 end, \
               holder_server = case when expires_at is null then $3 end, \
               close_at = expires_at \
             where name = $1 and closing is null",
        )
        .bind(instance.as_str())
        .bind(holder)
        .bind(self.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(held > 0)
    }

    async fn release(&self, holder: Uuid, dropped: bool) -> anyhow::Result<()> {
        let grace = self.place.grace;
        let mut tx = self.store.begin().await?;
        let released: Vec<String> = sqlx::query_scalar(
            "update instances set holder = null, holder_server = null, \
               close_at = now() + make_interval(secs => $2) \
             where holder = $1 returning name",
        )
        .bind(holder)
        .bind(grace.as_secs_f64())
        .fetch_all(&mut *tx)
        .await?;
        for instance in released {
            if dropped {
                schedule_close(&mut tx, &instance, grace).await?;
            } else {
                close(&mut tx, &instance, Closed::Disconnected).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn close(&self, instance: &InstanceRef, reason: Closed) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        close(&mut tx, instance.as_str(), reason).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn forget(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        forget(&mut tx, instance.as_str()).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn claim(&self) -> anyhow::Result<Vec<KeptInstance>> {
        let late: Vec<String> = sqlx::query_scalar(
            "select name from instances \
             where pool = $1 and server is null and close_at <= now()",
        )
        .bind(&self.place.pool)
        .fetch_all(&self.store.pool)
        .await?;
        for instance in late {
            // Its job would, but then it might be claimed first.
            close_late(&self.store, &instance).await?;
        }
        let unclaimed: Vec<(String, String)> =
            sqlx::query_as("select name, image from instances where pool = $1 and server is null")
                .bind(&self.place.pool)
                .fetch_all(&self.store.pool)
                .await?;
        if !unclaimed.is_empty() {
            let servers: Vec<(Uuid, String)> = sqlx::query_as(
                "select id, image from servers \
                 where pool = $1 and beat_at > now() - make_interval(secs => $2)",
            )
            .bind(&self.place.pool)
            .bind(SILENCE.as_secs_f64())
            .fetch_all(&self.store.pool)
            .await?;
            let falls_here = |(name, image): &(String, String)| {
                // One of another image can't go on with its calls, though it can
                // take new ones.
                let mut able: Vec<Uuid> = servers
                    .iter()
                    .filter(|(_, runs)| runs == image)
                    .map(|(id, _)| *id)
                    .collect();
                if able.is_empty() {
                    able = servers.iter().map(|(id, _)| *id).collect();
                }
                place(&name.clone().into(), able) == Some(self.id)
            };
            let own = unclaimed.into_iter().filter(falls_here);
            let own: Vec<String> = own.map(|(name, _)| name).collect();
            let mut tx = self.store.begin().await?;
            sqlx::query(
                "update instances set server = $1, image = $2 \
                 where name = any($3) and server is null",
            )
            .bind(self.id)
            .bind(&self.place.image)
            .bind(own)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        self.select("i.server = $1", self.id).await
    }

    async fn discard(&self) -> anyhow::Result<usize> {
        let mut tx = self.store.begin().await?;
        let left: Vec<String> = sqlx::query_scalar(
            "select name from instances where pool = $1 and server is null for update",
        )
        .bind(&self.place.pool)
        .fetch_all(&mut *tx)
        .await?;
        for instance in &left {
            close(&mut tx, instance, Closed::Asked).await?;
        }
        tx.commit().await?;
        Ok(left.len())
    }

    async fn ask(&self, instance: &InstanceRef, call: &AskedCall) -> anyhow::Result<bool> {
        let AskedCall {
            info,
            hook,
            input,
            caller,
            actor,
        } = call;
        let mut tx = self.store.begin().await?;
        let asked = sqlx::query(
            "insert into instance_calls \
               (root, instance, side, profile, hook, input, session_id, caller, actor) \
             select $1, name, $3, $4, $5, $6, $7, $8, $9 from instances \
             where name = $2 and closing is null for key share",
        )
        .bind(info.root.as_uuid())
        .bind(instance.as_str())
        .bind(written(info.side)?)
        .bind(&info.profile)
        .bind(hook.as_str())
        .bind(Json(input))
        .bind(info.session.map(|session| session.as_uuid()))
        .bind(caller)
        .bind(actor.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(asked > 0)
    }

    async fn calls(&self, instance: &InstanceRef) -> anyhow::Result<Vec<CallInfo>> {
        let rows: Vec<CallRow> = sqlx::query_as(
            "select root, side, profile, session_id, outcome from instance_calls \
             where instance = $1 and (outcome is null or root in ( \
               select root from instance_calls \
               where instance = $1 and outcome is not null order by root desc limit $2)) \
             order by root",
        )
        .bind(instance.as_str())
        .bind(i64::try_from(ENDED)?)
        .fetch_all(&self.store.pool)
        .await?;
        rows.into_iter().map(CallInfo::try_from).collect()
    }

    async fn call(&self, root: RecordId) -> anyhow::Result<Option<LeftCall>> {
        let row: Option<AskedRow> = sqlx::query_as("select * from instance_calls where root = $1")
            .bind(root.as_uuid())
            .fetch_optional(&self.store.pool)
            .await?;
        let Some(row) = row else { return Ok(None) };
        let records = match row.started {
            true => Some(self.records(root).await?),
            false => None,
        };
        Ok(Some(LeftCall {
            asked: AskedCall {
                info: row.call.try_into()?,
                hook: row.hook.into(),
                input: row.input.0,
                caller: row.caller,
                actor: row.actor.into(),
            },
            cancelled: row.cancelled,
            records,
        }))
    }

    async fn end_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        end_call(&mut tx, root.as_uuid(), outcome).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn abandon_call(&self, root: RecordId, outcome: &CallOutcome) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        end_call(&mut tx, root.as_uuid(), outcome).await?;
        abandon(&mut tx, root.as_uuid()).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn cancel(&self, instance: &InstanceRef, root: RecordId) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let cancelled = sqlx::query(
            "update instance_calls set cancelled = true where root = $1 and instance = $2",
        )
        .bind(root.as_uuid())
        .bind(instance.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(cancelled > 0)
    }

    async fn say(
        &self,
        instance: &InstanceRef,
        root: RecordId,
        text: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        // Locked, so the call doesn't end without this.
        let said = sqlx::query(
            "insert into instance_messages (root, body) \
             select root, $3 from instance_calls \
             where root = $1 and instance = $2 and outcome is null for share",
        )
        .bind(root.as_uuid())
        .bind(instance.as_str())
        .bind(text)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(said > 0)
    }

    async fn answering(&self, session: SessionId) -> anyhow::Result<bool> {
        let answering = sqlx::query_scalar(
            "select exists (select from instance_calls where session_id = $1 and outcome is null)",
        )
        .bind(session.as_uuid())
        .fetch_one(&self.store.pool)
        .await?;
        Ok(answering)
    }

    async fn due(&self) -> anyhow::Result<Due> {
        let instances: Vec<(String, Option<String>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "select i.name, i.closing, \
               (select max(f.since) from instance_followers f \
                where f.instance = i.name and f.asked_at > now() - make_interval(secs => $2)) \
             from instances i where i.server = $1",
        )
        .bind(self.id)
        .bind(FOLLOWING.as_secs_f64())
        .fetch_all(&self.store.pool)
        .await?;
        let mut due = Due::default();
        if instances.is_empty() {
            return Ok(due);
        }
        let mut names = Vec::with_capacity(instances.len());
        for (name, closing, followed) in instances {
            if let Some(reason) = closing {
                let reason = serde_json::from_value(reason.into())?;
                due.closing.push((name.clone().into(), reason));
            }
            due.followed
                .extend(followed.map(|since| (name.clone().into(), since)));
            names.push(name);
        }
        let calls: Vec<(String, Uuid, bool)> = sqlx::query_as(
            "select instance, root, cancelled from instance_calls \
             where instance = any($1) and outcome is null order by root",
        )
        .bind(&names)
        .fetch_all(&self.store.pool)
        .await?;
        if calls.is_empty() {
            return Ok(due);
        }
        let instance_of: HashMap<Uuid, &String> =
            calls.iter().map(|(name, root, _)| (*root, name)).collect();
        let roots: Vec<Uuid> = instance_of.keys().copied().collect();
        let said: Vec<(i64, Uuid, String)> = sqlx::query_as(
            "select id, root, body from instance_messages where root = any($1) order by id",
        )
        .bind(roots)
        .fetch_all(&self.store.pool)
        .await?;
        due.said = said
            .into_iter()
            .map(|(id, root, text)| Said {
                id,
                instance: instance_of[&root].clone().into(),
                root: root.into(),
                text,
            })
            .collect();
        due.calls = calls
            .into_iter()
            .map(|(name, root, cancelled)| (name.into(), root.into(), cancelled))
            .collect();
        Ok(due)
    }

    async fn loans(&self, instance: &InstanceRef) -> anyhow::Result<Vec<KeptLoan>> {
        let loans: Vec<(String, Json<Lent>, String)> = sqlx::query_as(
            "select input, lent, secret from instance_loans where instance = $1 order by input",
        )
        .bind(instance.as_str())
        .fetch_all(&self.store.pool)
        .await?;
        let loans = loans.into_iter().map(|(input, lent, secret)| KeptLoan {
            input,
            lent: lent.0,
            secret,
        });
        Ok(loans.collect())
    }

    async fn lend(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        why: &str,
    ) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let lent =
            sqlx::query("update instance_loans set lender = $3 where instance = $1 and input = $2")
                .bind(instance.as_str())
                .bind(input)
                .bind(lender)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        sqlx::query(
            "update loan_calls set answer = $4 \
             where instance = $1 and input = $2 and taken_by <> $3 and answer is null",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(lender)
        .bind(Json(LoanAnswer::Error(why.to_owned())))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(lent > 0)
    }

    async fn lent(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
    ) -> anyhow::Result<Option<Vec<LoanCall>>> {
        // One row without a call, if there's none.
        let rows: Vec<(Option<Uuid>, Option<Json<LentCall>>)> = sqlx::query_as(
            "select c.id, c.call from instance_loans l \
             left join loan_calls c \
               on c.instance = l.instance and c.input = l.input and c.answer is null \
             where l.instance = $1 and l.input = $2 and l.lender = $3 order by c.id",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(lender)
        .fetch_all(&self.store.pool)
        .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let calls = rows.into_iter().filter_map(|(id, call)| {
            let (id, call) = (id?, call?.0);
            Some(LoanCall { id, call })
        });
        Ok(Some(calls.collect()))
    }

    async fn take(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        calls: &[LoanCallId],
    ) -> anyhow::Result<Vec<LoanCallId>> {
        let mut tx = self.store.begin().await?;
        // Locked, so another can't begin to lend it meanwhile.
        let lends: Option<i32> = sqlx::query_scalar(
            "select 1 from instance_loans \
             where instance = $1 and input = $2 and lender = $3 for share",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(lender)
        .fetch_optional(&mut *tx)
        .await?;
        if lends.is_none() {
            return Ok(Vec::new());
        }
        let taken = sqlx::query_scalar(
            "update loan_calls set taken_by = $3, seen_at = now() \
             where instance = $1 and input = $2 and id = any($4) and answer is null \
               and (taken_by is null or taken_by = $3) \
             returning id",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(lender)
        .bind(calls)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(taken)
    }

    async fn answer(
        &self,
        instance: &InstanceRef,
        input: &str,
        lender: Uuid,
        call: LoanCallId,
        answer: &LoanAnswer,
    ) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let answered = sqlx::query(
            "update loan_calls set answer = $5 \
             where instance = $1 and input = $2 and taken_by = $3 and id = $4 \
               and answer is null",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(lender)
        .bind(call)
        .bind(Json(answer))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(answered > 0)
    }

    async fn ask_lender(
        &self,
        instance: &InstanceRef,
        input: &str,
        call: &LoanCall,
    ) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let asked = sqlx::query(
            "insert into loan_calls (id, instance, input, call) \
             select $3, instance, input, $4 from instance_loans \
             where instance = $1 and input = $2 for key share",
        )
        .bind(instance.as_str())
        .bind(input)
        .bind(call.id)
        .bind(Json(&call.call))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(asked > 0)
    }

    async fn loan_call(&self, call: LoanCallId) -> anyhow::Result<Option<LoanState>> {
        let row: Option<(Option<DateTime<Utc>>, Option<Json<LoanAnswer>>)> =
            sqlx::query_as("select seen_at, answer from loan_calls where id = $1")
                .bind(call)
                .fetch_optional(&self.store.pool)
                .await?;
        Ok(row.map(|row| match row {
            (_, Some(answer)) => LoanState::Answered(answer.0),
            (Some(seen_at), None) => LoanState::Taken(seen_at),
            (None, None) => LoanState::Waiting,
        }))
    }

    async fn withdraw(&self, call: LoanCallId, waiting: bool) -> anyhow::Result<bool> {
        let mut tx = self.store.begin().await?;
        let withdrawn = sqlx::query(
            "delete from loan_calls where id = $1 \
               and (not $2 or (taken_by is null and answer is null))",
        )
        .bind(call)
        .bind(waiting)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(withdrawn > 0)
    }

    async fn withdraw_all(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        sqlx::query("delete from loan_calls where instance = $1")
            .bind(instance.as_str())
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
        let mut tx = self.store.begin().await?;
        sqlx::query("insert into instance_made (id, instance, name) values ($1, $2, $3)")
            .bind(made.as_uuid())
            .bind(instance.as_str())
            .bind(name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn forget_made(&self, made: InstanceId) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        sqlx::query("delete from instance_made where id = $1")
            .bind(made.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn made(&self, instance: &InstanceRef) -> anyhow::Result<Vec<String>> {
        let made =
            sqlx::query_scalar("select name from instance_made where instance = $1 order by id");
        Ok(made
            .bind(instance.as_str())
            .fetch_all(&self.store.pool)
            .await?)
    }

    async fn forget_all_made(&self, instance: &InstanceRef) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        sqlx::query("delete from instance_made where instance = $1")
            .bind(instance.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn keep_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        // One that a session continues moves to the instance it's in now.
        sqlx::query(
            "insert into instance_conversations (conversation_id, instance) \
             select $1, name from instances where name = $2 \
             on conflict (conversation_id) do update set instance = excluded.instance",
        )
        .bind(conversation.as_uuid())
        .bind(instance.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn has_conversation(
        &self,
        instance: &InstanceRef,
        conversation: ConversationId,
    ) -> anyhow::Result<bool> {
        let has = sqlx::query_scalar(
            "select exists (select from instance_conversations \
               where conversation_id = $1 and instance = $2)",
        )
        .bind(conversation.as_uuid())
        .bind(instance.as_str())
        .fetch_one(&self.store.pool)
        .await?;
        Ok(has)
    }

    async fn follow(&self, instance: &InstanceRef, new: bool) -> anyhow::Result<i64> {
        let mut tx = self.store.begin().await?;
        sqlx::query(
            "insert into instance_followers as f (instance, server) \
             select name, $2 from instances where name = $1 \
             on conflict (instance, server) do update set asked_at = now(), \
               since = case when $3 then now() else f.since end",
        )
        .bind(instance.as_str())
        .bind(self.id)
        .bind(new)
        .execute(&mut *tx)
        .await?;
        let last = sqlx::query_scalar(
            "select coalesce(max(id), 0) from instance_notices where instance = $1",
        )
        .bind(instance.as_str())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(last)
    }

    async fn publish(&self, instance: &InstanceRef, notices: Vec<Value>) -> anyhow::Result<()> {
        let mut tx = self.store.begin().await?;
        publish(&mut tx, instance.as_str(), &notices).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn published(&self, instance: &InstanceRef, after: i64) -> anyhow::Result<Published> {
        // First, so what's published before it's gone isn't missed.
        let there: bool =
            sqlx::query_scalar("select exists (select from instances where name = $1)")
                .bind(instance.as_str())
                .fetch_one(&self.store.pool)
                .await?;
        let notices: Vec<(i64, Json<Value>)> = sqlx::query_as(
            "select id, body from instance_notices where instance = $1 and id > $2 order by id",
        )
        .bind(instance.as_str())
        .bind(after)
        .fetch_all(&self.store.pool)
        .await?;
        Ok(Published {
            notices: notices
                .into_iter()
                .map(|(at, notice)| (at, notice.0))
                .collect(),
            gone: !there,
        })
    }
}
