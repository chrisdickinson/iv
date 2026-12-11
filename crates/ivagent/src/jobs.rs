//! Jobs: tool invocations an agent's model stopped waiting on.
//!
//! Every invocation of a tool that can yield runs as a job from the start.
//! The Facilitator waits on it until it finishes or something detaches it:
//! the tool's yield deadline, or anyone holding the [`Job`] (a TUI key, an
//! output rule). Detaching changes only who's waiting. The work keeps
//! running, and its output keeps accumulating, so nothing restarts and
//! nothing is lost. The model gets a placeholder result naming the job and
//! hears about its end in a later message, or through `job_wait`.
//!
//! A conversation's jobs live as long as its Facilitator's run: dropping
//! [`Jobs`] aborts whatever is still running (a `command`'s process is
//! killed on drop).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ivcore::schema::Kind;
use ivcore::{ActionContext, Schema};
use ivllm::ToolDefinition;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio::task::AbortHandle;

use crate::world::ToolImpl;

tokio::task_local! {
    static OUTPUT: Arc<Output>;
}

/// Returns the output sink of the job the current task runs, if any. Tools
/// that produce output over time (e.g. `command`) write to it as they go, so
/// a detached job's progress can be read before it ends.
pub fn output() -> Option<Arc<Output>> {
    OUTPUT.try_with(Arc::clone).ok()
}

/// What a job has written so far.
// TODO: spill to `$IV_STATE_DIR/jobs/<id>.log` past a threshold, so a dev
// server's output doesn't grow without bound in memory.
#[derive(Debug, Default)]
pub struct Output {
    bytes: Mutex<Vec<u8>>,
}

impl Output {
    pub fn write(&self, bytes: &[u8]) {
        self.lock().extend_from_slice(bytes);
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns up to `limit` bytes from `offset`, as text.
    pub fn read(&self, offset: usize, limit: usize) -> String {
        let bytes = self.lock();
        let start = offset.min(bytes.len());
        let end = start.saturating_add(limit).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    }

    /// Returns the last `limit` bytes, as text.
    pub fn tail(&self, limit: usize) -> String {
        let bytes = self.lock();
        String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(limit)..]).into_owned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// How a job ended.
#[derive(Clone, Debug)]
pub enum Outcome {
    Returned(Value),
    Failed(String),
    Cancelled,
}

/// A running or finished invocation.
#[derive(Debug)]
pub struct Job {
    pub id: String,
    /// The tool's name as the model called it.
    pub tool: String,
    pub started: Instant,
    pub output: Arc<Output>,
    outcome: watch::Sender<Option<Outcome>>,
    detached: watch::Sender<bool>,
    /// Whether the model has been told how the job ended.
    announced: AtomicBool,
    task: Mutex<Option<AbortHandle>>,
}

impl Job {
    /// Stops waiting on the job, if anyone is: the caller gets a placeholder
    /// and the job keeps running.
    pub fn detach(&self) {
        self.detached.send_replace(true);
    }

    pub fn is_detached(&self) -> bool {
        *self.detached.borrow()
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }

    /// Aborts the job if it's still running.
    pub fn cancel(&self) {
        if let Some(task) = self.lock_task().take() {
            task.abort();
        }
        self.outcome.send_if_modified(|outcome| {
            outcome.is_none() && {
                *outcome = Some(Outcome::Cancelled);
                true
            }
        });
    }

    /// Waits for the job to end.
    pub async fn finished(&self) -> Outcome {
        let mut outcome = self.outcome.subscribe();
        let ended = outcome
            .wait_for(Option::is_some)
            .await
            .expect("the job holds the sender");
        ended.clone().expect("waited for an outcome")
    }

    /// Marks the job's end as told to the model, returning whether it
    /// already was.
    fn announce(&self) -> bool {
        self.announced.swap(true, Ordering::SeqCst)
    }

    /// Whether the job ended without the model being told.
    fn unseen(&self) -> bool {
        self.outcome().is_some() && !self.announced.load(Ordering::SeqCst)
    }

    /// `{id, tool, status, elapsed_secs, output_bytes}`, for the model.
    pub fn summary(&self) -> Value {
        let status = match self.outcome() {
            None => "running",
            Some(Outcome::Returned(_)) => "returned",
            Some(Outcome::Failed(_)) => "failed",
            Some(Outcome::Cancelled) => "cancelled",
        };
        json!({
            "id": self.id,
            "tool": self.tool,
            "status": status,
            "elapsed_secs": self.started.elapsed().as_secs(),
            "output_bytes": self.output.len(),
        })
    }

    fn lock_task(&self) -> std::sync::MutexGuard<'_, Option<AbortHandle>> {
        self.task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What came of waiting on an invocation.
pub enum Ran {
    /// It ended while the caller waited.
    Done(anyhow::Result<Value>),
    /// It was detached, and is still running.
    Detached(Arc<Job>),
}

/// A conversation's jobs.
#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<Vec<Arc<Job>>>,
    next: AtomicUsize,
    /// Signalled whenever a detached job ends.
    ended: Notify,
}

impl Jobs {
    /// Runs `implementation` as a job, waiting until it ends or is
    /// detached. `yield_after` detaches it after that long.
    pub async fn run(
        self: &Arc<Self>,
        ctx: &ActionContext,
        tool: &str,
        implementation: Arc<dyn ToolImpl>,
        arguments: Value,
        yield_after: Duration,
    ) -> Ran {
        let job = Arc::new(Job {
            id: format!("j{}", self.next.fetch_add(1, Ordering::Relaxed) + 1),
            tool: tool.to_owned(),
            started: Instant::now(),
            output: Arc::default(),
            outcome: watch::Sender::new(None),
            detached: watch::Sender::new(false),
            announced: AtomicBool::new(false),
            task: Mutex::new(None),
        });
        self.lock().push(job.clone());

        let task = {
            let ctx = ctx.clone();
            let job = job.clone();
            let jobs = Arc::downgrade(self);
            tokio::spawn(OUTPUT.scope(job.output.clone(), async move {
                let outcome = match implementation.invoke(&ctx, arguments).await {
                    Ok(value) => Outcome::Returned(value),
                    Err(error) => Outcome::Failed(format!("{error:#}")),
                };
                job.outcome.send_if_modified(|current| {
                    current.is_none() && {
                        *current = Some(outcome);
                        true
                    }
                });
                if job.is_detached()
                    && let Some(jobs) = jobs.upgrade()
                {
                    jobs.ended.notify_waiters();
                }
            }))
        };
        *job.lock_task() = Some(task.abort_handle());

        let mut detached = job.detached.subscribe();
        tokio::select! {
            outcome = job.finished() => {
                // Nobody detached it, so it was an ordinary call.
                self.lock().retain(|other| !Arc::ptr_eq(other, &job));
                Ran::Done(match outcome {
                    Outcome::Returned(value) => Ok(value),
                    Outcome::Failed(error) => Err(anyhow::anyhow!(error)),
                    Outcome::Cancelled => Err(anyhow::anyhow!("cancelled")),
                })
            }
            _ = detached.wait_for(|detached| *detached) => Ran::Detached(job),
            () = tokio::time::sleep(yield_after) => {
                job.detach();
                // It may have ended in the same instant; then it's still
                // reported as a job, which is harmless.
                Ran::Detached(job)
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.lock().iter().find(|job| job.id == id).cloned()
    }

    /// Every job, oldest first.
    pub fn all(&self) -> Vec<Arc<Job>> {
        self.lock().clone()
    }

    /// Detached jobs still running.
    pub fn running(&self) -> Vec<Arc<Job>> {
        self.lock()
            .iter()
            .filter(|job| job.is_detached() && job.outcome().is_none())
            .cloned()
            .collect()
    }

    /// Takes the detached jobs that have ended since the model was last
    /// told, marking them told.
    pub fn take_ended(&self) -> Vec<(Arc<Job>, Outcome)> {
        self.lock()
            .iter()
            .filter(|job| job.is_detached())
            .filter_map(|job| Some((job.clone(), job.outcome()?)))
            .filter(|(job, _)| !job.announce())
            .collect()
    }

    /// Marks `job`'s end as told, as when `job_wait` returns it.
    pub fn told(&self, job: &Job) {
        job.announce();
    }

    /// Waits until a detached job ends, or `timeout` passes.
    pub async fn next_end(&self, timeout: Duration) {
        let ended = self.ended.notified();
        tokio::pin!(ended);
        // Register before checking, so an end in between isn't missed.
        ended.as_mut().enable();
        if self.has_unseen_end() {
            return;
        }
        let _ = tokio::time::timeout(timeout, ended).await;
    }

    /// Whether a detached job has ended without the model being told.
    pub fn has_unseen_end(&self) -> bool {
        self.lock()
            .iter()
            .any(|job| job.is_detached() && job.unseen())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Job>>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        for job in self.lock().iter() {
            job.cancel();
        }
    }
}

// MARK: Tools

/// The tools a Facilitator adds for its jobs, when any of its world's tools
/// can yield.
pub const WAIT: &str = "job_wait";
pub const OUTPUT_TOOL: &str = "job_output";
pub const CANCEL: &str = "job_cancel";
pub const LIST: &str = "job_list";

/// The longest `job_wait` blocks, whatever the model asks.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// The most `job_output` returns in one call.
const MAX_READ: usize = 16 * 1024;

pub fn definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: WAIT.to_owned(),
            description: "Waits until one of the given jobs ends (any running job, if `ids` is \
                          empty), or `timeout_secs` passes, then returns how it ended."
                .to_owned(),
            parameters: object(
                [
                    ("ids", Schema::array(Schema::string())),
                    ("timeout_secs", Schema::number()),
                ],
                &[],
            ),
        },
        ToolDefinition {
            name: OUTPUT_TOOL.to_owned(),
            description: "Reads what a job has written so far, from byte `offset` (0 by \
                          default), up to `limit` bytes."
                .to_owned(),
            parameters: object(
                [
                    ("id", Schema::string()),
                    ("offset", Schema::integer()),
                    ("limit", Schema::integer()),
                ],
                &["id"],
            ),
        },
        ToolDefinition {
            name: CANCEL.to_owned(),
            description: "Stops a running job.".to_owned(),
            parameters: object([("id", Schema::string())], &["id"]),
        },
        ToolDefinition {
            name: LIST.to_owned(),
            description: "Lists this conversation's jobs and their status.".to_owned(),
            parameters: object([], &[]),
        },
    ]
}

/// An object schema whose properties outside `required` are optional.
fn object<const N: usize>(properties: [(&str, Schema); N], required: &[&str]) -> Schema {
    let Kind::Object(mut object) = Schema::object(properties).kind else {
        unreachable!("`Schema::object` builds an object")
    };
    object
        .required
        .retain(|name| required.contains(&name.as_str()));
    Kind::Object(object).into()
}

/// Handles a call of one of [`definitions`], or returns `None` for any
/// other tool.
pub async fn handle(jobs: &Jobs, tool: &str, arguments: &Value) -> Option<anyhow::Result<Value>> {
    let id = || {
        let id = arguments["id"].as_str().unwrap_or_default();
        jobs.get(id)
            .ok_or_else(|| anyhow::anyhow!("no job `{id}`; `{LIST}` lists them"))
    };
    Some(match tool {
        WAIT => wait(jobs, arguments).await,
        OUTPUT_TOOL => id().map(|job| {
            let offset = arguments["offset"].as_u64().unwrap_or(0) as usize;
            let limit =
                (arguments["limit"].as_u64().unwrap_or(MAX_READ as u64) as usize).min(MAX_READ);
            let text = job.output.read(offset, limit);
            json!({
                "text": text,
                "next_offset": offset + text.len(),
                "total_bytes": job.output.len(),
                "running": job.outcome().is_none(),
            })
        }),
        CANCEL => id().map(|job| {
            job.cancel();
            jobs.told(&job);
            job.summary()
        }),
        LIST => Ok(Value::Array(
            jobs.all().iter().map(|job| job.summary()).collect(),
        )),
        _ => return None,
    })
}

async fn wait(jobs: &Jobs, arguments: &Value) -> anyhow::Result<Value> {
    let ids: Vec<&str> = arguments["ids"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let watched: Vec<Arc<Job>> = if ids.is_empty() {
        jobs.all()
            .into_iter()
            .filter(|job| job.is_detached())
            .collect()
    } else {
        ids.iter()
            .map(|id| {
                jobs.get(id)
                    .ok_or_else(|| anyhow::anyhow!("no job `{id}`; `{LIST}` lists them"))
            })
            .collect::<anyhow::Result<_>>()?
    };
    // A job that already ended, but whose end the model hasn't seen, counts.
    let ready = match watched.iter().find(|job| job.unseen()) {
        Some(job) => Some(job.clone()),
        None if watched.iter().all(|job| job.outcome().is_some()) => {
            anyhow::bail!("no running job to wait on; `{LIST}` lists them")
        }
        None => {
            let timeout = arguments["timeout_secs"]
                .as_f64()
                .map_or(MAX_WAIT, |secs| Duration::from_secs_f64(secs.max(0.0)))
                .min(MAX_WAIT);
            let ends = watched
                .iter()
                .filter(|job| job.outcome().is_none())
                .map(|job| {
                    let job = job.clone();
                    Box::pin(async move {
                        job.finished().await;
                        job
                    })
                });
            tokio::time::timeout(timeout, futures::future::select_all(ends))
                .await
                .ok()
                .map(|(job, _, _)| job)
        }
    };
    match ready {
        Some(job) => {
            jobs.told(&job);
            Ok(ended(&job, &job.outcome().expect("the job ended")))
        }
        None => Ok(json!({
            "timed_out": true,
            "running": watched
                .iter()
                .filter(|job| job.outcome().is_none())
                .map(|job| job.summary())
                .collect::<Vec<_>>(),
        })),
    }
}

/// How `job` ended, for the model.
pub fn ended(job: &Job, outcome: &Outcome) -> Value {
    let mut summary = job.summary();
    match outcome {
        Outcome::Returned(value) => summary["result"] = value.clone(),
        Outcome::Failed(error) => summary["error"] = json!(error),
        Outcome::Cancelled => {}
    }
    summary
}

/// What the model gets in place of a detached invocation's result.
pub fn placeholder(job: &Job) -> Value {
    let mut summary = job.summary();
    summary["note"] = json!(format!(
        "Still running, as job `{}`. You'll be told when it ends; meanwhile carry on, or use \
         `{WAIT}`, `{OUTPUT_TOOL}` or `{CANCEL}`.",
        job.id
    ));
    if !job.output.is_empty() {
        summary["tail"] = json!(job.output.tail(TAIL));
    }
    summary
}

/// How much of a job's latest output a placeholder or notice carries.
const TAIL: usize = 2 * 1024;

/// A message telling the model which jobs ended, or `None` if none did.
pub fn notice(ended: &[(Arc<Job>, Outcome)]) -> Option<String> {
    if ended.is_empty() {
        return None;
    }
    let lines = ended
        .iter()
        .map(|(job, outcome)| {
            let mut value = self::ended(job, outcome);
            if let Value::Object(map) = &mut value {
                map.remove("output_bytes");
            }
            format!("- {value}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!("Background jobs ended:\n{lines}"))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;

    struct Sleep(Duration);

    #[async_trait]
    impl ToolImpl for Sleep {
        async fn invoke(&self, _ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
            if let Some(output) = output() {
                output.write(b"started\n");
            }
            tokio::time::sleep(self.0).await;
            Ok(json!("slept"))
        }
    }

    fn ctx() -> ActionContext {
        ActionContext {
            record: ivcore::RecordId::generate(),
            root: ivcore::RecordId::generate(),
            session: None,
            harness: ivcore::spawn(None),
        }
    }

    #[tokio::test]
    async fn test_fast_call_is_not_a_job() {
        let jobs = Arc::new(Jobs::default());
        let tool = Arc::new(Sleep(Duration::from_millis(1)));
        let ran = jobs
            .run(&ctx(), "sleep", tool, json!({}), Duration::from_secs(5))
            .await;
        assert!(matches!(ran, Ran::Done(Ok(value)) if value == json!("slept")));
        assert!(jobs.all().is_empty());
    }

    #[tokio::test]
    async fn test_slow_call_yields_and_keeps_running() {
        let jobs = Arc::new(Jobs::default());
        let tool = Arc::new(Sleep(Duration::from_millis(50)));
        let Ran::Detached(job) = jobs
            .run(&ctx(), "sleep", tool, json!({}), Duration::from_millis(1))
            .await
        else {
            panic!("expected the call to yield");
        };
        assert_eq!(job.output.read(0, 100), "started\n");
        assert_eq!(jobs.running().len(), 1);
        jobs.next_end(Duration::from_secs(5)).await;
        let ended = jobs.take_ended();
        assert_eq!(ended.len(), 1);
        assert!(matches!(&ended[0].1, Outcome::Returned(value) if value == "slept"));
        // Told once.
        assert!(jobs.take_ended().is_empty());
    }

    #[tokio::test]
    async fn test_detach_after_the_fact() {
        let jobs = Arc::new(Jobs::default());
        let tool = Arc::new(Sleep(Duration::from_secs(60)));
        let run = {
            let jobs = jobs.clone();
            tokio::spawn(async move {
                jobs.run(&ctx(), "sleep", tool, json!({}), Duration::from_secs(600))
                    .await
            })
        };
        // Someone holding the job (a TUI key) detaches it mid-call.
        let job = loop {
            if let Some(job) = jobs.get("j1") {
                break job;
            }
            tokio::task::yield_now().await;
        };
        job.detach();
        assert!(matches!(run.await.unwrap(), Ran::Detached(_)));
        job.cancel();
        assert!(matches!(job.finished().await, Outcome::Cancelled));
    }
}
