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
//! A job is a Root Frame of its own, calling a one-node patch around the
//! tool, so the Activation Tree and Log show it and harness cancellation
//! reaches it. It inherits what the calling frame would pass to a tool
//! (agent depth, the intercepts it's inside) through
//! [`ToolImpl::enter_job`].
//!
//! A conversation's jobs live as long as its Facilitator's run: dropping
//! [`Jobs`] cancels whatever is still running (a `command`'s process is
//! killed on drop).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use indexmap::IndexMap;
use ivcore::schema::Kind;
use ivcore::{
    ActionContext, CallOptions, CallOutcome, Emission, HarnessHandle, Intrinsic, OUT, Patch,
    RecordId, Schema, Signature,
};
use ivllm::{Message, ToolDefinition};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot, watch};

use crate::agent::START;
use crate::call::SUCCESS;
use crate::inbox::{Inbox, Item};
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

/// Runs `call` with `sink` as its output sink: a call made for a job that runs
/// in another process.
pub(crate) async fn capture<T>(sink: Arc<Output>, call: impl Future<Output = T>) -> T {
    OUTPUT.scope(sink, call).await
}

/// What a job has written so far.
// TODO: spill to `$IV_STATE_DIR/jobs/<id>.log` past a threshold, so a dev
// server's output doesn't grow without bound in memory.
#[derive(Debug, Default)]
pub struct Output {
    bytes: Mutex<Vec<u8>>,
    written: Notify,
}

impl Output {
    pub fn write(&self, bytes: &[u8]) {
        self.lock().extend_from_slice(bytes);
        self.written.notify_one();
    }

    /// Waits until there's been a write since the last wait.
    pub(crate) async fn written(&self) {
        self.written.notified().await;
    }

    /// Returns what was written from `offset` on, as text, moving `offset`
    /// past it. A character written only in part is left for later.
    pub(crate) fn advance(&self, offset: &mut usize) -> String {
        let bytes = self.lock();
        let rest = &bytes[(*offset).min(bytes.len())..];
        let end = match std::str::from_utf8(rest) {
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            _ => rest.len(),
        };
        *offset += end;
        String::from_utf8_lossy(&rest[..end]).into_owned()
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
    /// Whether the model learned how the job ended by itself (it waited on
    /// it, or cancelled it), so the inbox needn't tell it.
    quiet: AtomicBool,
    /// Where the job posts how it ended, once detached.
    inbox: Weak<Inbox>,
    /// Orders detaching against ending, so a job that does both at once
    /// posts exactly once.
    ending: Mutex<()>,
    /// The job's Root Frame.
    pub root: RecordId,
    harness: HarnessHandle,
}

impl Job {
    /// Stops waiting on the job, if anyone is: the caller gets a placeholder
    /// and the job keeps running.
    pub fn detach(self: &Arc<Self>) {
        let _ending = self.lock_ending();
        if !self.detached.send_replace(true)
            && let Some(outcome) = self.outcome()
        {
            // It ended as it was detached: the caller got a placeholder.
            self.post(outcome);
        }
    }

    /// Records how the job ended, posting it to the inbox if detached.
    fn end(self: &Arc<Self>, outcome: Outcome) {
        let _ending = self.lock_ending();
        if self.outcome().is_some() {
            return;
        }
        if self.is_detached() {
            self.post(outcome.clone());
        }
        self.outcome.send_replace(Some(outcome));
    }

    fn post(self: &Arc<Self>, outcome: Outcome) {
        if !self.quiet.load(Ordering::SeqCst)
            && let Some(inbox) = self.inbox.upgrade()
        {
            inbox.post(Item::JobEnded(self.clone(), outcome));
        }
    }

    /// Marks the job's end as known to the model, withdrawing its notice.
    fn quiet(&self) {
        self.quiet.store(true, Ordering::SeqCst);
        if let Some(inbox) = self.inbox.upgrade() {
            inbox.withdraw(&self.id);
        }
    }

    fn lock_ending(&self) -> std::sync::MutexGuard<'_, ()> {
        self.ending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_detached(&self) -> bool {
        *self.detached.borrow()
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome.borrow().clone()
    }

    /// Cancels the job's Root Frame if it's still running. That ends it:
    /// a detached job posts that it was cancelled.
    pub fn cancel(self: &Arc<Self>) {
        if self.outcome().is_none() {
            self.harness.cancel(self.root);
        }
        self.end(Outcome::Cancelled);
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

    /// Whether the job ended without the model learning so by itself.
    fn unseen(&self) -> bool {
        self.outcome().is_some() && !self.quiet.load(Ordering::SeqCst)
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
}

/// The caller a job's Root Frame names: `job:<record>/<id>`, where
/// `record` is the frame whose tool call started it.
pub fn caller(record: RecordId, id: &str) -> String {
    format!("job:{record}/{id}")
}

/// The record and job id a Root Frame's `caller` names, if it's a job's.
pub fn job_of(caller: &str) -> Option<(RecordId, &str)> {
    let (record, id) = caller.strip_prefix("job:")?.split_once('/')?;
    Some((record.parse().ok()?, id))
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
    /// Where detached jobs post how they ended.
    inbox: Arc<Inbox>,
}

impl Jobs {
    /// Runs `implementation` as a job in a Root Frame of its own, waiting
    /// until it ends or is detached. `yield_after` detaches it after that
    /// long.
    pub async fn run(
        self: &Arc<Self>,
        ctx: &ActionContext,
        tool: &str,
        implementation: Arc<dyn ToolImpl>,
        arguments: Value,
        yield_after: Duration,
    ) -> Ran {
        let id = format!("j{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        let output = Arc::<Output>::default();
        let (ready, start) = oneshot::channel();
        let patch = match patch(Invoke {
            implementation: implementation.clone(),
            output: output.clone(),
            start: Mutex::new(Some(start)),
        }) {
            Ok(patch) => patch,
            Err(error) => return Ran::Done(Err(error)),
        };
        let options = CallOptions {
            session: ctx.session,
            caller: Some(caller(ctx.record, &id)),
            authority: ctx.authority.clone(),
        };
        let call = match ctx.harness.call(&patch, START, arguments, options) {
            Ok(call) => call,
            Err(error) => return Ran::Done(Err(error.into())),
        };
        // The frame inherits before the tool starts, and until it ends.
        let inherited = implementation.enter_job(ctx, call.root);
        let _ = ready.send(());

        let job = Arc::new(Job {
            id,
            tool: tool.to_owned(),
            started: Instant::now(),
            output,
            outcome: watch::Sender::new(None),
            detached: watch::Sender::new(false),
            quiet: AtomicBool::new(false),
            inbox: Arc::downgrade(&self.inbox),
            ending: Mutex::new(()),
            root: call.root,
            harness: ctx.harness.clone(),
        });
        self.lock().push(job.clone());
        {
            let job = job.clone();
            tokio::spawn(async move {
                let outcome = match call.outcome().await {
                    CallOutcome::Returned { data, .. } => Outcome::Returned(data),
                    CallOutcome::Failed { error, .. } => Outcome::Failed(error),
                    CallOutcome::Cancelled => Outcome::Cancelled,
                    CallOutcome::Exhausted => Outcome::Failed("ended without a result".into()),
                };
                drop(inherited);
                job.end(outcome);
            });
        }

        let mut detached = job.detached.subscribe();
        tokio::select! {
            // An end and a deadline at once is an ordinary call.
            biased;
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
                // If it ends in the same instant, it's still reported as a
                // job, whose end the inbox then carries.
                job.detach();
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

    /// Where detached jobs post how they ended; the conversation's inbox.
    pub fn inbox(&self) -> &Arc<Inbox> {
        &self.inbox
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

/// A job's patch: `start` → `invoke` → `success`, all `any`. The tool's
/// arguments were checked against its declaration before the call.
fn patch(invoke: Invoke) -> anyhow::Result<Arc<Patch>> {
    let mut builder = Patch::builder("job");
    builder
        .hook(START, Schema::any())
        .intrinsic("invoke", Arc::new(invoke))
        .terminal(SUCCESS, Schema::any())
        .edge(START, OUT, "invoke")
        .edge("invoke", OUT, SUCCESS);
    Ok(builder.build()?)
}

/// Invokes a job's tool, with its output going to the job.
struct Invoke {
    implementation: Arc<dyn ToolImpl>,
    output: Arc<Output>,
    /// Resolved once the frame has inherited from its caller.
    start: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl Intrinsic for Invoke {
    fn signature(&self) -> Signature {
        Signature::direct(Schema::any(), Schema::any())
    }

    async fn run(&self, ctx: ActionContext, input: Value) -> anyhow::Result<Vec<Emission>> {
        let start = self
            .start
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(start) = start {
            // Dropped unsent only if the job never started.
            start.await?;
        }
        let value = OUTPUT
            .scope(self.output.clone(), self.implementation.invoke(&ctx, input))
            .await?;
        Ok(vec![Emission::new(OUT, value)])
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
            job.quiet();
            job.cancel();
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
            job.quiet();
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

/// Returns the jobs `messages` say are running and not that they ended, each as
/// its id and tool.
pub(crate) fn open(messages: &[Message]) -> Vec<String> {
    let mut open: IndexMap<String, String> = IndexMap::new();
    let mut hear = |summary: &str, tool: Option<&str>| {
        let Ok(summary) = serde_json::from_str::<Value>(summary) else {
            return;
        };
        let (Some(id), Some(status)) = (summary["id"].as_str(), summary["status"].as_str()) else {
            return;
        };
        if status != "running" {
            open.shift_remove(id);
        } else if tool == summary["tool"].as_str() && summary["note"].is_string() {
            open.insert(id.to_owned(), format!("`{id}` (`{}`)", tool.unwrap_or("?")));
        }
    };
    for message in messages {
        match message {
            Message::Tool { name, content, .. } => hear(content, Some(name)),
            Message::User { content, .. } => {
                if let Some(ended) = content.strip_prefix(ENDED) {
                    let lines = ended.lines().filter_map(|line| line.strip_prefix("- "));
                    lines.for_each(|line| hear(line, None));
                }
            }
            _ => {}
        }
    }
    open.into_values().collect()
}

/// What a notice of jobs that ended opens with; one follows on each line.
const ENDED: &str = "Background jobs ended:\n";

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
    Some(format!("{ENDED}{lines}"))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use ivcore::Authority;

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
            authority: Authority::default(),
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
        let waited_on = placeholder(&job);
        assert_eq!(jobs.running().len(), 1);
        tokio::time::timeout(Duration::from_secs(5), jobs.inbox().arrival())
            .await
            .unwrap();
        let messages = jobs.inbox().drain();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].text.contains(r#""result":"slept""#),
            "{messages:?}"
        );
        // A transcript that ends before the notice leaves it open.
        let result = |name: &str, content: Value| Message::Tool {
            call_id: "1".to_owned(),
            name: name.to_owned(),
            content: content.to_string(),
            error: false,
        };
        let mut heard = vec![result("sleep", waited_on), Message::user("carry on")];
        assert_eq!(open(&heard), ["`j1` (`sleep`)"]);
        heard.push(Message::user(&messages[0].text));
        assert_eq!(open(&heard), Vec::<String>::new());
        // Posted once.
        assert!(jobs.inbox().is_empty());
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

    #[test]
    fn test_callers_round_trip() {
        let record = ivcore::RecordId::generate();
        assert_eq!(job_of(&caller(record, "j3")), Some((record, "j3")));
        assert_eq!(job_of(&format!("tool:{record}")), None);
    }

    #[tokio::test]
    async fn test_a_job_is_a_root_frame_the_harness_can_cancel() {
        let jobs = Arc::new(Jobs::default());
        let ctx = ctx();
        let tool = Arc::new(Sleep(Duration::from_secs(60)));
        let Ran::Detached(job) = jobs
            .run(&ctx, "sleep", tool, json!({}), Duration::from_millis(1))
            .await
        else {
            panic!("expected the call to yield");
        };
        let mut tree = ctx.harness.tree();
        let root = tree
            .wait_for(|tree| tree.records.iter().any(|record| record.id == job.root))
            .await
            .unwrap()
            .records
            .iter()
            .find(|record| record.id == job.root)
            .cloned()
            .unwrap();
        assert_eq!(root.parent, None);
        assert_eq!(
            root.caller.as_deref(),
            Some(caller(ctx.record, "j1").as_str())
        );
        ctx.harness.cancel(job.root);
        assert!(matches!(job.finished().await, Outcome::Cancelled));
    }

    /// Reports the agent depth its frame inherited.
    struct Depth(Arc<crate::tools::patch::Agents>);

    #[async_trait]
    impl ToolImpl for Depth {
        async fn invoke(&self, ctx: &ActionContext, _arguments: Value) -> anyhow::Result<Value> {
            Ok(json!(self.0.frame(ctx.root).depth))
        }
    }

    #[tokio::test]
    async fn test_a_job_inherits_its_callers_frame() {
        use crate::middleware::{Caller, Layer, LayerKind, Selector, Site, Stack};
        use crate::tools::patch::{Agents, Frame};

        let agents = Arc::new(Agents::new(Default::default()));
        let layers = [Layer {
            only: Selector::default(),
            kind: LayerKind::Background {
                yield_after: Duration::from_secs(5),
            },
        }];
        let site = Site {
            world: "w".into(),
            instance: "w".into(),
            profile: "p".into(),
            interface: "i".into(),
            tool: "depth".into(),
            minted: None,
            factory: None,
        };
        let tool = Stack::new(&layers, &agents).wrap(
            &site,
            Caller::Agent,
            Arc::new(Depth(agents.clone())),
            &Schema::any(),
        );
        let ctx = ctx();
        let _caller = agents.enter(
            ctx.root,
            Frame {
                depth: 3,
                ..Frame::default()
            },
        );
        let jobs = Arc::new(Jobs::default());
        let ran = jobs
            .run(&ctx, "depth", tool, json!({}), Duration::from_secs(5))
            .await;
        assert!(matches!(ran, Ran::Done(Ok(depth)) if depth == 3));
    }
}
