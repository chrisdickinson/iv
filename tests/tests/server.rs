//! A harness served to clients: whose things each can see, and how long work
//! lasts.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use indexmap::IndexMap;
use iv_tests::login::{Approving, CLIENT, Issuer};
use iv_tests::{ScriptedProvider, relay, scratch};
use ivagent::mcp::stateless::{Http, Message as StatelessMessage, Stateless};
use ivagent::mcp::{self, McpServer, Transport};
use ivagent::server::protocol::{
    AttachInstance, Attached, CallInfo, CancelCall, CloseInstance, Closed, CreateInstance,
    CreateSession, InstanceRef, Lifetime, ListInstances, ListSessions, Notice, ReadConversation,
    ReadSession, ResumeInstance, SayToCall, SessionRef, StartCall,
};
use ivagent::server::{
    self, Client, Host, Hosted, Identities, Identity, LoggedOut, Login, MemoryWork, Mode,
    NotAllowed, Notices, Options, Reach,
};
use ivagent::{
    Capability, Connection, Deployment, MemoryStore, ProviderBinding, ProviderPath, REPLY,
    Registry, START, Scope, Services, Side,
};
use ivcore::{CallOutcome, Principal};
use ivllm::{Delta, Deltas, Message, Part, Provider, ProviderError, Request, Response, ToolCall};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, broadcast};

const PATCHES: &str = r#"
provider main

world helpers { profile helper "patch:helper" { as "start" } }
instance helpers "helpers"

export {
    profile chat "patch:chat" { passing helpers "helpers" }
    profile echo "patch:echo"
}

patch chat {
    description "Answers a message."
    input helpers "helpers"
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        using "helpers"
        reply "reply"
    }
    terminal reply { param text "string" }
}

patch echo {
    hook once {
        param text "string"
        out "said"
    }
    hook again {
        param text "string"
        out "said"
    }
    terminal said { param text "string" }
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

/// Holds each request of a [`ScriptedProvider`] until it's let through.
#[derive(Debug)]
struct Gated {
    script: ScriptedProvider,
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
        self.gate.acquire().await.unwrap().forget();
        self.script.complete(request).await
    }

    /// Writes [`DRAFT`] before it's let through.
    async fn stream(
        &self,
        request: Request<'_>,
        deltas: Deltas<'_>,
    ) -> Result<Response, ProviderError> {
        for (part, text) in DRAFT {
            let text = text.to_owned();
            deltas(Delta { part, text });
            // Long enough that each is published on its own.
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        self.complete(request).await
    }
}

/// What a [`Gated`] provider's messages begin with, as it tells it.
const DRAFT: [(Part, &str); 4] = [
    (Part::Reasoning, "A greet"),
    (Part::Reasoning, "ing."),
    (Part::Content, "hé"),
    (Part::Content, "l"),
];

/// Returns a host whose agents answer with `replies`, once let through, and
/// give detached instances no more than `limit`.
#[track_caller]
fn host(limit: Duration, replies: impl IntoIterator<Item = Message>) -> (Arc<Host>, Arc<Gated>) {
    let provider = Arc::new(Gated {
        script: ScriptedProvider::new(replies),
        gate: Semaphore::new(0),
    });
    let config = ivconfig::Config::parse(PATCHES, Path::new("iv.kdl")).unwrap();
    let store = Arc::new(MemoryStore::default());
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
    let runtime = ivconfig::build(&config)
        .unwrap()
        .link(Deployment {
            registry: &Registry::builtin(),
            services: &services,
            providers: &IndexMap::from([("main".to_owned(), binding)]),
            instances: &IndexMap::new(),
            factories: &IndexMap::new(),
            runner: None,
            root: Path::new("."),
        })
        .unwrap();
    let host = Host::new(Options {
        harness: ivcore::spawn(None),
        runtime,
        store,
        events,
        triggers: Vec::new(),
        limit,
        work: Arc::new(MemoryWork::new(Duration::from_millis(500))),
    });
    (host, provider)
}

const HOUR: Duration = Duration::from_secs(3600);

fn identity(owner: &str, actor: &str) -> Identity {
    Identity {
        owner: owner.into(),
        actor: actor.into(),
    }
}

async fn create(client: &Client, lifetime: Lifetime) -> InstanceRef {
    let created = client.request(CreateInstance { lifetime }).await.unwrap();
    created.info.instance
}

fn start(instance: &InstanceRef, session: Option<SessionRef>) -> StartCall {
    StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: "chat".to_owned(),
        hook: START.into(),
        input: json!({"message": "hi"}),
        session,
        caller: Some("test".to_owned()),
    }
}

/// Returns what `pick` makes of the first notice it takes.
#[track_caller]
fn next<T>(
    notices: &mut Notices,
    mut pick: impl FnMut(Notice) -> Option<T>,
) -> impl Future<Output = T> {
    let at = std::panic::Location::caller();
    async move {
        let found = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notice = notices.recv().await.expect("the harness is connected");
                if let Some(found) = pick(notice) {
                    return found;
                }
            }
        });
        found
            .await
            .unwrap_or_else(|_| panic!("no such notice, waiting at {at}"))
    }
}

fn ended(notice: Notice) -> Option<CallOutcome> {
    match notice {
        Notice::Ended { outcome, .. } => Some(outcome),
        _ => None,
    }
}

fn replied(text: &str) -> CallOutcome {
    CallOutcome::Returned {
        terminal: REPLY.into(),
        data: json!({"text": text}),
    }
}

fn calls_helper() -> Message {
    Message::Assistant {
        content: String::new(),
        reasoning: None,
        native: None,
        tool_calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: "start".to_owned(),
            arguments: json!({"message": "help"}),
        }],
    }
}

// MARK: Messages being written

#[tokio::test]
async fn test_a_message_is_told_of_as_its_written_then_whole() {
    let (host, provider) = host(HOUR, [Message::assistant("héllo")]);
    let (ada, mut notices) = host.connect(identity("ada", "ada"), "test").await.unwrap();
    let (bo, mut others) = host.connect(identity("bo", "bo"), "test").await.unwrap();
    let instance = create(&ada, Lifetime::Connection).await;
    create(&bo, Lifetime::Connection).await;
    let root = ada.request(start(&instance, None)).await.unwrap();

    let (mut reasoning, mut content) = (String::new(), String::new());
    while (reasoning.as_str(), content.as_str()) != ("A greeting.", "hél") {
        let delta = |notice| match notice {
            Notice::Delta {
                root: of,
                part,
                at,
                text,
                ..
            } => Some((of, part, at, text)),
            _ => None,
        };
        let (of, part, at, text) = next(&mut notices, delta).await;
        assert_eq!(of, root);
        let written = match part {
            Part::Reasoning => &mut reasoning,
            Part::Content => &mut content,
        };
        assert_eq!(at, written.len());
        written.push_str(&text);
    }

    provider.gate.add_permits(1);
    let message = next(&mut notices, |notice| match notice {
        Notice::Message { message, .. } => Some(message),
        Notice::Delta { text, .. } => panic!("`{text}` was told twice"),
        _ => None,
    });
    assert_eq!(message.await, Message::assistant("héllo"));
    assert_eq!(next(&mut notices, ended).await, replied("héllo"));
    // One more answer, so any notice sent before it has arrived.
    bo.request(ListSessions {}).await.unwrap();
    while let Ok(notice) = others.try_recv() {
        assert!(!matches!(notice, Notice::Delta { .. }), "{notice:?}");
    }
}

// MARK: Owners

#[tokio::test]
async fn test_owners_see_nothing_of_each_other() {
    let (host, provider) = host(HOUR, [Message::assistant("hello")]);
    let (ada, mut hers) = host.connect(identity("ada", "ada"), "test").await.unwrap();
    let (bo, mut others) = host.connect(identity("bo", "bo"), "test").await.unwrap();
    let instance = create(&ada, Lifetime::Connection).await;
    let own = create(&bo, Lifetime::Connection).await;
    let session = CreateSession {
        profile: "chat".to_owned(),
        title: "secret".to_owned(),
    };
    let session = ada.request(session).await.unwrap().signed;
    let root = ada
        .request(start(&instance, Some(session.clone())))
        .await
        .unwrap();
    let conversation = next(&mut hers, |notice| match notice {
        Notice::Message { conversation, .. } => Some(conversation),
        _ => None,
    })
    .await;

    #[track_caller]
    fn refused<T: std::fmt::Debug>(result: anyhow::Result<T>, what: &str) {
        let error = result.unwrap_err().to_string();
        assert!(error.contains(&format!("no {what} `")), "{error}");
    }
    let there = || instance.clone();
    let attach = AttachInstance { instance: there() };
    refused(bo.request(attach).await, "instance");
    refused(bo.request(start(&instance, None)).await, "instance");
    let cancel = CancelCall {
        instance: there(),
        root,
    };
    refused(bo.request(cancel).await, "instance");
    let say = SayToCall {
        instance: there(),
        root,
        text: "psst".to_owned(),
    };
    refused(bo.request(say).await, "instance");
    let close = CloseInstance { instance: there() };
    refused(bo.request(close).await, "instance");
    let read = ReadSession {
        session: session.clone(),
    };
    refused(bo.request(read).await, "session");
    // Naming another's call, session or conversation in one's own instance.
    let cancel = CancelCall {
        instance: own.clone(),
        root,
    };
    refused(bo.request(cancel).await, "call");
    refused(bo.request(start(&own, Some(session))).await, "session");
    let read = ReadConversation {
        instance: own.clone(),
        conversation,
    };
    refused(bo.request(read).await, "conversation");
    let listed = bo.request(ListInstances {}).await.unwrap();
    let listed: Vec<_> = listed.into_iter().map(|info| info.instance).collect();
    assert_eq!(listed, [own]);
    assert_eq!(bo.request(ListSessions {}).await.unwrap(), []);

    provider.gate.add_permits(1);
    assert_eq!(next(&mut hers, ended).await, replied("hello"));
    assert_eq!(ada.request(ListSessions {}).await.unwrap().len(), 1);
    // One more answer, so any notice sent before it has arrived.
    bo.request(ListSessions {}).await.unwrap();
    while let Ok(notice) = others.try_recv() {
        let Notice::Tree { records, .. } = notice else {
            panic!("{notice:?}");
        };
        assert_eq!(records, []);
    }
}

#[tokio::test]
async fn test_an_owners_actors_share_instances_and_are_told_apart() {
    let (host, provider) = host(HOUR, [Message::assistant("hello")]);
    let (laptop, _notices) = host
        .connect(identity("ada", "laptop"), "test")
        .await
        .unwrap();
    let (phone, mut notices) = host
        .connect(identity("ada", "phone"), "test")
        .await
        .unwrap();
    let instance = create(&laptop, Lifetime::Connection).await;
    let attach = AttachInstance {
        instance: instance.clone(),
    };
    phone.request(attach).await.unwrap();
    phone.request(start(&instance, None)).await.unwrap();
    let actor = next(&mut notices, |notice| match notice {
        Notice::Tree { records, .. } => records.first().map(|record| record.actor.clone()),
        _ => None,
    })
    .await;
    assert_eq!(actor, Some("phone".into()));
    provider.gate.add_permits(1);
    assert_eq!(next(&mut notices, ended).await, replied("hello"));
}

#[tokio::test]
async fn test_what_a_call_starts_belongs_to_its_instance() {
    let (host, provider) = host(
        HOUR,
        [
            calls_helper(),
            Message::assistant("helped"),
            Message::assistant("done"),
        ],
    );
    let (ada, mut notices) = host.connect(identity("ada", "ada"), "test").await.unwrap();
    let instance = create(&ada, Lifetime::Connection).await;
    ada.request(start(&instance, None)).await.unwrap();
    provider.gate.add_permits(1);
    // The helper's own frame, two calls deep, and its conversation.
    let helper = |agent: &str| agent.starts_with("helper/");
    let conversation = next(&mut notices, |notice| match notice {
        Notice::Message {
            agent,
            conversation,
            ..
        } if helper(&agent) => Some(conversation),
        _ => None,
    })
    .await;
    let actors: Vec<_> = next(&mut notices, |notice| match notice {
        Notice::Tree { records, .. } => {
            let roots = records.iter().filter(|record| record.parent.is_none());
            let actors: Vec<_> = roots.map(|record| record.actor.clone()).collect();
            (actors.len() > 1).then_some(actors)
        }
        _ => None,
    })
    .await;
    assert!(actors.iter().all(|actor| *actor == Some("ada".into())));
    provider.gate.add_permits(2);
    assert_eq!(next(&mut notices, ended).await, replied("done"));
    let read = ReadConversation {
        instance,
        conversation,
    };
    let messages = ada.request(read).await.unwrap();
    assert_eq!(messages.last(), Some(&Message::assistant("helped")));
}

// MARK: Lifetimes

#[tokio::test]
async fn test_disconnecting_closes_only_what_lasts_as_long_as_the_connection() {
    let (host, provider) = host(HOUR, [Message::assistant("still here")]);
    let (first, notices) = host.connect(Identity::local(), "test").await.unwrap();
    let brief = create(&first, Lifetime::Connection).await;
    let detached = create(&first, Lifetime::Detached { seconds: None }).await;
    let (second, mut watching) = host.connect(Identity::local(), "test").await.unwrap();
    let attach = AttachInstance {
        instance: brief.clone(),
    };
    second.request(attach).await.unwrap();
    first.request(start(&brief, None)).await.unwrap();
    let root = first.request(start(&detached, None)).await.unwrap();
    drop((first, notices));

    // The call ends with the instance.
    assert_eq!(next(&mut watching, ended).await, CallOutcome::Cancelled);
    let reason = next(&mut watching, |notice| match notice {
        Notice::Closed { reason, .. } => Some(reason),
        _ => None,
    })
    .await;
    assert_eq!(reason, Closed::Disconnected);

    let attach = AttachInstance {
        instance: detached.clone(),
    };
    let Attached { info, calls } = second.request(attach).await.unwrap();
    assert_eq!((info.instance, info.running), (detached.clone(), 1));
    assert_eq!((calls[0].root, &calls[0].outcome), (root, &None));
    provider.gate.add_permits(1);
    assert_eq!(next(&mut watching, ended).await, replied("still here"));
    // Whoever attaches later is told how it went.
    let (third, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    let attach = AttachInstance { instance: detached };
    let calls = third.request(attach).await.unwrap().calls;
    let [CallInfo { outcome, .. }] = calls.as_slice() else {
        panic!("{calls:?}");
    };
    assert_eq!(*outcome, Some(replied("still here")));
}

#[tokio::test]
async fn test_a_detached_instance_closes_at_its_limit() {
    // The host's, as the client asks for more.
    let (host, _provider) = host(Duration::from_millis(200), []);
    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&client, Lifetime::Detached { seconds: Some(60) }).await;
    client.request(start(&instance, None)).await.unwrap();
    assert_eq!(next(&mut notices, ended).await, CallOutcome::Cancelled);
    let reason = next(&mut notices, |notice| match notice {
        Notice::Closed { reason, .. } => Some(reason),
        _ => None,
    })
    .await;
    assert_eq!(reason, Closed::Expired);
    assert_eq!(client.request(ListInstances {}).await.unwrap(), []);
}

#[tokio::test]
async fn test_resuming_holds_an_instance_in_the_earlier_connections_place() {
    let (host, _provider) = host(HOUR, []);
    // One the harness hasn't noticed is gone yet.
    let (first, notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&first, Lifetime::Connection).await;
    let (second, others) = host.connect(Identity::local(), "test").await.unwrap();
    let resume = ResumeInstance {
        instance: instance.clone(),
    };
    second.request(resume).await.unwrap();
    let (watcher, mut watching) = host.connect(Identity::local(), "test").await.unwrap();
    watcher.request(AttachInstance { instance }).await.unwrap();

    drop((first, notices));
    let closed = |notice| match notice {
        Notice::Closed { reason, .. } => Some(reason),
        _ => None,
    };
    let early = tokio::time::timeout(Duration::from_millis(100), next(&mut watching, closed));
    assert!(early.await.is_err());
    drop((second, others));
    assert_eq!(next(&mut watching, closed).await, Closed::Disconnected);
}

// MARK: Calls

#[tokio::test]
async fn test_a_running_call_hears_what_its_told() {
    let replies = [Message::assistant("one"), Message::assistant("two")];
    let (host, provider) = host(HOUR, replies);
    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&client, Lifetime::Connection).await;
    let root = client.request(start(&instance, None)).await.unwrap();
    next(&mut notices, |notice| {
        matches!(
            notice,
            Notice::Message {
                message: Message::User { .. },
                ..
            }
        )
        .then_some(())
    })
    .await;
    let say = |text: &str| SayToCall {
        instance: instance.clone(),
        root,
        text: text.to_owned(),
    };
    // It listens from just after its first message.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !client.request(say("and another thing")).await.unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    provider.gate.add_permits(2);
    assert_eq!(next(&mut notices, ended).await, replied("two"));
    let heard = provider.script.seen()[1].messages.iter().any(
        |message| matches!(message, Message::User { content, .. } if content == "and another thing"),
    );
    assert!(heard);
    assert!(!client.request(say("too late")).await.unwrap());
}

#[tokio::test]
async fn test_shutting_down_cancels_whats_running() {
    let (host, _provider) = host(HOUR, []);
    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&client, Lifetime::Detached { seconds: None }).await;
    client.request(start(&instance, None)).await.unwrap();
    assert!(host.shutdown(Duration::from_secs(10)).await);
    assert_eq!(next(&mut notices, ended).await, CallOutcome::Cancelled);
}

#[tokio::test]
async fn test_a_call_is_only_in_the_session_its_given() {
    let replies = ["one", "two"].map(Message::assistant);
    let (host, provider) = host(HOUR, replies);
    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&client, Lifetime::Connection).await;
    provider.gate.add_permits(2);
    client.request(start(&instance, None)).await.unwrap();
    next(&mut notices, ended).await;
    assert_eq!(client.request(ListSessions {}).await.unwrap(), []);

    // One that another profile began.
    let session = CreateSession {
        profile: "echo".to_owned(),
        title: "hi".to_owned(),
    };
    let session = client.request(session).await.unwrap().signed;
    let call = start(&instance, Some(session.clone()));
    client.request(call).await.unwrap();
    next(&mut notices, ended).await;
    let entries = client.request(ReadSession { session }).await.unwrap();
    assert!(!entries.is_empty());
}

// MARK: HTTP

/// Serves `host`, returning where.
async fn listen(host: Arc<Host>) -> std::net::SocketAddr {
    let listener = server::listen("127.0.0.1:0".parse().unwrap(), Mode::Local);
    let listener = listener.await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(server::serve(listener, host));
    address
}

#[tokio::test]
async fn test_a_client_calls_over_http() {
    let (host, provider) = host(HOUR, [Message::assistant("hello")]);
    let url = format!("http://{}", listen(host.clone()).await);
    let (client, mut notices) = server::dial(&url, "test").await.unwrap();
    let instance = create(&client, Lifetime::Connection).await;
    client.request(start(&instance, None)).await.unwrap();
    provider.gate.add_permits(1);
    assert_eq!(next(&mut notices, ended).await, replied("hello"));

    // Hanging up closes the instance, as in one process.
    let (other, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    assert_eq!(other.request(ListInstances {}).await.unwrap().len(), 1);
    drop((client, notices));
    until_no_instances(&other).await;
}

#[tokio::test]
async fn test_a_dropped_connection_leaves_time_to_resume() {
    let (host, provider) = host(HOUR, [Message::assistant("still here")]);
    let (address, relaying) = relay(listen(host.clone()).await).await;
    let url = format!("http://{address}");
    let (client, mut notices) = server::dial(&url, "test").await.unwrap();
    let resumed = create(&client, Lifetime::Connection).await;
    let left = create(&client, Lifetime::Connection).await;
    let root = client.request(start(&resumed, None)).await.unwrap();
    relaying.abort();
    while notices.recv().await.is_some() {}
    assert!(!client.is_connected());

    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let resume = ResumeInstance {
        instance: resumed.clone(),
    };
    let calls = client.request(resume).await.unwrap().calls;
    assert_eq!((calls[0].root, &calls[0].outcome), (root, &None));
    let attach = AttachInstance {
        instance: left.clone(),
    };
    client.request(attach).await.unwrap();
    // The one nobody came back for goes, and the other stays.
    let closed = next(&mut notices, |notice| match notice {
        Notice::Closed { instance, reason } => Some((instance, reason)),
        _ => None,
    });
    assert_eq!(closed.await, (left, Closed::Disconnected));
    provider.gate.add_permits(1);
    assert_eq!(next(&mut notices, ended).await, replied("still here"));
}

// MARK: MCP

/// Serves `host`, returning where its exports are.
async fn serve_mcp(host: Arc<Host>) -> String {
    format!("http://{}{}", listen(host).await, server::EXPORTS)
}

/// Returns a request in [`mcp::server::STATELESS_VERSION`], as it asks for one.
fn stateless(url: &str, method: &str, mut params: Value) -> reqwest::RequestBuilder {
    let version = mcp::server::STATELESS_VERSION;
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(version);
    params["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({});
    let mut request = reqwest::Client::new()
        .post(url)
        .header("mcp-protocol-version", version)
        .header("mcp-method", method);
    if let Some(name) = params["name"].as_str() {
        request = request.header("mcp-name", name);
    }
    request.json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
}

/// Returns the next message of a response that's a stream of them.
async fn event(response: &mut reqwest::Response, read: &mut String) -> Option<Value> {
    loop {
        if let Some((event, rest)) = read.split_once("\n\n") {
            let data = event.strip_prefix("data: ").map(str::to_owned);
            *read = rest.to_owned();
            if let Some(data) = data {
                return Some(serde_json::from_str(&data).unwrap());
            }
            continue;
        }
        let chunk = tokio::time::timeout(Duration::from_secs(10), response.chunk());
        let chunk = chunk.await.expect("it says more").unwrap()?;
        read.push_str(std::str::from_utf8(&chunk).unwrap());
    }
}

/// Waits until every instance `client` can see is closed.
async fn until_no_instances(client: &Client) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !client.request(ListInstances {}).await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the instances close");
}

#[tokio::test]
async fn test_exports_are_mcp_tools_another_harness_can_call() {
    let (host, provider) = host(HOUR, [Message::assistant("hello")]);
    let url = serve_mcp(host.clone()).await;
    let auth = mcp::Auth::None;
    let client = McpServer::new(Transport::Http { url, auth })
        .open(&Scope::Runner)
        .await
        .unwrap();
    let offers = client.tools().await.unwrap();
    let offered: Vec<_> = offers
        .iter()
        .map(|offer| (offer.name.as_str(), offer.description.as_deref().unwrap()))
        .collect();
    let echo = |hook| format!("Calls the `echo` patch through its `{hook}` hook.");
    let (once, again) = (echo("once"), echo("again"));
    assert_eq!(
        offered,
        [
            ("chat", "Answers a message."),
            ("echo_once", &once),
            ("echo_again", &again),
        ]
    );
    provider.gate.add_permits(1);
    let result = client.call("chat", json!({"message": "hi"})).await.unwrap();
    assert_eq!(result["terminal"], "reply");
    assert_eq!(result["output"], json!({"text": "hello"}));
    let returns = offers[0].returns.as_ref().unwrap();
    returns.validate(&result).unwrap();
    let mut elsewhere = result;
    elsewhere["terminal"] = json!("said");
    returns.validate(&elsewhere).unwrap_err();
    // One that runs no agent has no session.
    let result = client.call("echo_again", json!({"text": "hi"})).await;
    let returned = json!({"terminal": "said", "output": {"text": "hi"}});
    assert_eq!(result.unwrap(), returned);
    let error = client.call("chat", json!({"text": "hi"})).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("invalid input for `start`"), "{error}");
    // A patch the image doesn't export.
    let error = client.call("helper", json!({"message": "hi"})).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("no tool `helper`"), "{error}");

    // Each call's instance closes once it's answered.
    let (watching, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    until_no_instances(&watching).await;
}

#[tokio::test]
async fn test_an_mcp_call_continues_the_session_it_names() {
    let replies = ["one", "two", "three"].map(Message::assistant);
    let (host, provider) = host(HOUR, replies);
    let url = serve_mcp(host.clone()).await;
    let auth = mcp::Auth::None;
    let client = McpServer::new(Transport::Http { url, auth })
        .open(&Scope::Runner)
        .await
        .unwrap();
    let (watching, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    let call = async |arguments: Value| client.call("chat", arguments).await;
    let refused = async |session: &str| {
        let arguments = json!({"message": "hi", "session_id": session});
        call(arguments).await.unwrap_err().to_string()
    };

    // A call that can't start leaves no session behind.
    call(json!({"text": "hi"})).await.unwrap_err();
    assert_eq!(watching.request(ListSessions {}).await.unwrap(), []);

    provider.gate.add_permits(1);
    let first = call(json!({"message": "first"})).await.unwrap();
    let session = first["session_id"].as_str().unwrap();

    let again = json!({"message": "second", "session_id": session});
    let (second, ()) = tokio::join!(call(again), async {
        let running = async {
            loop {
                let instances = watching.request(ListInstances {}).await.unwrap();
                if instances.iter().any(|instance| instance.running > 0) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let running = tokio::time::timeout(Duration::from_secs(10), running);
        running.await.expect("the second call starts");
        // It has the conversation, so a third would be in another.
        let error = refused(session).await;
        assert!(error.contains("still answering"), "{error}");
        provider.gate.add_permits(1);
    });
    let second = second.unwrap();
    assert_eq!(second["output"], json!({"text": "two"}));
    assert_eq!(second["session_id"], session);

    // Without one, a call is in a session of its own.
    provider.gate.add_permits(1);
    let third = call(json!({"message": "third"})).await.unwrap();
    assert_ne!(third["session_id"], session);

    let sessions = watching.request(ListSessions {}).await.unwrap();
    let titles: Vec<_> = sessions.iter().map(|s| s.session.title.as_str()).collect();
    assert_eq!(titles, ["third", "first"]);
    let id = sessions[1].session.id;
    let said = watching
        .request(ReadSession {
            session: sessions[1].signed.clone(),
        })
        .await
        .unwrap();
    assert!(said.iter().all(|e| e.conversation == said[0].conversation));
    let said: Vec<_> = said
        .iter()
        .filter_map(|entry| match &entry.message {
            Message::User { content, .. } | Message::Assistant { content, .. } => {
                Some(content.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(said, ["first", "one", "second", "two"]);

    // Knowing which session it is doesn't do: only an id that was given does.
    let other = sessions[0].session.id.to_string();
    let forged = session.replace(&id.to_string(), &other);
    for session in [&id.to_string(), &forged, "", "nonsense"] {
        let error = refused(session).await;
        assert!(error.contains("no session"), "{error}");
    }
}

#[tokio::test]
async fn test_an_mcp_client_is_told_what_models_write() {
    let (host, provider) = host(
        HOUR,
        [
            calls_helper(),
            Message::assistant("helped"),
            Message::assistant("héllo"),
        ],
    );
    let url = serve_mcp(host).await;
    let params = json!({
        "name": "chat",
        "arguments": {"message": "hi"},
        "_meta": {"progressToken": "t"},
    });
    let mut response = stateless(&url, "tools/call", params).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let (mut read, mut told) = (String::new(), 0);
    let mut messages: Vec<String> = Vec::new();
    // By agent and part, as `iv/delta` puts it together.
    let mut written: IndexMap<(String, String), String> = IndexMap::new();
    let answer = loop {
        let event = event(&mut response, &mut read).await.expect("an answer");
        let params = &event["params"];
        if event["method"].is_null() {
            break event;
        }
        assert_eq!(event["method"], "notifications/progress");
        assert_eq!(params["progressToken"], "t");
        let progress = params["progress"].as_u64().unwrap();
        assert!(progress > told, "{progress} after {told}");
        told = progress;
        messages.push(params["message"].as_str().unwrap().to_owned());
        let delta = &params["_meta"]["iv/delta"];
        let text = |key: &str| delta[key].as_str().unwrap().to_owned();
        let so_far = written.entry((text("agent"), text("part"))).or_default();
        so_far.truncate(delta["at"].as_u64().unwrap() as usize);
        so_far.push_str(&text("text"));
        // It's told before the model is done.
        if messages.last().unwrap().ends_with("hél") {
            provider.gate.add_permits(1);
        }
    };
    let result = &answer["result"];
    assert_eq!(answer["id"], 1);
    assert_eq!(result["resultType"], "complete");
    let output = json!({"text": "héllo"});
    assert_eq!(result["structuredContent"]["output"], output);
    let of = |agent: &str, part: &str| written[&(agent.to_owned(), part.to_owned())].as_str();
    assert_eq!(of("chat/agent", "reasoning"), "A greeting.");
    assert_eq!(of("chat/agent", "content"), "héllo");
    // A subagent's says whose it is.
    for expected in ["A greeting.", "helper/agent: hél", "héllo"] {
        assert!(messages.iter().any(|m| m == expected), "{messages:?}");
    }
    assert_eq!(event(&mut response, &mut read).await, None);
}

#[tokio::test]
async fn test_hanging_up_on_an_mcp_call_cancels_it() {
    let (host, _provider) = host(HOUR, []);
    let (watching, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let url = serve_mcp(host).await;
    let params = json!({"name": "chat", "arguments": {"message": "hi"}});
    let response = stateless(&url, "tools/call", params).send().await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let listed = watching.request(ListInstances {}).await.unwrap();
            if let [info] = listed.as_slice()
                && info.running == 1
            {
                return info.instance.clone();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let instance = started.await.expect("the call starts");
    watching.request(AttachInstance { instance }).await.unwrap();
    drop(response);
    assert_eq!(next(&mut notices, ended).await, CallOutcome::Cancelled);
    until_no_instances(&watching).await;
}

#[tokio::test]
async fn test_mcp_requests_that_say_their_version_are_held_to_it() {
    let (host, _provider) = host(HOUR, []);
    let url = serve_mcp(host).await;
    let send = async |request: reqwest::RequestBuilder| {
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json::<Value>().await.unwrap())
    };
    let version = mcp::server::STATELESS_VERSION;
    let supported = json!([version, mcp::PROTOCOL_VERSION]);

    let (status, found) = send(stateless(&url, "server/discover", json!({}))).await;
    assert_eq!(status, 200);
    assert_eq!(found["result"]["supportedVersions"], supported);
    assert_eq!(found["result"]["cacheScope"], "private");
    let (status, listed) = send(stateless(&url, "tools/list", json!({}))).await;
    assert_eq!((status, &listed["result"]["ttlMs"]), (200, &json!(0)));
    let (status, refused) = send(stateless(&url, "resources/list", json!({}))).await;
    assert_eq!((status, &refused["error"]["code"]), (404, &json!(-32601)));

    let post = |body_version: &str, headers: [&str; 2]| {
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": body_version,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let params = json!({"_meta": meta});
        reqwest::Client::new()
            .post(&url)
            .header("mcp-protocol-version", headers[0])
            .header("mcp-method", headers[1])
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params}))
    };
    let newer = post("2999-01-01", ["2999-01-01", "tools/list"]);
    let (status, refused) = send(newer).await;
    assert_eq!((status, &refused["error"]["code"]), (400, &json!(-32022)));
    assert_eq!(refused["error"]["data"]["supported"], supported);
    // Headers that say otherwise than the body.
    for headers in [[version, "tools/call"], ["2025-06-18", "tools/list"]] {
        let (status, refused) = send(post(version, headers)).await;
        assert_eq!((status, &refused["error"]["code"]), (400, &json!(-32020)));
    }
}

#[tokio::test]
async fn test_web_pages_cant_use_either_address() {
    let (host, _provider) = host(HOUR, []);
    let address = listen(host).await;
    let status = async |request: reqwest::RequestBuilder| request.send().await.unwrap().status();
    for path in [server::EXPORTS, server::CONTROL] {
        let url = format!("http://{address}{path}");
        let list = || stateless(&url, "tools/list", json!({}));
        assert_eq!(status(list()).await, 200);
        let page = list().header("origin", "https://example.com");
        assert_eq!(status(page).await, 403);
        // One whose own domain resolves to this machine.
        let rebound = list().header("host", "example.com");
        assert_eq!(status(rebound).await, 403);
    }
}

// MARK: Logging in

/// Who's allowed, by the issuer's name for them.
#[derive(Default)]
struct People(Mutex<HashMap<String, Principal>>);

#[async_trait]
impl Identities for People {
    async fn owner(&self, _issuer: &str, subject: &str) -> anyhow::Result<Option<Principal>> {
        Ok(self.0.lock().unwrap().get(subject).cloned())
    }
}

/// Where the hosted server says it is, which isn't where it listens.
const PUBLIC: &str = "https://iv.example.com";

/// A server people log in to, and who they log in with.
struct Site {
    address: std::net::SocketAddr,
    issuer: Issuer,
    people: Arc<People>,
}

impl Site {
    /// Serves `host` to Ana and Ben.
    async fn new(host: Arc<Host>) -> Self {
        Self::known_as(PUBLIC, "127.0.0.1:0".parse().unwrap(), host).await
    }

    /// Serves `host` where it says it is, so that clients can log in to it.
    async fn here(host: Arc<Host>) -> Self {
        // Nothing else takes a port that's just been let go.
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        Self::known_as(&format!("http://{address}"), address, host).await
    }

    async fn known_as(url: &str, address: std::net::SocketAddr, host: Arc<Host>) -> Self {
        let issuer = Issuer::start().await;
        let people = [("ana", "owner-a"), ("ben", "owner-b")];
        let people = people.map(|(subject, owner)| (subject.to_owned(), owner.into()));
        let people = Arc::new(People(Mutex::new(people.into())));
        let hosted = Hosted::new(url, &issuer.url).unwrap();
        let hosted = hosted.with_client(Some(CLIENT.to_owned()));
        let login = Login::new(hosted, people.clone()).unwrap();
        let mode = Mode::Hosted(Arc::new(login));
        let listener = server::listen(address, mode);
        let listener = listener.await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(server::serve(listener, host));
        Self {
            address,
            issuer,
            people,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Returns what a good token for `path` says of `subject`.
    fn claims(&self, subject: &str, path: &str) -> Value {
        json!({
            "iss": self.issuer.url,
            "sub": subject,
            "aud": format!("{PUBLIC}{path}"),
            "exp": Utc::now().timestamp() + 3600,
        })
    }

    /// Lists the tools at `path` with `token`, and returns the answer.
    async fn list(&self, path: &str, token: &str) -> reqwest::Response {
        let request = stateless(&self.url(path), "tools/list", json!({}));
        request.bearer_auth(token).send().await.unwrap()
    }

    /// Returns a client of what ivtui uses, with a token that says `claims`.
    fn control(&self, claims: &Value) -> Stateless {
        let bearer = format!("Bearer {}", self.issuer.sign(claims));
        let headers = [(reqwest::header::AUTHORIZATION, bearer.parse().unwrap())];
        let client = reqwest::Client::builder()
            .default_headers(headers.into_iter().collect())
            .build()
            .unwrap();
        let url = self.url(server::CONTROL).parse().unwrap();
        Stateless::new(Http { client, url }, "test")
    }
}

/// Calls a control tool, returning its reply.
async fn ask(client: &Stateless, name: &str, arguments: Value) -> anyhow::Result<Value> {
    let params = json!({"name": name, "arguments": arguments});
    let mut result = client.request("tools/call", params).await?;
    Ok(result["structuredContent"]["reply"].take())
}

#[tokio::test]
async fn test_a_hosted_server_says_where_to_log_in() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    for path in [server::EXPORTS, server::CONTROL] {
        // Though it's from this machine.
        let request = stateless(&site.url(path), "tools/list", json!({}));
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 401);
        let metadata = format!("/.well-known/oauth-protected-resource{path}");
        assert_eq!(
            response.headers()["www-authenticate"],
            format!(r#"Bearer resource_metadata="{PUBLIC}{metadata}""#)
        );
        let metadata = reqwest::get(site.url(&metadata)).await.unwrap();
        let metadata: Value = metadata.json().await.unwrap();
        assert_eq!(metadata["resource"], format!("{PUBLIC}{path}"));
        assert_eq!(metadata["authorization_servers"], json!([site.issuer.url]));
    }
}

#[tokio::test]
async fn test_only_good_tokens_are_let_in() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let good = site.claims("ana", server::EXPORTS);
    let with = |key: &str, value: Value| {
        let mut claims = good.clone();
        claims[key] = value;
        site.issuer.sign(&claims)
    };
    let token = site.issuer.sign(&good);
    assert_eq!(site.list(server::EXPORTS, &token).await.status(), 200);

    let now = Utc::now().timestamp();
    let (signed, _) = token.rsplit_once('.').unwrap();
    let (_, other) = with("sub", json!("ben"))
        .rsplit_once('.')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .unwrap();
    let mut refused = vec![
        (
            "another's issuer",
            with("iss", json!("https://login.example.com")),
        ),
        (
            "for another server",
            with("aud", json!("https://example.com/mcp")),
        ),
        ("for the whole site", with("aud", json!(PUBLIC))),
        ("an ID token", with("aud", json!("client-id"))),
        ("expired", with("exp", json!(now - 60))),
        ("not good yet", with("nbf", json!(now + 600))),
        ("another's signature", format!("{signed}.{other}")),
        ("no signature", format!("{signed}.")),
        ("nonsense", "nonsense".to_owned()),
    ];
    for claim in ["iss", "sub", "aud", "exp"] {
        let mut claims = good.clone();
        claims.as_object_mut().unwrap().remove(claim);
        refused.push((claim, site.issuer.sign(&claims)));
    }
    // One that anybody can sign, naming the issuer's key.
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("first".to_owned());
    let key = jsonwebtoken::EncodingKey::from_secret(b"guess");
    let guess = jsonwebtoken::encode(&header, &good, &key.unwrap()).unwrap();
    refused.push(("a shared key", guess));
    // And with one of its own, under the issuer's key's name.
    site.issuer.rotate("first", false);
    refused.push(("a forged key", site.issuer.sign(&good)));
    for (what, token) in refused {
        let response = site.list(server::EXPORTS, &token).await;
        assert_eq!(response.status(), 401, "{what}");
        let challenge = response.headers()["www-authenticate"].to_str().unwrap();
        assert!(challenge.contains(r#"error="invalid_token""#), "{what}");
    }
}

#[tokio::test]
async fn test_a_login_for_the_exports_reaches_nothing_else() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let token = |path| site.issuer.sign(&site.claims("ana", path));
    let (exports, control) = (token(server::EXPORTS), token(server::CONTROL));
    assert_eq!(site.list(server::EXPORTS, &exports).await.status(), 200);
    assert_eq!(site.list(server::CONTROL, &exports).await.status(), 401);
    assert_eq!(site.list(server::EXPORTS, &control).await.status(), 200);
    assert_eq!(site.list(server::CONTROL, &control).await.status(), 200);
}

#[tokio::test]
async fn test_someone_who_isnt_allowed_is_told_their_id() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let token = site.issuer.sign(&site.claims("cleo-123", server::EXPORTS));
    let response = site.list(server::EXPORTS, &token).await;
    assert_eq!(response.status(), 403);
    // Logging in again wouldn't help.
    assert!(!response.headers().contains_key("www-authenticate"));
    assert!(response.text().await.unwrap().contains("cleo-123"));
}

#[tokio::test]
async fn test_web_pages_cant_use_a_hosted_server() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let token = site.issuer.sign(&site.claims("ana", server::EXPORTS));
    let request = stateless(&site.url(server::EXPORTS), "tools/list", json!({}));
    let request = request.bearer_auth(token).header("origin", PUBLIC);
    assert_eq!(request.send().await.unwrap().status(), 403);
}

#[tokio::test]
async fn test_people_who_log_in_cant_see_each_others_work() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let [ana, ben] = ["ana", "ben"].map(|who| site.control(&site.claims(who, server::CONTROL)));
    let who = ask(&ana, "harness.describe", json!({})).await.unwrap();
    assert_eq!(
        (&who["owner"], &who["actor"]),
        (&json!("owner-a"), &json!("owner-a"))
    );
    let lifetime = json!({"lifetime": {"kind": "detached", "seconds": 60}});
    let made = ask(&ana, "instances.create", lifetime).await.unwrap();
    let instance = made["instance"].clone();
    let list = async |client| ask(client, "instances.list", json!({})).await.unwrap();
    assert_eq!(list(&ana).await.as_array().unwrap().len(), 1);
    assert_eq!(list(&ben).await, json!([]));
    let close = ask(&ben, "instances.close", json!({"instance": instance})).await;
    assert!(close.unwrap_err().to_string().contains("no instance"));
    assert_eq!(list(&ana).await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn test_a_client_listens_for_only_as_long_as_its_token_lasts() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let mut claims = site.claims("ana", server::CONTROL);
    let ana = site.control(&claims);
    let lifetime = json!({"lifetime": {"kind": "detached", "seconds": 60}});
    let made = ask(&ana, "instances.create", lifetime).await.unwrap();
    let instance = &made["instance"];
    // It's good for a couple of seconds more, as clocks differ.
    claims["exp"] = json!(Utc::now().timestamp() - 28);
    let brief = site.control(&claims);
    let arguments = json!({"instance": instance, "hold": false});
    let params = json!({"name": "instance", "arguments": arguments});
    let mut messages = brief.open("events/stream", params).await.unwrap();
    let ended = async { while let Ok(Some(_)) = messages.next().await {} };
    tokio::time::timeout(Duration::from_secs(8), ended)
        .await
        .expect("it hangs up");
    // Tokens are timed in whole seconds.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(ask(&brief, "harness.describe", json!({})).await.is_err());
    // What it was listening to goes on.
    let left = ask(&ana, "instances.list", json!({})).await.unwrap();
    assert_eq!(left.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn test_someone_removed_is_refused_at_once() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let token = site.issuer.sign(&site.claims("ana", server::EXPORTS));
    assert_eq!(site.list(server::EXPORTS, &token).await.status(), 200);
    site.people.0.lock().unwrap().remove("ana");
    assert_eq!(site.list(server::EXPORTS, &token).await.status(), 403);
}

/// Lets in whoever asks first, just the once.
#[derive(Default)]
struct Once(Mutex<bool>);

#[async_trait]
impl Identities for Once {
    async fn owner(&self, _issuer: &str, _subject: &str) -> anyhow::Result<Option<Principal>> {
        let was = std::mem::replace(&mut *self.0.lock().unwrap(), true);
        Ok((!was).then(|| "owner-a".into()))
    }
}

#[tokio::test]
async fn test_someone_removed_as_they_make_an_instance_has_none() {
    let (host, _provider) = host(HOUR, []);
    let mut site = Site::new(host.clone()).await;
    let hosted = Hosted::new(PUBLIC, &site.issuer.url).unwrap();
    let login = Login::new(hosted, Arc::new(Once::default())).unwrap();
    let mode = Mode::Hosted(Arc::new(login));
    let listener = server::listen("127.0.0.1:0".parse().unwrap(), mode);
    let listener = listener.await.unwrap();
    site.address = listener.local_addr().unwrap();
    tokio::spawn(server::serve(listener, host.clone()));
    let ana = site.control(&site.claims("ana", server::CONTROL));
    let lifetime = json!({"lifetime": {"kind": "detached", "seconds": 60}});
    let refused = ask(&ana, "instances.create", lifetime).await.unwrap_err();
    assert!(refused.to_string().contains("any more"), "{refused}");
    let owner = identity("owner-a", "owner-a");
    let (watching, _notices) = host.connect(owner, "test").await.unwrap();
    until_no_instances(&watching).await;
}

#[tokio::test]
async fn test_new_signing_keys_are_found_without_asking_each_time() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let token = || site.issuer.sign(&site.claims("ana", server::EXPORTS));
    site.issuer.answer(false);
    // Whether the token is good isn't known, so it isn't refused as bad.
    assert_eq!(site.list(server::EXPORTS, &token()).await.status(), 503);
    site.issuer.answer(true);
    assert_eq!(site.list(server::EXPORTS, &token()).await.status(), 503);
    assert_eq!(site.issuer.asked(), 1);

    let again = Duration::from_millis(5100);
    tokio::time::sleep(again).await;
    assert_eq!(site.list(server::EXPORTS, &token()).await.status(), 200);
    // One it's seen will do while the issuer is down.
    site.issuer.answer(false);
    assert_eq!(site.list(server::EXPORTS, &token()).await.status(), 200);
    assert_eq!(site.issuer.asked(), 2);
    site.issuer.answer(true);
    let old = token();
    site.issuer.rotate("second", true);
    tokio::time::sleep(again).await;
    assert_eq!(site.list(server::EXPORTS, &token()).await.status(), 200);
    assert_eq!(site.list(server::EXPORTS, &old).await.status(), 401);
    assert_eq!(site.issuer.asked(), 3);
}

#[tokio::test]
async fn test_a_login_is_kept_and_renewed() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::here(host).await;
    let store = scratch("login-kept");
    let reach = Reach::new(&site.url("")).unwrap().keeping(store);
    let refused = reach.dial("test").await.err().unwrap();
    assert!(refused.is::<LoggedOut>(), "{refused:#}");
    assert!(refused.to_string().contains("ivcli login --server http://"));

    // Each token is due to be renewed as soon as it's made.
    site.issuer.logins.lock().unwrap().lasts = 5;
    let login = async || reach.login("test", None, Arc::new(Approving)).await;
    let (client, _notices) = login().await.unwrap();
    assert_eq!(client.welcome().owner.as_str(), "owner-a");
    // Two processes, each renewing what the other may have.
    let (other, _notices) = reach.dial("test").await.unwrap();
    for client in [&client, &other, &client] {
        client.request(ListInstances {}).await.unwrap();
    }
    login().await.unwrap();
    {
        let logins = site.issuer.logins.lock().unwrap();
        assert_eq!(logins.made, 1);
        assert!(logins.refreshes >= 4);
    }

    // It's asked for again only by logging in.
    site.issuer.rotate("lost", false);
    let refused = client.request(ListInstances {}).await.unwrap_err();
    assert!(refused.is::<LoggedOut>(), "{refused:#}");
    assert_eq!(site.issuer.logins.lock().unwrap().made, 1);
}

#[tokio::test]
async fn test_logging_in_as_someone_who_isnt_allowed_can_be_done_over() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::here(host).await;
    let store = scratch("login-over");
    let reach = Reach::new(&site.url("")).unwrap().keeping(store);
    let login = async || reach.login("test", None, Arc::new(Approving)).await;
    site.issuer.logins.lock().unwrap().subject = "cleo-123".to_owned();
    let refused = login().await.err().unwrap();
    assert!(refused.is::<NotAllowed>(), "{refused:#}");
    assert!(refused.to_string().contains("cleo-123"));
    site.issuer.logins.lock().unwrap().subject = "ben".to_owned();
    let (client, _notices) = login().await.unwrap();
    assert_eq!(client.welcome().owner.as_str(), "owner-b");
}

#[tokio::test]
async fn test_logging_in_by_another_name_says_which_to_use() {
    let (host, _provider) = host(HOUR, []);
    let site = Site::new(host).await;
    let store = scratch("login-name");
    let reach = Reach::new(&site.url("")).unwrap().keeping(store);
    let refused = reach.login("test", None, Arc::new(Approving)).await;
    let refused = refused.err().unwrap().to_string();
    assert!(refused.contains(&format!("--server {PUBLIC}")), "{refused}");
    assert_eq!(site.issuer.logins.lock().unwrap().made, 0);
}

#[tokio::test]
async fn test_what_was_running_is_there_once_a_login_is_renewed() {
    let (host, provider) = host(HOUR, [Message::assistant("still here")]);
    let site = Site::here(host).await;
    let store = scratch("login-lapse");
    let reach = Reach::new(&site.url("")).unwrap().keeping(store);
    // The server listens to these for a couple of seconds, as clocks differ.
    site.issuer.logins.lock().unwrap().lasts = -28;
    let login = reach.login("test", None, Arc::new(Approving)).await;
    let (client, mut notices) = login.unwrap();
    let instance = create(&client, Lifetime::Connection).await;
    let root = client.request(start(&instance, None)).await.unwrap();
    while tokio::time::timeout(Duration::from_secs(8), notices.recv())
        .await
        .expect("it hangs up")
        .is_some()
    {}
    assert!(client.lapsed() && !client.is_connected());

    site.issuer.logins.lock().unwrap().lasts = 3600;
    let (client, mut notices) = reach.dial("test").await.unwrap();
    let calls = client.request(ResumeInstance { instance }).await;
    assert_eq!(calls.unwrap().calls[0].root, root);
    provider.gate.add_permits(1);
    assert_eq!(next(&mut notices, ended).await, replied("still here"));
    assert!(!client.lapsed());
}

// MARK: Tasks

/// Makes a request as a client named `test` that declares Tasks and Events.
fn declaring(url: &str) -> Stateless {
    let http = Http {
        client: reqwest::Client::new(),
        url: url.parse().unwrap(),
    };
    Stateless::new(http, "test")
}

/// Asks how a task is going until it isn't `working`.
async fn finished(client: &Stateless, id: &str) -> Value {
    let waiting = async {
        loop {
            let task = client.request("tasks/get", json!({"taskId": id})).await;
            let task = task.unwrap();
            if task["status"] != "working" {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let finished = tokio::time::timeout(Duration::from_secs(10), waiting).await;
    finished.expect("the task ends")
}

#[tokio::test]
async fn test_a_call_outlasts_the_connection_that_made_it_as_a_task() {
    let replies = ["one", "two"].map(Message::assistant);
    let (host, provider) = host(HOUR, replies);
    let url = serve_mcp(host.clone()).await;
    let call = json!({"name": "chat", "arguments": {"message": "hi"}});
    let task = declaring(&url).request("tools/call", call).await.unwrap();
    assert_eq!(
        (&task["resultType"], &task["status"]),
        (&json!("task"), &json!("working"))
    );
    let id = task["taskId"].as_str().unwrap();

    // Another client, with nothing but the id.
    let client = declaring(&url);
    let working = client.request("tasks/get", json!({"taskId": id})).await;
    let working = working.unwrap();
    assert_eq!(working["resultType"], "complete");
    assert_eq!(working["status"], "working");
    provider.gate.add_permits(1);
    let done = finished(&client, id).await;
    assert_eq!(done["status"], "completed");
    let result = &done["result"]["structuredContent"];
    assert_eq!(result["output"], json!({"text": "one"}));
    // It's kept for a while after the call, not until its limit.
    let (before, after) = (
        task["ttlMs"].as_i64().unwrap(),
        done["ttlMs"].as_i64().unwrap(),
    );
    assert!(before > 3_500_000 && after <= 310_000, "{before} {after}");

    let again = json!({"message": "more", "session_id": result["session_id"]});
    let call = json!({"name": "chat", "arguments": again});
    let task = client.request("tools/call", call).await.unwrap();
    provider.gate.add_permits(1);
    let done = finished(&client, task["taskId"].as_str().unwrap()).await;
    assert_eq!(
        done["result"]["structuredContent"]["session_id"],
        result["session_id"]
    );

    // Arguments that don't fit leave nothing behind.
    let (watching, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    let call = json!({"name": "chat", "arguments": {"text": "hi"}});
    let result = client.request("tools/call", call).await.unwrap();
    assert_eq!(
        (&result["isError"], &result["taskId"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(watching.request(ListInstances {}).await.unwrap().len(), 2);
}

#[tokio::test]
async fn test_a_task_is_cancelled_by_its_owner_alone() {
    let (host, _provider) = host(HOUR, []);
    let url = serve_mcp(host.clone()).await;
    let client = declaring(&url);
    let call = json!({"name": "chat", "arguments": {"message": "hi"}});
    let task = client.request("tools/call", call).await.unwrap();
    let id = task["taskId"].as_str().unwrap();

    let (instance, root) = id.rsplit_once('.').unwrap();
    let cancel = CancelCall {
        instance: instance.to_owned().into(),
        root: root.parse().unwrap(),
    };
    let (bo, _notices) = host.connect(identity("bo", "bo"), "test").await.unwrap();
    let error = bo.request(cancel).await.unwrap_err().to_string();
    assert!(error.contains("no instance"), "{error}");

    let params = json!({"taskId": id});
    client
        .request("tasks/cancel", params.clone())
        .await
        .unwrap();
    assert_eq!(finished(&client, id).await["status"], "cancelled");
    for id in ["nonsense", "no.task", &format!("{instance}.{instance}")] {
        let error = client.request("tasks/get", json!({"taskId": id})).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("no task"), "{error}");
    }

    // A client that doesn't say it knows of tasks.
    let response = stateless(&url, "tasks/get", params).header("mcp-name", id);
    let response = response.send().await.unwrap();
    assert_eq!(response.status(), 400);
    let refused: Value = response.json().await.unwrap();
    assert_eq!(refused["error"]["code"], -32021);
    let required = &refused["error"]["data"]["requiredCapabilities"]["extensions"];
    assert_eq!(*required, json!({mcp::server::TASKS: {}}));
}

// MARK: Controls

#[tokio::test]
async fn test_exports_and_controls_are_offered_apart() {
    let (host, _provider) = host(HOUR, []);
    let address = listen(host).await;
    let names = async |path: &str| -> Vec<String> {
        let client = declaring(&format!("http://{address}{path}"));
        let listed = client.request("tools/list", json!({})).await.unwrap();
        let tools = listed["tools"].as_array().unwrap().iter();
        tools
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(server::EXPORTS).await,
        ["chat", "echo_once", "echo_again"]
    );
    let controls = names(server::CONTROL).await;
    assert!(
        controls.contains(&"instances.list".to_owned()),
        "{controls:?}"
    );
    assert!(!controls.contains(&"chat".to_owned()), "{controls:?}");

    let exports = declaring(&format!("http://{address}{}", server::EXPORTS));
    let call = json!({"name": "instances.list", "arguments": {}});
    let error = exports.request("tools/call", call).await.unwrap_err();
    assert!(error.to_string().contains("no tool"), "{error}");
    let subscribe = json!({"name": "instance", "arguments": {"instance": "any"}});
    let error = exports
        .request("events/stream", subscribe)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("isn't supported"), "{error}");
}

#[tokio::test]
async fn test_an_instances_events_end_with_it() {
    let (host, _provider) = host(HOUR, []);
    let control = format!("http://{}{}", listen(host.clone()).await, server::CONTROL);
    let client = declaring(&control);
    let (watching, _notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = create(&watching, Lifetime::Detached { seconds: None }).await;

    let subscribe = json!({"name": "instance", "arguments": {"instance": instance}});
    let mut events = client.open("events/stream", subscribe).await.unwrap();
    let mut methods = Vec::new();
    let close = CloseInstance {
        instance: instance.clone(),
    };
    let mut close = Some(watching.request(close));
    let answer = loop {
        let message = tokio::time::timeout(Duration::from_secs(10), events.next());
        match message.await.unwrap().unwrap().expect("an answer") {
            StatelessMessage::Notification { method, params } => {
                let id = &params["_meta"]["io.modelcontextprotocol/subscriptionId"];
                assert!(id.is_u64(), "{params}");
                if method == "notifications/events/active" {
                    assert_eq!(
                        (&params["cursor"], &params["truncated"]),
                        (&Value::Null, &json!(false))
                    );
                }
                let said = params["data"]["method"].as_str().unwrap_or(&method);
                methods.push(said.to_owned());
                if said == "iv/attached" {
                    close.take().unwrap().await.unwrap();
                }
            }
            StatelessMessage::Response(response) => break response.unwrap(),
        }
    };
    assert_eq!(methods[..2], ["notifications/events/active", "iv/attached"]);
    assert_eq!(methods.last().unwrap(), "iv/closed");
    assert_eq!(answer["resultType"], "complete");
    assert!(events.next().await.unwrap().is_none());

    let missing = json!({"name": "instance", "arguments": {"instance": instance}});
    let error = client.request("events/stream", missing).await.unwrap_err();
    assert!(error.to_string().contains("no instance"), "{error}");
}
