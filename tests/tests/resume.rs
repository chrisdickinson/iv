//! Going on with what a server left when it stopped, and sharing instances
//! between servers.
//!
//! With `IV_TEST_DATABASE_URL`, the servers share a Postgres database that each
//! test creates there and drops. Otherwise they share memory.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{ScriptedProvider, scratch, serve};
use ivagent::mcp::stateless::{Http, Stateless};
use ivagent::serve::{Copies, Workspace};
use ivagent::server::protocol::{
    AnswerLoanCall, AttachInstance, Attached, CallInfo, CancelCall, CloseInstance, Closed,
    CreateInstance, CreateSession, FollowLoan, InstanceRef, LendInstance, Lifetime, ListInstances,
    Loan, LoanAnswer, LoanCallId, LoanNotice, Notice, ReadConversation, Returned, SayToCall,
    StartCall, TakeLoanCalls,
};
use ivagent::server::work::{AskedCall, KeptInstance};
use ivagent::server::{
    self, Client, Host, Identities, Identity, LoanNotices, Lost, MemoryWork, Mode, Notices,
    Options, Resumed, WorkStore,
};
use ivagent::{
    Capability, ConversationStore, Deployment, FactoryBinding, Lent, LentCall, LentTool, Makes,
    MemoryStore, ProviderBinding, ProviderPath, REPLY, Registry, RemoteFactory, Services, Side,
};
use ivcore::{CallOutcome, INTERRUPTED, Principal, RecordId, StoredRecord, TreeStore};
use ivllm::{Message, Provider, ProviderError, Request, Response, ToolCall};
use ivstore::{AllowError, PgStore, Place, Removed};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use tokio::sync::{Semaphore, SemaphorePermit, broadcast};
use url::Url;

const PATCHES: &str = r#"
provider main

world helpers { profile helper "patch:helper" { as "help" } }
instance helpers "helpers"

export {
    profile chat "patch:chat" { passing helpers "helpers" }
    profile direct "patch:direct" { passing helpers "helpers" }
}

patch chat {
    input helpers "helpers"
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        using "helpers"
        max_turns 3
        reply "reply"
    }
    terminal reply { param text "string" }
}

patch direct {
    input helpers "helpers"
    hook start {
        param message "string"
        out "call"
    }
    call call "helpers/helper/start" {
        success "success"
        error "error"
    }
    terminal success { returns "any" }
    terminal error { param error "string" }
}

patch helper {
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#;

const READER: &str = r#"
provider main

world box { profile files "ReadFs" }
instance box "box"
export { profile reader "patch:reader" { passing box "box" } }

patch reader {
    input box "box"
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        using "box"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#;

/// Holds each request of a [`ScriptedProvider`] until it's let through.
#[derive(Debug)]
struct Gated {
    script: ScriptedProvider,
    /// Adds a permit per request that arrives.
    asked: Semaphore,
    gate: Semaphore,
}

#[async_trait]
impl Provider for Gated {
    fn name(&self) -> &str {
        "gated"
    }

    fn model(&self) -> &str {
        "gated"
    }

    async fn complete(&self, request: Request<'_>) -> Result<Response, ProviderError> {
        self.asked.add_permits(1);
        self.gate.acquire().await.unwrap().forget();
        self.script.complete(request).await
    }
}

/// What lasts from one server to the next, and what several share.
struct Disk {
    store: Arc<dyn ConversationStore>,
    work: Shared,
    grace: Duration,
    factories: IndexMap<String, FactoryBinding>,
}

enum Shared {
    Memory {
        work: MemoryWork,
        /// The last server at each address.
        servers: Mutex<IndexMap<String, MemoryWork>>,
    },
    Postgres(Database),
}

/// A database of the test's own.
struct Database {
    url: Url,
    /// Where it's created from.
    from: Url,
    name: String,
    _slot: SemaphorePermit<'static>,
}

/// How many tests use Postgres at once, which has only so many connections.
static SLOTS: Semaphore = Semaphore::const_new(4);

impl Database {
    async fn create(from: Url) -> Self {
        let name = format!("iv_test_{}", RecordId::generate().as_uuid().simple());
        let mut url = from.clone();
        url.set_path(&name);
        let database = Self {
            url,
            from,
            name,
            _slot: SLOTS.acquire().await.unwrap(),
        };
        run(&database.from, format!("create database {}", database.name)).await;
        database
    }

    async fn store(&self) -> PgStore {
        PgStore::connect(self.url.as_str()).await.unwrap()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let drop = format!("drop database {} with (force)", self.name);
        let from = self.from.clone();
        // The test's own runtime can't be waited on here.
        let dropping = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(run(&from, drop));
        });
        let _ = dropping.join();
    }
}

async fn run(url: &Url, statement: String) {
    let mut connection = PgConnection::connect(url.as_str()).await.unwrap();
    let statement = sqlx::raw_sql(AssertSqlSafe(statement));
    statement.execute(&mut connection).await.unwrap();
}

impl Disk {
    async fn new() -> Self {
        Self::keeping(Duration::from_secs(60)).await
    }

    /// Returns one whose servers keep an instance for `grace` once its
    /// connection drops.
    async fn keeping(grace: Duration) -> Self {
        let (store, work): (Arc<dyn ConversationStore>, _) =
            match std::env::var("IV_TEST_DATABASE_URL") {
                Ok(url) => {
                    let database = Database::create(url.parse().unwrap()).await;
                    let store = database.store().await;
                    store.migrate().await.unwrap();
                    (Arc::new(store), Shared::Postgres(database))
                }
                Err(_) => {
                    let work = MemoryWork::shared(grace);
                    let servers = Mutex::default();
                    (
                        Arc::<MemoryStore>::default(),
                        Shared::Memory { work, servers },
                    )
                }
            };
        Self {
            store,
            work,
            grace,
            factories: IndexMap::new(),
        }
    }

    /// Returns the place of a new server at `address`, where to keep its tree,
    /// and its conversations.
    async fn join(
        &self,
        address: &str,
        image: String,
    ) -> (
        Arc<dyn WorkStore>,
        Arc<dyn TreeStore>,
        Arc<dyn ConversationStore>,
    ) {
        match &self.work {
            Shared::Memory { work, servers } => {
                let work = work.join();
                let mut servers = servers.lock().unwrap();
                if let Some(last) = servers.insert(address.to_owned(), work.clone()) {
                    last.expire();
                }
                let work = Arc::new(work);
                (work.clone(), work, self.store.clone())
            }
            Shared::Postgres(database) => {
                let store = Arc::new(database.store().await);
                let place = Place {
                    pool: "test".to_owned(),
                    address: address.to_owned(),
                    image,
                    grace: self.grace,
                };
                let work = store.join(place).await.unwrap();
                (Arc::new(work), store.clone(), store)
            }
        }
    }

    /// Returns a place in the store that runs nothing.
    async fn look(&self) -> Arc<dyn WorkStore> {
        match &self.work {
            Shared::Memory { work, .. } => Arc::new(work.clone()),
            Shared::Postgres(_) => self.join("nowhere", String::new()).await.0,
        }
    }

    /// Returns the records of the call `root`.
    async fn tree(&self, root: RecordId) -> Vec<StoredRecord> {
        let call = self.look().await.call(root).await.unwrap();
        call.and_then(|call| call.records).unwrap_or_default()
    }
}

impl Disk {
    /// Starts a server at `address` whose agents answer with `replies`, once
    /// let through, in place of the last one there.
    async fn start_with(
        &self,
        address: &str,
        patches: &str,
        replies: impl IntoIterator<Item = Message>,
    ) -> (Arc<Host>, Arc<Gated>) {
        let provider = Arc::new(Gated {
            script: ScriptedProvider::new(replies),
            asked: Semaphore::new(0),
            gate: Semaphore::new(0),
        });
        let config = ivconfig::Config::parse(patches, Path::new("iv.kdl")).unwrap();
        let image = ivconfig::build(&config).unwrap();
        let (work, tree, store) = self.join(address, image.hash().to_string()).await;
        let events = broadcast::channel(64).0;
        let services = Services {
            store: store.clone(),
            events: events.clone(),
            middleware: Arc::new([]),
        };
        let binding = ProviderBinding {
            provider: provider.clone(),
            path: ProviderPath::default(),
            capabilities: [Capability::Tools, Capability::StructuredOutput]
                .into_iter()
                .collect(),
        };
        let runtime = image
            .link(Deployment {
                registry: &Registry::builtin(),
                services: &services,
                providers: &IndexMap::from([("main".to_owned(), binding)]),
                instances: &IndexMap::new(),
                factories: &self.factories,
                runner: None,
                root: Path::new("."),
            })
            .unwrap();
        let host = Host::new(Options {
            harness: ivcore::spawn(Some(tree)),
            runtime,
            store,
            events,
            triggers: Vec::new(),
            limit: Duration::from_secs(3600),
            work,
        });
        (host, provider)
    }

    async fn start(&self, replies: impl IntoIterator<Item = Message>) -> (Arc<Host>, Arc<Gated>) {
        self.start_with("here", PATCHES, replies).await
    }
}

/// A factory of everything, each instance a directory holding `a.txt`: one of
/// its own if they're `copies`, or else all the same.
#[track_caller]
fn boxes(name: &str, copies: bool) -> IndexMap<String, FactoryBinding> {
    let seed = scratch(&format!("resume-{name}"));
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::write(seed.join("a.txt"), "hello").unwrap();
    let mut workspace = Workspace::new(&ivconfig::prelude().unwrap(), seed.clone()).unwrap();
    if copies {
        let dir = scratch(&format!("resume-{name}-copies"));
        workspace = workspace.copying(Copies { seed, dir });
    }
    let factory = RemoteFactory::new(Arc::new(serve(Arc::new(workspace))));
    let binding = FactoryBinding::new(Arc::new(factory), None, [Makes::Everything]);
    IndexMap::from([("boxes".to_owned(), binding)])
}

async fn connect(host: &Arc<Host>) -> (Client, Notices) {
    host.connect(Identity::local(), "test").await.unwrap()
}

/// Makes a detached instance and calls `profile` in it.
async fn call(client: &Client, profile: &str) -> (InstanceRef, RecordId) {
    call_in(client, profile, Lifetime::Detached { seconds: None }).await
}

/// Makes an instance that lasts for `lifetime` and calls `profile` in it.
async fn call_in(client: &Client, profile: &str, lifetime: Lifetime) -> (InstanceRef, RecordId) {
    let created = client.request(CreateInstance { lifetime }).await.unwrap();
    let instance = created.info.instance;
    let start = StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: profile.to_owned(),
        hook: "start".into(),
        input: json!({"message": "hi"}),
        session: None,
        caller: Some("test".to_owned()),
    };
    (instance, client.request(start).await.unwrap())
}

async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("waited too long for {what}"))
}

/// Waits until `count` requests have reached the model.
async fn asked(provider: &Gated, count: u32) {
    let asked = provider.asked.acquire_many(count);
    within("the model to be asked", asked)
        .await
        .unwrap()
        .forget();
}

/// Stops `host`, checking that no client hears its instances closed.
async fn stop(host: Arc<Host>, notices: &mut Notices) {
    assert!(host.shutdown(Duration::from_secs(10)).await);
    while let Ok(notice) = notices.try_recv() {
        assert!(
            !matches!(notice, Notice::Closed { .. } | Notice::Ended { .. }),
            "{notice:?}"
        );
    }
}

/// Attaches to `instance` and returns how its call `root` ends.
async fn outcome(host: &Arc<Host>, instance: &InstanceRef, root: RecordId) -> CallOutcome {
    let (client, mut notices) = connect(host).await;
    let attach = AttachInstance {
        instance: instance.clone(),
    };
    let Attached { calls, .. } = client.request(attach).await.unwrap();
    let call = calls.into_iter().find(|call| call.root == root).unwrap();
    if let Some(outcome) = call.outcome {
        return outcome;
    }
    within("the call to end", async {
        loop {
            if let Notice::Ended {
                root: ended,
                outcome,
                ..
            } = notices.recv().await.unwrap()
                && ended == root
            {
                return outcome;
            }
        }
    })
    .await
}

fn replied(text: &str) -> CallOutcome {
    CallOutcome::Returned {
        terminal: REPLY.into(),
        data: json!({"text": text}),
    }
}

#[track_caller]
fn failed(outcome: CallOutcome) -> String {
    match outcome {
        CallOutcome::Failed { action, error } if action == "restart" => error,
        other => panic!("{other:?}"),
    }
}

fn calls(tool: &str, arguments: Value) -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: tool.to_owned(),
            arguments,
        }],
    }
}

const ONE: Resumed = Resumed {
    instances: 1,
    calls: 1,
    failed: 0,
};

// MARK: Agents

#[tokio::test]
async fn test_a_detached_instances_call_goes_on() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    let before = client.request(ListInstances {}).await.unwrap();
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start([Message::assistant("hello")]).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    let (client, _notices) = connect(&host).await;
    let after = client.request(ListInstances {}).await.unwrap();
    assert_eq!(after, before);
    asked(&provider, 1).await;
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
    // Asked once, though it took two harnesses.
    let messages = &provider.script.seen()[0].messages;
    assert_eq!(messages.last(), Some(&Message::user("hi")));
    let prompts = messages.iter().filter(|message| message.role() == "user");
    assert_eq!(prompts.count(), 1);
    assert_eq!(disk.tree(root).await, []);
}

#[tokio::test]
async fn test_a_call_goes_on_through_several_restarts() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    for _ in 0..2 {
        let (host, provider) = disk.start([]).await;
        assert_eq!(host.resume().await.unwrap(), ONE);
        let (_client, mut notices) = connect(&host).await;
        asked(&provider, 1).await;
        stop(host, &mut notices).await;
    }
    let (host, provider) = disk.start([Message::assistant("hello")]).await;
    host.resume().await.unwrap();
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
}

#[tokio::test]
async fn test_an_interrupted_tool_call_is_left_to_the_model() {
    let disk = Disk::new().await;
    let (host, provider) = disk
        .start([calls("help", json!({"message": "help"}))])
        .await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    // The helper's own request is held.
    provider.gate.add_permits(1);
    asked(&provider, 2).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start([Message::assistant("never mind")]).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("never mind"));
    let seen = provider.script.seen();
    assert_eq!(seen.len(), 1);
    let Some(Message::Tool { content, error, .. }) = seen[0].messages.last() else {
        panic!("{:?}", seen[0].messages);
    };
    assert_eq!((content.as_str(), *error), (INTERRUPTED, true));
}

#[tokio::test]
async fn test_a_restart_gives_no_more_turns() {
    let disk = Disk::new().await;
    // Each asks for a tool that doesn't exist.
    let (host, provider) = disk
        .start([calls("a", json!({})), calls("b", json!({}))])
        .await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    provider.gate.add_permits(2);
    asked(&provider, 3).await;
    stop(host, &mut notices).await;

    let replies = [calls("c", json!({})), Message::assistant("out of turns")];
    let (host, provider) = disk.start(replies).await;
    host.resume().await.unwrap();
    provider.gate.add_permits(2);
    let ended = outcome(&host, &instance, root).await;
    assert_eq!(ended, replied("out of turns"));
}

#[tokio::test]
async fn test_a_reply_that_was_stored_isnt_asked_for_again() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    // As if it stopped between storing the reply and returning it.
    let tree = disk.tree(root).await;
    let record = tree.iter().map(|record| record.id).max().unwrap();
    let conversation = disk.store.held_by(record).await.unwrap().unwrap();
    let reply = Message::assistant("already said");
    disk.store.append(conversation, &reply).await.unwrap();

    let (host, provider) = disk.start([]).await;
    host.resume().await.unwrap();
    let ended = outcome(&host, &instance, root).await;
    assert_eq!(ended, replied("already said"));
    assert_eq!(provider.asked.available_permits(), 0);
}

// MARK: Calls

#[tokio::test]
async fn test_an_interrupted_call_node_takes_its_error_output() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "direct").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start([]).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    let expected = CallOutcome::Returned {
        terminal: "error".into(),
        data: json!({"error": INTERRUPTED}),
    };
    assert_eq!(outcome(&host, &instance, root).await, expected);
    // The helper isn't called again.
    assert_eq!(provider.asked.available_permits(), 0);
}

#[tokio::test]
async fn test_clients_are_told_how_calls_ended_before_the_restart() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([Message::assistant("hello")]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
    drop(client);
    while notices.try_recv().is_ok() {}
    stop(host, &mut notices).await;

    let (host, _provider) = disk.start([]).await;
    let resumed = host.resume().await.unwrap();
    assert_eq!((resumed.instances, resumed.calls), (1, 0));
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
}

// MARK: What can't go on

#[tokio::test]
async fn test_a_call_of_another_image_fails() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let changed = PATCHES.replace("max_turns 3", "max_turns 4");
    let (host, _provider) = disk.start_with("here", &changed, []).await;
    assert_eq!(host.resume().await.unwrap().failed, 1);
    let error = failed(outcome(&host, &instance, root).await);
    assert!(error.contains("another image"), "{error}");
    assert_eq!(disk.tree(root).await, []);
    // The instance is still of use.
    let (client, _notices) = connect(&host).await;
    assert_eq!(client.request(ListInstances {}).await.unwrap().len(), 1);
}

/// Restarts while an agent that has read a file of its instance is thinking,
/// and returns how the call ends.
async fn restart_after_reading(name: &str, copies: bool) -> CallOutcome {
    let disk = Disk {
        factories: boxes(name, copies),
        ..Disk::new().await
    };
    let read = calls("read_file", json!({"path": "a.txt"}));
    let (host, provider) = disk.start_with("here", READER, [read]).await;
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "reader").await;
    provider.gate.add_permits(1);
    asked(&provider, 2).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk
        .start_with("here", READER, [Message::assistant("read it")])
        .await;
    host.resume().await.unwrap();
    provider.gate.add_permits(1);
    let ended = outcome(&host, &instance, root).await;
    // What's gone is only held against the calls that used it.
    assert_eq!(
        disk.look().await.made(&instance).await.unwrap(),
        Vec::<String>::new()
    );
    ended
}

#[tokio::test]
async fn test_a_call_whose_instance_ended_with_the_harness_fails() {
    let error = failed(restart_after_reading("own", true).await);
    assert!(error.contains("instance `box`"), "{error}");
}

#[tokio::test]
async fn test_a_call_whose_instance_holds_nothing_goes_on() {
    let ended = restart_after_reading("shared", false).await;
    assert_eq!(ended, replied("read it"));
}

#[tokio::test]
async fn test_an_instance_past_its_time_isnt_resumed() {
    // Long enough for the client to take it once it's made.
    let grace = Duration::from_millis(500);
    let disk = Disk::keeping(grace).await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    // It lasts as long as the client, which nobody waits for.
    let (instance, root) = call_in(&client, "chat", Lifetime::Connection).await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    tokio::time::sleep(grace * 2).await;
    let (host, _provider) = disk.start([]).await;
    assert_eq!(host.resume().await.unwrap(), Resumed::default());
    let left = disk.look().await.instance(&instance).await.unwrap();
    assert!(left.is_none());
    assert_eq!(disk.tree(root).await, []);
}

#[tokio::test]
async fn test_discarding_closes_what_was_left() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let (client, mut notices) = connect(&host).await;
    let (_, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let (host, _provider) = disk.start([]).await;
    assert_eq!(host.discard().await.unwrap(), 1);
    assert_eq!(host.resume().await.unwrap(), Resumed::default());
    assert_eq!(disk.tree(root).await, []);
}

// MARK: Several servers

/// Waits for a notice that `wanted` returns something for.
async fn notice<T>(notices: &mut Notices, wanted: impl Fn(Notice) -> Option<T>) -> T {
    within("a notice", async {
        loop {
            if let Some(found) = wanted(notices.recv().await.unwrap()) {
                return found;
            }
        }
    })
    .await
}

fn ended(notice: Notice) -> Option<CallOutcome> {
    match notice {
        Notice::Ended { outcome, .. } => Some(outcome),
        _ => None,
    }
}

#[tokio::test]
async fn test_a_client_uses_an_instance_another_server_runs() {
    let disk = Disk::new().await;
    let replies = [Message::assistant("one"), Message::assistant("two")];
    let (here, provider) = disk.start_with("here", PATCHES, replies).await;
    let (there, idle) = disk.start_with("there", PATCHES, []).await;
    let (client, _notices) = connect(&here).await;
    let lifetime = Lifetime::Detached { seconds: None };
    let created = client.request(CreateInstance { lifetime }).await.unwrap();
    let instance = created.info.instance.clone();

    let (client, mut notices) = connect(&there).await;
    let listed = client.request(ListInstances {}).await.unwrap();
    assert_eq!(listed, [created.info]);
    let attach = AttachInstance {
        instance: instance.clone(),
    };
    client.request(attach).await.unwrap();
    let start = StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: "chat".to_owned(),
        hook: "start".into(),
        input: json!({"message": "hi"}),
        session: None,
        caller: None,
    };
    let root = client.request(start).await.unwrap();
    asked(&provider, 1).await;
    let say = SayToCall {
        instance: instance.clone(),
        root,
        text: "and this".to_owned(),
    };
    assert!(client.request(say).await.unwrap());
    // It's heard once the reply it came during is over.
    tokio::time::sleep(Duration::from_millis(600)).await;
    provider.gate.add_permits(2);
    let conversation = notice(&mut notices, |notice| match notice {
        Notice::Message {
            conversation,
            message,
            ..
        } if message == Message::assistant("two") => Some(conversation),
        _ => None,
    })
    .await;
    assert_eq!(notice(&mut notices, ended).await, replied("two"));
    let read = ReadConversation {
        instance: instance.clone(),
        conversation,
    };
    let messages = client.request(read).await.unwrap();
    let said: Vec<_> = messages
        .iter()
        .filter(|message| **message == Message::user("and this"))
        .collect();
    assert_eq!(said.len(), 1);
    assert_eq!(idle.asked.available_permits(), 0);

    client.request(CloseInstance { instance }).await.unwrap();
    let reason = notice(&mut notices, |notice| match notice {
        Notice::Closed { reason, .. } => Some(reason),
        _ => None,
    });
    assert_eq!(reason.await, Closed::Asked);
}

/// Asks `host` how the task `id` is going until it isn't `working`.
async fn finished(host: &Arc<Host>, id: &str) -> Value {
    let listener = server::listen("127.0.0.1:0".parse().unwrap(), Mode::Local);
    let listener = listener.await.unwrap();
    let url = format!(
        "http://{}{}",
        listener.local_addr().unwrap(),
        server::EXPORTS
    );
    tokio::spawn(server::serve(listener, host.clone()));
    let http = Http {
        client: reqwest::Client::new(),
        url: url.parse().unwrap(),
    };
    let client = Stateless::new(http, "test");
    within("the task to end", async {
        loop {
            let task = client.request("tasks/get", json!({"taskId": id})).await;
            let task = task.unwrap();
            if task["status"] != "working" {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
}

#[tokio::test]
async fn test_a_task_goes_on_after_a_restart_and_any_server_knows_it() {
    let disk = Disk::new().await;
    let (host, provider) = disk.start([]).await;
    let listener = server::listen("127.0.0.1:0".parse().unwrap(), Mode::Local);
    let listener = listener.await.unwrap();
    let url = format!(
        "http://{}{}",
        listener.local_addr().unwrap(),
        server::EXPORTS
    );
    let serving = tokio::spawn(server::serve(listener, host.clone()));
    let http = Http {
        client: reqwest::Client::new(),
        url: url.parse().unwrap(),
    };
    let call = json!({"name": "chat", "arguments": {"message": "hi"}});
    let client = Stateless::new(http, "test");
    let task = client.request("tools/call", call).await.unwrap();
    let id = task["taskId"].as_str().unwrap();
    asked(&provider, 1).await;
    serving.abort();
    assert!(host.shutdown(Duration::from_secs(10)).await);

    let (host, provider) = disk.start([Message::assistant("hello")]).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    let (other, _) = disk.start_with("there", PATCHES, []).await;
    provider.gate.add_permits(1);
    for server in [&other, &host] {
        let done = finished(server, id).await;
        let result = &done["result"]["structuredContent"];
        assert_eq!(result["output"], json!({"text": "hello"}), "{done}");
        // It's kept a while, for a client to ask, and no longer.
        assert!(done["ttlMs"].as_i64().unwrap() < 330_000, "{done}");
    }
}

#[tokio::test]
async fn test_a_client_cancels_a_call_on_another_server() {
    let disk = Disk::new().await;
    let (here, provider) = disk.start_with("here", PATCHES, []).await;
    let (there, _) = disk.start_with("there", PATCHES, []).await;
    let (client, _notices) = connect(&here).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    let (client, _notices) = connect(&there).await;
    let cancel = CancelCall {
        instance: instance.clone(),
        root,
    };
    client.request(cancel).await.unwrap();
    let ended = outcome(&there, &instance, root).await;
    assert_eq!(ended, CallOutcome::Cancelled);
}

#[tokio::test]
async fn test_a_server_takes_over_when_another_stops() {
    let disk = Disk::new().await;
    let (here, provider) = disk.start_with("here", PATCHES, []).await;
    let (there, second) = disk
        .start_with("there", PATCHES, [Message::assistant("hello")])
        .await;
    let (client, mut notices) = connect(&here).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    // A client of the other server follows it from one to the other.
    second.gate.add_permits(1);
    let (client, mut following) = connect(&there).await;
    let attach = AttachInstance {
        instance: instance.clone(),
    };
    client.request(attach).await.unwrap();
    stop(here, &mut notices).await;
    assert_eq!(notice(&mut following, ended).await, replied("hello"));
    assert_eq!(outcome(&there, &instance, root).await, replied("hello"));
}

#[tokio::test]
async fn test_a_server_thats_been_replaced_stores_nothing_more() {
    let disk = Disk::new().await;
    if matches!(disk.work, Shared::Memory { .. }) {
        // Conversations are kept apart from instances there.
        return;
    }
    let (stale, provider) = disk.start([Message::assistant("too late")]).await;
    let (client, mut notices) = connect(&stale).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    // It never hears of this. It only finds that it can't store anything.
    let (host, second) = disk.start([Message::assistant("hello")]).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    provider.gate.add_permits(1);
    within("the server to notice", stale.lost()).await;
    second.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
    let messages = &second.script.seen()[0].messages;
    assert!(!messages.contains(&Message::assistant("too late")));
    stop(stale, &mut notices).await;
}

#[tokio::test]
async fn test_a_silent_servers_instances_are_taken_over() {
    let disk = Disk::new().await;
    if matches!(disk.work, Shared::Memory { .. }) {
        // Nobody notices there.
        return;
    }
    let (host, provider) = disk.start([Message::assistant("hello")]).await;
    provider.gate.add_permits(1);
    let (work, tree, _) = disk.join("silent", "another".to_owned()).await;
    let instance: InstanceRef = "left".to_owned().into();
    let kept = KeptInstance {
        instance: instance.clone(),
        owner: Identity::local().owner,
        created_at: chrono::Utc::now(),
        expires_at: None,
        single: false,
        running: 0,
        closing: None,
    };
    work.keep(&kept, RecordId::generate().as_uuid(), &[])
        .await
        .unwrap();
    let root = RecordId::generate();
    let asked = AskedCall {
        info: CallInfo {
            root,
            side: Side::Image,
            profile: "chat".to_owned(),
            session: None,
            outcome: None,
        },
        hook: "start".into(),
        input: json!({"message": "hi"}),
        caller: None,
        actor: Identity::local().actor,
    };
    assert!(work.ask(&instance, &asked).await.unwrap());
    // It never says it's running, so the other has them soon.
    drop(work);
    let taken = tokio::time::timeout(Duration::from_secs(30), async {
        while provider.asked.available_permits() == 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    taken.await.expect("another server takes over");
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
    let error = tree.apply(&[]).await.unwrap_err();
    assert!(error.is::<Lost>(), "{error:#}");
}

#[tokio::test]
async fn test_servers_take_over_after_an_outage() {
    let disk = Disk::new().await;
    let Shared::Postgres(database) = &disk.work else {
        return;
    };
    let (host, _) = disk.start([]).await;
    let (silent, tree, _) = disk.join("silent", String::new()).await;
    let name = &database.name;
    let allow = |allowed| format!("alter database {name} allow_connections {allowed}");
    run(&database.from, allow(false)).await;
    let cut =
        format!("select pg_terminate_backend(pid) from pg_stat_activity where datname = '{name}'");
    run(&database.from, cut).await;
    // Long enough for what does the jobs to give up.
    tokio::time::sleep(Duration::from_secs(8)).await;
    run(&database.from, allow(true)).await;
    drop(silent);
    let taken = tokio::time::timeout(Duration::from_secs(40), async {
        while tree.apply(&[]).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    taken.await.expect("the silent server is removed");
    let error = tree.apply(&[]).await.unwrap_err();
    assert!(error.is::<Lost>(), "{error:#}");
    assert!(host.shutdown(Duration::from_secs(10)).await);
}

// MARK: Loans

const BORROWER: &str = r#"
provider main

world Desk {
    profile files "ReadFs"
    profile shell "Shell" optional=#true
}
input desk "Desk" optional=#true wait_secs=1

export { profile reader "patch:reader" { passing desk "desk" } }

patch reader {
    input desk "Desk" optional=#true
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        using "desk"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#;

/// Returns `interface`'s tools, as a client whose own are the same lends them.
fn tools(interface: &str) -> Vec<LentTool> {
    let prelude = ivconfig::prelude().unwrap();
    let tools = prelude[interface].tools.iter();
    tools
        .map(|tool| LentTool {
            name: tool.name.clone(),
            input_schema: tool.parameters.schema.clone(),
            output_schema: tool.returns.clone(),
        })
        .collect()
}

fn files() -> IndexMap<String, Lent> {
    let profiles = IndexMap::from([("files".to_owned(), tools("ReadFs"))]);
    IndexMap::from([("desk".to_owned(), Lent { profiles })])
}

/// Starts a server whose agent reads `a.txt` of what it's lent, then says it's
/// done.
async fn borrower(disk: &Disk, address: &str) -> (Arc<Host>, Arc<Gated>) {
    let replies = [
        calls("read_file", json!({"path": "a.txt"})),
        Message::assistant("done"),
    ];
    let (host, provider) = disk.start_with(address, BORROWER, replies).await;
    provider.gate.add_permits(2);
    (host, provider)
}

/// Makes a detached instance, lends it files, and asks its agent to read one.
async fn lend(client: &Client) -> (Loan, RecordId) {
    let lending = LendInstance {
        lifetime: Lifetime::Detached { seconds: None },
        lends: files(),
    };
    let (attached, mut secrets) = client.request(lending).await.unwrap();
    let loan = Loan {
        instance: attached.info.instance,
        input: "desk".to_owned(),
        secret: secrets.shift_remove("desk").unwrap(),
        lender: RecordId::generate().as_uuid(),
    };
    let root = read(client, &loan.instance).await;
    (loan, root)
}

async fn read(client: &Client, instance: &InstanceRef) -> RecordId {
    let start = StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: "reader".to_owned(),
        hook: "start".into(),
        input: json!({"message": "read it"}),
        session: None,
        caller: None,
    };
    client.request(start).await.unwrap()
}

async fn follow(client: &Client, loan: &Loan) -> LoanNotices {
    let loan = loan.clone();
    client.request(FollowLoan { loan }).await.unwrap()
}

async fn told(notices: &mut LoanNotices) -> LoanNotice {
    let next = within("the lender to be told", notices.next());
    next.await.unwrap()
}

/// Waits for a call to `loan`, and takes it.
async fn taken(client: &Client, loan: &Loan, notices: &mut LoanNotices) -> (LoanCallId, LentCall) {
    let LoanNotice::Call { id, call } = told(notices).await else {
        panic!("it's told of something else");
    };
    assert_eq!(take(client, loan, id).await, [id]);
    (id, call)
}

async fn take(client: &Client, loan: &Loan, call: LoanCallId) -> Vec<LoanCallId> {
    let take = TakeLoanCalls {
        loan: loan.clone(),
        calls: vec![call],
    };
    client.request(take).await.unwrap()
}

async fn answer(client: &Client, loan: &Loan, call: LoanCallId, text: &str) -> bool {
    let answer = AnswerLoanCall {
        loan: loan.clone(),
        call,
        answer: LoanAnswer::Result(text.into()),
    };
    client.request(answer).await.unwrap()
}

/// What the model was last told a tool returned.
#[track_caller]
fn told_model(provider: &Gated) -> (String, bool) {
    let seen = provider.script.seen();
    match seen.last().unwrap().messages.last() {
        Some(Message::Tool { content, error, .. }) => (content.clone(), *error),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn test_a_client_makes_the_calls_to_what_it_lends_through_any_server() {
    let disk = Disk::new().await;
    let (host, provider) = borrower(&disk, "a").await;
    let (other, _) = borrower(&disk, "b").await;
    let (client, _notices) = connect(&host).await;
    // Said before anything's lent.
    let input = &client.welcome().inputs["desk"];
    assert!(input.optional && input.profiles["shell"].optional);
    assert_eq!(input.profiles["files"].interface, "ReadFs");

    let (loan, root) = lend(&client).await;
    let (elsewhere, _notices) = connect(&other).await;
    let mut notices = follow(&elsewhere, &loan).await;
    let (id, call) = taken(&elsewhere, &loan, &mut notices).await;
    assert_eq!((&*call.profile, &*call.tool), ("files", "read_file"));
    assert_eq!(call.arguments, json!({"path": "a.txt"}));
    let by = call.by.unwrap();
    assert!(by.starts_with("reader/agent"), "{by}");
    // It needn't stay connected to answer.
    drop((notices, elsewhere));
    assert!(answer(&client, &loan, id, "from the desk").await);
    assert_eq!(outcome(&host, &loan.instance, root).await, replied("done"));
    let (content, error) = told_model(&provider);
    assert!(content.contains("from the desk") && !error, "{content}");
    // Only what was lent is offered.
    assert!(!provider.script.seen()[0].tools.contains(&"bash".to_owned()));
    assert!(!answer(&client, &loan, id, "again").await);
}

#[tokio::test]
async fn test_only_its_lender_lends() {
    let disk = Disk::new().await;
    let (host, _) = borrower(&disk, "a").await;
    let (client, _notices) = connect(&host).await;
    let refused = async |client: &Client, loan: Loan| {
        let refused = client.request(FollowLoan { loan }).await;
        refused.err().expect("it's refused").to_string()
    };
    let (loan, _) = lend(&client).await;
    let guessed = Loan {
        secret: "guess".to_owned().into(),
        ..loan.clone()
    };
    let error = refused(&client, guessed).await;
    assert!(error.contains("you don't lend instance"), "{error}");
    // Even with the secret, it's the owner's.
    let bo = Identity {
        owner: "bo".into(),
        actor: "bo".into(),
    };
    let (bo, _notices) = host.connect(bo, "test").await.unwrap();
    let error = refused(&bo, loan.clone()).await;
    assert!(error.contains("no instance"), "{error}");

    // What doesn't fit, or isn't asked for, isn't borrowed.
    let lends = async |lends: IndexMap<String, Lent>| {
        let lifetime = Lifetime::Connection;
        let refused = client.request(LendInstance { lifetime, lends }).await;
        refused.err().expect("it's refused").to_string()
    };
    let profiles = |profiles: &[(&str, &str)]| {
        let profiles = profiles
            .iter()
            .map(|(name, interface)| (name.to_string(), tools(interface)));
        IndexMap::from([(
            "desk".to_owned(),
            Lent {
                profiles: profiles.collect(),
            },
        )])
    };
    let error = lends(profiles(&[("shell", "Shell")])).await;
    assert!(error.contains("needs profile `files`"), "{error}");
    let error = lends(profiles(&[("files", "Shell")])).await;
    assert!(error.contains("tool `read_file`: not provided"), "{error}");
    let mut other = files();
    let desk = other.shift_remove("desk").unwrap();
    other.insert("couch".to_owned(), desk);
    let error = lends(other).await;
    assert!(error.contains("takes no input `couch`"), "{error}");
}

#[tokio::test]
async fn test_a_lender_thats_away_or_replaced_fails_the_call() {
    let disk = Disk::new().await;
    let (host, provider) = borrower(&disk, "a").await;
    let (client, _notices) = connect(&host).await;
    // Nobody follows it.
    let (loan, root) = lend(&client).await;
    outcome(&host, &loan.instance, root).await;
    let (content, error) = told_model(&provider);
    assert!(content.contains("is away") && error, "{content}");
    assert!(content.contains("didn't run"), "{content}");

    let (host, provider) = borrower(&disk, "a").await;
    let (client, _notices) = connect(&host).await;
    let (loan, root) = lend(&client).await;
    let mut notices = follow(&client, &loan).await;
    let (id, _) = taken(&client, &loan, &mut notices).await;
    // It comes back as the same process, which still has the call.
    let mut notices = follow(&client, &loan).await;
    assert_eq!(take(&client, &loan, id).await, [id]);
    // Then it's started again.
    let again = Loan {
        lender: RecordId::generate().as_uuid(),
        ..loan.clone()
    };
    let _again = follow(&client, &again).await;
    outcome(&host, &loan.instance, root).await;
    let (content, error) = told_model(&provider);
    assert!(content.contains("started again") && error, "{content}");
    assert!(!answer(&client, &loan, id, "late").await);
    assert_eq!(take(&client, &loan, id).await, [] as [LoanCallId; 0]);
    let over = async {
        loop {
            if let LoanNotice::Returned { reason } = told(&mut notices).await {
                return reason;
            }
        }
    };
    assert_eq!(over.await, Returned::Replaced);
}

#[tokio::test]
async fn test_cancelling_a_call_tells_its_lender() {
    let disk = Disk::new().await;
    let (host, _) = borrower(&disk, "a").await;
    let (client, _notices) = connect(&host).await;
    let (loan, root) = lend(&client).await;
    let mut notices = follow(&client, &loan).await;
    let (id, _) = taken(&client, &loan, &mut notices).await;
    let instance = loan.instance.clone();
    client.request(CancelCall { instance, root }).await.unwrap();
    assert_eq!(told(&mut notices).await, LoanNotice::Cancel { id });
    assert!(!answer(&client, &loan, id, "late").await);

    let instance = loan.instance.clone();
    client.request(CloseInstance { instance }).await.unwrap();
    let closed = LoanNotice::Returned {
        reason: Returned::Closed,
    };
    assert_eq!(told(&mut notices).await, closed);
}

#[tokio::test]
async fn test_a_loan_outlasts_the_server() {
    let disk = Disk::new().await;
    let (host, _) = borrower(&disk, "a").await;
    let (client, mut notices) = connect(&host).await;
    let (loan, root) = lend(&client).await;
    let mut lent = follow(&client, &loan).await;
    let (id, _) = taken(&client, &loan, &mut lent).await;
    stop(host, &mut notices).await;

    // The call may have been partway through, so that's for the model.
    let replies = [
        calls("read_file", json!({"path": "b.txt"})),
        Message::assistant("done"),
    ];
    let (host, provider) = disk.start_with("a", BORROWER, replies).await;
    assert_eq!(host.resume().await.unwrap(), ONE);
    let (client, _notices) = connect(&host).await;
    assert!(!answer(&client, &loan, id, "late").await);
    let mut notices = follow(&client, &loan).await;
    provider.gate.add_permits(2);
    let (id, call) = taken(&client, &loan, &mut notices).await;
    assert_eq!(call.arguments, json!({"path": "b.txt"}));
    assert!(answer(&client, &loan, id, "still here").await);
    assert_eq!(outcome(&host, &loan.instance, root).await, replied("done"));
    assert!(told_model(&provider).0.contains("still here"));
}

// MARK: Who may log in

#[tokio::test]
async fn test_only_one_person_can_be_allowed_and_removing_them_closes_their_work() {
    let disk = Disk::new().await;
    // Nothing else keeps who's allowed.
    let Shared::Postgres(database) = &disk.work else {
        return;
    };
    let store = database.store().await;
    let (host, _provider) = disk.start_with("one", PATCHES, []).await;
    const ISSUER: &str = "https://login.example.com";
    let ana = store.allow(ISSUER, "ana", None).await.unwrap();
    assert_eq!(store.allow(ISSUER, "ana", None).await.unwrap(), ana);
    assert_eq!(store.owner(ISSUER, "ana").await.unwrap(), Some(ana.clone()));
    assert_eq!(
        store.owner("https://example.com", "ana").await.unwrap(),
        None
    );

    let ben = store.allow(ISSUER, "ben", None).await.unwrap_err();
    assert!(matches!(ben, AllowError::Another(owner) if owner == ana));
    let ben = store.allow(ISSUER, "ben", Some(Principal::local())).await;
    assert!(matches!(ben, Err(AllowError::Another(_))));
    let nobody = store.allow(ISSUER, "ben", Some("nobody".into())).await;
    assert!(matches!(nobody, Err(AllowError::Unknown(_))));
    // Another login of the same person's.
    let linked = store.allow(ISSUER, "ana-2", Some(ana.clone())).await;
    assert_eq!(linked.unwrap(), ana);
    let changed = store.allow(ISSUER, "ana", Some(Principal::local())).await;
    assert!(matches!(changed, Err(AllowError::Already(owner)) if owner == ana));

    let identity = |owner: Principal| Identity {
        actor: owner.clone(),
        owner,
    };
    let (hers, mut notices) = host.connect(identity(ana.clone()), "test").await.unwrap();
    let (local, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    let lifetime = Lifetime::Detached { seconds: Some(60) };
    hers.request(CreateInstance { lifetime }).await.unwrap();
    local.request(CreateInstance { lifetime }).await.unwrap();
    hers.request(CreateSession {
        profile: "chat".to_owned(),
        title: "kept".to_owned(),
    })
    .await
    .unwrap();
    let removed = store.remove(ISSUER, "ana").await.unwrap();
    let expected = Removed {
        owner: ana.clone(),
        closed: 1,
    };
    assert_eq!(removed, Some(expected));
    while !matches!(notices.recv().await.unwrap(), Notice::Closed { .. }) {}
    assert_eq!(hers.request(ListInstances {}).await.unwrap().len(), 0);
    assert_eq!(local.request(ListInstances {}).await.unwrap().len(), 1);
    assert_eq!(store.owner(ISSUER, "ana").await.unwrap(), None);
    assert_eq!(store.remove(ISSUER, "ana").await.unwrap(), None);

    // Her sessions are still hers, if she's let back in.
    store.remove(ISSUER, "ana-2").await.unwrap();
    assert_eq!(store.allowed(ISSUER).await.unwrap(), []);
    let back = store.allow(ISSUER, "ana", Some(ana.clone())).await;
    assert_eq!(back.unwrap(), ana);
    assert_eq!(store.sessions(&ana).await.unwrap().len(), 1);
}
