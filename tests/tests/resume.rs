//! Going on with what a harness left when it stopped.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;
use iv_tests::{Kept, ScriptedProvider, scratch, serve};
use ivagent::serve::{Copies, Workspace};
use ivagent::server::protocol::{
    AttachInstance, Attached, CreateInstance, InstanceRef, Lifetime, ListInstances, Notice,
    StartCall,
};
use ivagent::server::{Client, Host, Identity, Notices, Options, Resumed};
use ivagent::{
    Capability, ConversationStore, Deployment, FactoryBinding, Makes, MemoryStore, ProviderBinding,
    ProviderPath, REPLY, Registry, RemoteFactory, Services, Side,
};
use ivcore::{CallOutcome, INTERRUPTED, RecordId};
use ivllm::{Message, Provider, ProviderError, Request, Response, ToolCall};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, broadcast};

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

/// What lasts from one harness to the next.
#[derive(Default)]
struct Disk {
    store: Arc<MemoryStore>,
    kept: Arc<Kept>,
    factories: IndexMap<String, FactoryBinding>,
}

impl Disk {
    /// Starts a harness of `patches` whose agents answer with `replies`, once
    /// let through.
    #[track_caller]
    fn start_with(
        &self,
        patches: &str,
        replies: impl IntoIterator<Item = Message>,
    ) -> (Arc<Host>, Arc<Gated>) {
        let provider = Arc::new(Gated {
            script: ScriptedProvider::new(replies),
            asked: Semaphore::new(0),
            gate: Semaphore::new(0),
        });
        let config = ivconfig::Config::parse(patches, Path::new("iv.kdl")).unwrap();
        let events = broadcast::channel(64).0;
        let services = Services {
            store: self.store.clone(),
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
        let runtime = ivconfig::build(&config)
            .unwrap()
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
            harness: ivcore::spawn(Some(self.kept.clone())),
            runtime,
            store: self.store.clone(),
            events,
            triggers: Vec::new(),
            limit: Duration::from_secs(3600),
            grace: Duration::ZERO,
            work: Some(self.kept.clone()),
        });
        (host, provider)
    }

    #[track_caller]
    fn start(&self, replies: impl IntoIterator<Item = Message>) -> (Arc<Host>, Arc<Gated>) {
        self.start_with(PATCHES, replies)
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
    let lifetime = Lifetime::Detached { seconds: None };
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
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let lifetime = Lifetime::Connection;
    let brief = client.request(CreateInstance { lifetime }).await.unwrap();
    let (instance, root) = call(&client, "chat").await;
    let mut before = client.request(ListInstances {}).await.unwrap();
    before.retain(|info| info.instance != brief.info.instance);
    asked(&provider, 1).await;
    assert!(host.shutdown(Duration::from_secs(10)).await);
    let closed: Vec<_> = std::iter::from_fn(|| notices.try_recv().ok())
        .filter_map(|notice| match notice {
            Notice::Closed { instance, .. } => Some(instance),
            _ => None,
        })
        .collect();
    assert_eq!(closed, [brief.info.instance]);

    let (host, provider) = disk.start([Message::assistant("hello")]);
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
    assert_eq!(disk.kept.tree(root), []);
}

#[tokio::test]
async fn test_a_call_goes_on_through_several_restarts() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    for _ in 0..2 {
        let (host, provider) = disk.start([]);
        assert_eq!(host.resume().await.unwrap(), ONE);
        let (_client, mut notices) = connect(&host).await;
        asked(&provider, 1).await;
        stop(host, &mut notices).await;
    }
    let (host, provider) = disk.start([Message::assistant("hello")]);
    host.resume().await.unwrap();
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
}

#[tokio::test]
async fn test_an_interrupted_tool_call_is_left_to_the_model() {
    let disk = Disk::default();
    let (host, provider) = disk.start([calls("help", json!({"message": "help"}))]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    // The helper's own request is held.
    provider.gate.add_permits(1);
    asked(&provider, 2).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start([Message::assistant("never mind")]);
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
    let disk = Disk::default();
    // Each asks for a tool that doesn't exist.
    let (host, provider) = disk.start([calls("a", json!({})), calls("b", json!({}))]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    provider.gate.add_permits(2);
    asked(&provider, 3).await;
    stop(host, &mut notices).await;

    let replies = [calls("c", json!({})), Message::assistant("out of turns")];
    let (host, provider) = disk.start(replies);
    host.resume().await.unwrap();
    provider.gate.add_permits(2);
    let ended = outcome(&host, &instance, root).await;
    assert_eq!(ended, replied("out of turns"));
}

#[tokio::test]
async fn test_a_reply_that_was_stored_isnt_asked_for_again() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    // As if it stopped between storing the reply and returning it.
    let tree = disk.kept.tree(root);
    let record = tree.iter().map(|record| record.id).max().unwrap();
    let conversation = disk.store.held_by(record).await.unwrap().unwrap();
    let reply = Message::assistant("already said");
    disk.store.append(conversation, &reply).await.unwrap();

    let (host, provider) = disk.start([]);
    host.resume().await.unwrap();
    let ended = outcome(&host, &instance, root).await;
    assert_eq!(ended, replied("already said"));
    assert_eq!(provider.asked.available_permits(), 0);
}

// MARK: Calls

#[tokio::test]
async fn test_an_interrupted_call_node_takes_its_error_output() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "direct").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start([]);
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
    let disk = Disk::default();
    let (host, provider) = disk.start([Message::assistant("hello")]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    provider.gate.add_permits(1);
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
    drop(client);
    while notices.try_recv().is_ok() {}
    stop(host, &mut notices).await;

    let (host, _provider) = disk.start([]);
    let resumed = host.resume().await.unwrap();
    assert_eq!((resumed.instances, resumed.calls), (1, 0));
    assert_eq!(outcome(&host, &instance, root).await, replied("hello"));
}

// MARK: What can't go on

#[tokio::test]
async fn test_a_call_of_another_image_fails() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let changed = PATCHES.replace("max_turns 3", "max_turns 4");
    let (host, _provider) = disk.start_with(&changed, []);
    assert_eq!(host.resume().await.unwrap().failed, 1);
    let error = failed(outcome(&host, &instance, root).await);
    assert!(error.contains("another image"), "{error}");
    assert_eq!(disk.kept.tree(root), []);
    // The instance is still of use.
    let (client, _notices) = connect(&host).await;
    assert_eq!(client.request(ListInstances {}).await.unwrap().len(), 1);
}

/// Restarts while an agent that has read a file of its instance is thinking,
/// and returns how the call ends.
async fn restart_after_reading(name: &str, copies: bool) -> CallOutcome {
    let disk = Disk {
        factories: boxes(name, copies),
        ..Disk::default()
    };
    let read = calls("read_file", json!({"path": "a.txt"}));
    let (host, provider) = disk.start_with(READER, [read]);
    let (client, mut notices) = connect(&host).await;
    let (instance, root) = call(&client, "reader").await;
    provider.gate.add_permits(1);
    asked(&provider, 2).await;
    stop(host, &mut notices).await;

    let (host, provider) = disk.start_with(READER, [Message::assistant("read it")]);
    host.resume().await.unwrap();
    provider.gate.add_permits(1);
    let ended = outcome(&host, &instance, root).await;
    // What's gone is only held against the calls that used it.
    assert!(disk.kept.instances.lock().unwrap()[0].made.is_empty());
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
async fn test_an_instance_past_its_limit_isnt_resumed() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (_, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;
    {
        let mut instances = disk.kept.instances.lock().unwrap();
        let kept = &mut instances[0].instance;
        kept.expires_at = kept.created_at;
    }
    let (host, _provider) = disk.start([]);
    assert_eq!(host.resume().await.unwrap(), Resumed::default());
    assert!(disk.kept.instances.lock().unwrap().is_empty());
    assert_eq!(disk.kept.tree(root), []);
}

#[tokio::test]
async fn test_discarding_closes_what_was_left() {
    let disk = Disk::default();
    let (host, provider) = disk.start([]);
    let (client, mut notices) = connect(&host).await;
    let (_, root) = call(&client, "chat").await;
    asked(&provider, 1).await;
    stop(host, &mut notices).await;

    let (host, _provider) = disk.start([]);
    assert_eq!(host.discard().await.unwrap(), 1);
    assert_eq!(host.resume().await.unwrap(), Resumed::default());
    assert_eq!(disk.kept.tree(root), []);
}
