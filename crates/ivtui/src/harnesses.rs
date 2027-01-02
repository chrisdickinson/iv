//! Tests of the TUI with two harnesses: a server's, and its own.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ivagent::server::protocol::{
    AttachInstance, Attached, CancelCall, CreateInstance, InstanceRef, LendInstance, Lifetime,
    Notice, StartCall,
};
use ivagent::server::{self, Client, Host, Identity, Lender, Mode};
use ivagent::{MemoryStore, Side};
use ivconfig::{Config, RunnerConfig};
use ivcore::{CallOutcome, RecordId};
use ivsrv::Harness;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::transcript::Item;
use crate::{App, Connected, Fired, Heard, Home, Lends, Live, News, Options, Redial, lender};

const CHAT: &str = r#"
export { profile chat "patch:chat" }

patch chat {
    hook start {
        param message "string"
        out "say"
    }
    render say {
        field text "{{message}}"
        out "reply"
    }
    terminal reply { param text "string" }
}
"#;

/// A runner whose `/tidy` and Ctrl+Alt+T put who ran it in the prompt.
fn tidy(who: &str) -> String {
    format!(
        r#"
patch tidy {{
    hook start {{
        param text "string"
        out "say"
    }}
    render say {{
        field text "{who} tidied {{{{text}}}}"
        out "reply"
    }}
    terminal reply {{ param text "string" }}
}}
trigger tidy {{
    call "patch:tidy"
    command "/tidy"
    keys "ctrl-alt-t"
    into "replace"
}}
"#
    )
}

/// Connects to a harness running `runner`, with [`CHAT`] if it's a `server`.
async fn connect(runner: &str, server: bool) -> (Arc<Host>, Connected) {
    if server {
        return connect_to(CHAT, runner).await;
    }
    let path = Path::new("runner.kdl");
    let runner = RunnerConfig::parse_for(runner, path, crate::INTERFACES).unwrap();
    connected(Harness::own(runner, true).unwrap()).await
}

/// Connects to a harness running `image` as `runner` says.
async fn connect_to(image: &str, runner: &str) -> (Arc<Host>, Connected) {
    let path = Path::new("runner.kdl");
    let runner = RunnerConfig::parse_for(runner, path, crate::INTERFACES).unwrap();
    let config = Config::parse_for(image, Path::new("iv.kdl"), crate::INTERFACES).unwrap();
    let image = ivconfig::build(&config).unwrap();
    let harness = Harness::link(&image, runner, Arc::new(MemoryStore::default()), None);
    connected(harness.unwrap()).await
}

async fn connected(harness: Harness) -> (Arc<Host>, Connected) {
    let host = harness.host(ivsrv::LIMIT).await.unwrap();
    let connected = host.connect(Identity::local(), "test").await.unwrap();
    let (client, notices) = connected;
    let lifetime = Lifetime::Connection;
    let attached = client.request(CreateInstance { lifetime }).await.unwrap();
    let connected = Connected {
        client,
        notices,
        attached,
    };
    (host, connected)
}

impl App {
    /// Handles notices until no trigger's call is running.
    async fn settle(&mut self, heard: &mut Heard) {
        let settling = async {
            while !self.triggered.is_empty() {
                let (home, news) = heard.next().await;
                self.on_heard(home, news).await.unwrap();
            }
        };
        let settled = tokio::time::timeout(Duration::from_secs(10), settling).await;
        settled.expect("the triggers' calls end");
    }

    /// Types `text` and presses Enter.
    async fn enter(&mut self, text: &str) {
        self.input.clear();
        self.input.paste(text);
        self.send().await.unwrap();
    }

    fn errors(&self) -> Vec<&str> {
        let items = self.transcript.items().iter();
        items
            .filter_map(|item| match item {
                Item::Note { text, error: true } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Asks each harness what was called in its instance: the server's, then
    /// the TUI's own.
    async fn calls(&self) -> Vec<Vec<String>> {
        let mut calls = Vec::new();
        for harness in std::iter::once(&self.server).chain(&self.own) {
            let instance = harness.instance.clone();
            let Attached { calls: made, .. } = harness
                .client
                .request(AttachInstance { instance })
                .await
                .unwrap();
            calls.push(made.into_iter().map(|call| call.profile).collect());
        }
        calls
    }

    fn screen(&mut self) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 60)).unwrap();
        terminal.draw(|frame| self.draw(frame)).unwrap();
        terminal.backend().to_string()
    }
}

#[tokio::test]
async fn test_a_trigger_runs_in_the_tuis_own_harness() {
    let (_server_host, server) = connect("", true).await;
    let (_own_host, own) = connect(&tidy("the TUI"), false).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();

    app.enter("/tidy this").await;
    app.settle(&mut heard).await;

    assert_eq!(app.input.text(), "the TUI tidied this");
    assert_eq!(app.calls().await, [vec![], vec!["tidy".to_owned()]]);
    assert!(app.sessions.is_empty());
}

#[tokio::test]
async fn test_the_tuis_bindings_win_over_the_servers() {
    let more = r#"
trigger other {
    call "patch:tidy"
    command "/other"
    keys "ctrl-alt-t"
    into "replace"
}
"#;
    // `other` shares its keys with the TUI's, and `tidy` everything.
    let alone = tidy("the server").replace(r#"    keys "ctrl-alt-t""#, "");
    let (_server_host, server) = connect(&(alone + more), true).await;
    let (_own_host, own) = connect(&tidy("the TUI"), false).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();

    app.enter("/tidy this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the TUI tidied this");
    app.enter("/other this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the server tidied this");

    app.help = Some(0);
    let screen = app.screen();
    let at = |text: &str| {
        let found = screen.find(text);
        found.unwrap_or_else(|| panic!("no `{text}` in:\n{screen}"))
    };
    let own = at("the TUI's triggers");
    let bound = at("/tidy Ctrl+Alt+T");
    let server = at("the harness's triggers");
    assert!(own < bound && bound < server);
    assert!(server < at("tidy (the TUI's is used)"));
    assert!(server < at("/other  other"));
}

#[tokio::test]
async fn test_the_servers_triggers_stand_in_for_a_harness_that_wont_start() {
    let (_server_host, server) = connect(&tidy("the server"), true).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Err(anyhow::anyhow!("no such file")),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();
    assert_eq!(
        app.errors(),
        ["the TUI's own harness isn't running: no such file"]
    );

    app.enter("/tidy this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the server tidied this");
}

#[tokio::test]
async fn test_a_trigger_is_cancelled_where_it_runs() {
    // A model that never answers.
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow = format!(
        r#"
provider main {{
    kind "openai"
    base_url "http://{}/v1"
    model "slow"
}}
patch slow {{
    hook start {{
        param text "string"
        out "agent"
    }}
    agent agent {{
        provider "main"
        prompt "{{{{text}}}}"
        reply "reply"
    }}
    terminal reply {{ param text "string" }}
}}
trigger slow {{
    call "patch:slow"
    command "/slow"
    into "input"
}}
"#,
        model.local_addr().unwrap()
    );
    let (_server_host, server) = connect("", true).await;
    let (_own_host, own) = connect(&slow, false).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();

    app.enter("/slow this").await;
    model.accept().await.unwrap();
    // It shows among what's running, though the server says nothing is.
    let (&root, _) = app.triggered.first().unwrap();
    while !app.roots().any(|record| record.id == root) {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    app.cancel(root).await.unwrap();
    app.settle(&mut heard).await;

    let notes = app.transcript.items().iter();
    let mut notes = notes.filter_map(|item| match item {
        Item::Note { text, .. } => Some(text.as_str()),
        Item::Message { .. } => None,
    });
    assert_eq!(notes.next(), Some("`slow` was cancelled"));
    assert_eq!(app.input.text(), "");
}

#[tokio::test]
async fn test_losing_the_server_leaves_the_tuis_own_triggers() {
    let (server_host, _) = connect("", true).await;
    let (server, serving) = dropping(&server_host).await;
    let (_own_host, own) = connect(&tidy("the TUI"), false).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();

    serving.abort();
    while heard.server.is_some() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    assert_eq!(app.errors(), ["the harness disconnected"]);
    app.enter("/tidy this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the TUI tidied this");
}

#[tokio::test]
async fn test_one_harnesss_tree_forgets_only_its_own_calls() {
    let (_server_host, server) = connect("", true).await;
    let (_own_host, own) = connect(&tidy("the TUI"), false).await;
    let (mut app, _heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();
    // A call can be heard from before the tree has it.
    app.live.insert(RecordId::generate(), Live::new(Home::Own));

    for (home, left) in [(Home::Server, 1), (Home::Own, 0)] {
        let instance = app.harness(home).unwrap().instance.clone();
        let records = Vec::new();
        let tree = Notice::Tree { instance, records };
        app.on_heard(home, News::Notice(tree)).await.unwrap();
        assert_eq!(app.live.len(), left, "{home:?}");
    }
}

// MARK: Messages being written

/// A chat whose model is at `model`.
fn chat(model: &TcpListener) -> (String, String) {
    let image = r#"
provider main
export { profile chat "patch:chat" }

patch chat {
    hook start {
        param message "string"
        out "agent"
    }
    agent agent {
        provider "main"
        prompt "{{message}}"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#;
    let runner = format!(
        "provider main {{\n kind \"openai\"\n base_url \"http://{}/v1\"\n model \"slow\"\n}}",
        model.local_addr().unwrap()
    );
    (image.to_owned(), runner)
}

/// Takes the next request to `model`, and begins its reply.
async fn answer(model: &TcpListener) -> TcpStream {
    let (mut socket, _) = model.accept().await.unwrap();
    let mut request = Vec::new();
    // The last of the body: every request asks to stream, after all else.
    while !request.ends_with(br#""stream_options":{"include_usage":true}}"#) {
        assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
    }
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    socket.write_all(head.as_bytes()).await.unwrap();
    socket
}

async fn say(socket: &mut TcpStream, delta: &str) {
    let event = format!("data: {{\"choices\": [{{\"delta\": {delta}}}]}}\n\n");
    socket.write_all(event.as_bytes()).await.unwrap();
}

impl App {
    /// Handles notices until `text` shows, or doesn't.
    async fn until(&mut self, heard: &mut Heard, text: &str, shows: bool) {
        let waiting = async {
            while self.screen().contains(text) != shows {
                let (home, news) = heard.next().await;
                self.on_heard(home, news).await.unwrap();
            }
        };
        let waited = tokio::time::timeout(Duration::from_secs(10), waiting).await;
        waited.unwrap_or_else(|_| panic!("`{text}` shows: {}\n{}", !shows, self.screen()));
    }
}

#[tokio::test]
async fn test_a_reply_shows_as_its_written() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (image, runner) = chat(&model);
    let (_host, server) = connect_to(&image, &runner).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(None),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();

    app.enter("hi").await;
    let mut socket = answer(&model).await;
    say(&mut socket, r#"{"reasoning_content": "Greet them."}"#).await;
    app.until(&mut heard, "Greet them.", true).await;
    say(&mut socket, r#"{"content": "Hello"}"#).await;
    app.until(&mut heard, "Hello", true).await;
    say(&mut socket, r#"{"content": " there"}"#).await;
    app.until(&mut heard, "Hello there", true).await;
    assert!(app.running().is_some());
    socket.write_all(b"data: [DONE]\n\n").await.unwrap();
    drop(socket);
    while app.running().is_some() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
        // Once, not beside its draft.
        assert_eq!(app.screen().matches("Hello there").count(), 1);
    }

    // One that's cut off goes, since it isn't in the conversation.
    app.enter("again").await;
    let mut socket = answer(&model).await;
    say(&mut socket, r#"{"content": "Half a"}"#).await;
    app.until(&mut heard, "Half a", true).await;
    drop(socket);
    app.until(&mut heard, "Half a", false).await;
    assert!(app.running().is_none());
    let errors = app.errors();
    assert!(errors[0].contains("cut off"), "{errors:?}");
}

#[tokio::test]
async fn test_a_call_goes_on_while_another_session_is_shown() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (image, runner) = chat(&model);
    let (_host, server) = connect_to(&image, &runner).await;
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(None),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();
    let listed = |app: &App, session| {
        let mut sessions = app.sessions.iter();
        let index = sessions.position(|listed| Some(listed.session.id) == session);
        index.unwrap() + 1
    };

    app.enter("first").await;
    let (one, first) = (app.session, app.running());
    let mut socket = answer(&model).await;
    say(&mut socket, r#"{"content": "Hello"}"#).await;
    app.until(&mut heard, "Hello", true).await;

    // A new session, with a call of its own beside the first's.
    app.select(0).await.unwrap();
    assert_eq!((app.session, app.running()), (None, None));
    assert!(!app.screen().contains("Hello"));
    app.enter("second").await;
    let two = app.session;
    assert_ne!(app.running(), first);
    let other = answer(&model).await;
    assert_eq!(app.calls.len(), 2);
    say(&mut socket, r#"{"content": " there"}"#).await;
    finish(other, "Two").await;
    while app.running().is_some() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    assert!(app.screen().contains("Two") && !app.screen().contains("Hello"));

    // What was being written is still there, and goes on.
    app.select(listed(&app, one)).await.unwrap();
    assert_eq!((app.session, app.running()), (one, first));
    app.until(&mut heard, "Hello there", true).await;
    assert!(!app.screen().contains("Two"));

    // How it ends is there on returning to it.
    app.select(listed(&app, two)).await.unwrap();
    drop(socket);
    while !app.calls.is_empty() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    assert_eq!(app.errors(), Vec::<&str>::new());
    app.open_menu(crate::Kind::Sessions);
    assert!(app.screen().contains("ended"));
    app.menu = None;
    app.select(listed(&app, one)).await.unwrap();
    let errors = app.errors();
    assert!(errors[0].contains("cut off"), "{errors:?}");
    assert!(app.background.is_empty());
}

// MARK: Reconnecting

/// An address of `host`'s, until what's returned with it is aborted.
async fn relayed(host: &Arc<Host>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = server::listen("127.0.0.1:0".parse().unwrap(), Mode::Local);
    let listener = listener.await.unwrap();
    let to = listener.local_addr().unwrap();
    tokio::spawn(server::serve(listener, host.clone()));
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", relay.local_addr().unwrap());
    let serving = tokio::spawn(async move {
        let mut relays = tokio::task::JoinSet::new();
        loop {
            let (mut near, _) = relay.accept().await.unwrap();
            relays.spawn(async move {
                let mut far = TcpStream::connect(to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            });
        }
    });
    (url, serving)
}

/// A connection to `host` that drops when what's returned with it is aborted.
async fn dropping(host: &Arc<Host>) -> (Connected, tokio::task::JoinHandle<()>) {
    let (url, serving) = relayed(host).await;
    let (client, notices) = server::dial(&url, "test").await.unwrap();
    let lifetime = Lifetime::Connection;
    let attached = client.request(CreateInstance { lifetime }).await.unwrap();
    let connected = Connected {
        client,
        notices,
        attached,
    };
    (connected, serving)
}

/// Returns to the host the other half holds, once it holds one.
fn redial() -> (Redial, Arc<Mutex<Option<Arc<Host>>>>) {
    let found: Arc<Mutex<Option<Arc<Host>>>> = Arc::default();
    let host = found.clone();
    let dial: crate::Dial = Box::new(move || {
        let host = host.lock().unwrap().clone();
        Box::pin(async move {
            let host = host.ok_or_else(|| anyhow::anyhow!("nobody's there"))?;
            host.connect(Identity::local(), "test").await
        })
    });
    (
        Redial {
            dial,
            made: true,
            lender: None,
        },
        found,
    )
}

/// Finishes the reply `socket` is of.
async fn finish(mut socket: TcpStream, text: &str) {
    say(&mut socket, &format!(r#"{{"content": "{text}"}}"#)).await;
    socket.write_all(b"data: [DONE]\n\n").await.unwrap();
}

#[tokio::test]
async fn test_reconnecting_shows_what_was_missed() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (image, runner) = chat(&model);
    let (host, _first) = connect_to(&image, &runner).await;
    let (server, serving) = dropping(&host).await;
    let (redial, found) = redial();
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(None),
        patch: "chat".to_owned(),
        redial: Some(redial),
        lends: None,
    })
    .await
    .unwrap();
    let instance = app.server.instance.clone();

    app.enter("hi").await;
    let mut socket = answer(&model).await;
    say(&mut socket, r#"{"content": "Hello"}"#).await;
    app.until(&mut heard, "Hello", true).await;
    serving.abort();
    app.until(&mut heard, " reconnecting ", true).await;
    // The call isn't given up on, and a message isn't lost.
    assert!(app.running().is_some());
    app.input.paste("more");
    assert!(app.send().await.is_err());
    assert_eq!(app.input.text(), "more");
    finish(socket, " again").await;
    let (watcher, mut ending) = host.connect(Identity::local(), "test").await.unwrap();
    let attach = AttachInstance {
        instance: instance.clone(),
    };
    let calls = watcher.request(attach).await.unwrap().calls;
    if calls[0].outcome.is_none() {
        while !matches!(ending.recv().await.unwrap(), Notice::Ended { .. }) {}
    }

    *found.lock().unwrap() = Some(host.clone());
    app.until(&mut heard, "Hello again", true).await;
    assert!(app.running().is_none() && !app.reconnecting);
    assert_eq!(app.server.instance, instance);
    assert_eq!(app.screen().matches("Hello again").count(), 1);
    assert_eq!(app.errors(), Vec::<&str>::new());

    app.send().await.unwrap();
    finish(answer(&model).await, "Yes?").await;
    app.until(&mut heard, "Yes?", true).await;
}

#[tokio::test]
async fn test_reconnecting_follows_a_call_thats_still_running() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (image, runner) = chat(&model);
    let (host, _first) = connect_to(&image, &runner).await;
    let (server, serving) = dropping(&host).await;
    let (redial, found) = redial();
    *found.lock().unwrap() = Some(host.clone());
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(None),
        patch: "chat".to_owned(),
        redial: Some(redial),
        lends: None,
    })
    .await
    .unwrap();

    app.enter("hi").await;
    let socket = answer(&model).await;
    // As if the answer to starting it was lost.
    let root = app.running();
    app.calls.clear();
    serving.abort();
    app.until(&mut heard, "reconnected", true).await;
    assert!(root.is_some());
    assert_eq!(app.running(), root);
    finish(socket, "Hello").await;
    while app.running().is_some() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    assert_eq!(app.screen().matches("Hello").count(), 1);
}

#[tokio::test]
async fn test_a_harness_that_started_again_gets_a_new_instance() {
    let (first, _) = connect(&tidy("the first"), true).await;
    let (server, serving) = dropping(&first).await;
    let (_own_host, own) = connect(&tidy("the TUI").replace("/tidy", "/own"), false).await;
    let (redial, found) = redial();
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: Some(redial),
        lends: None,
    })
    .await
    .unwrap();
    let instance = app.server.instance.clone();
    app.enter("hi").await;
    app.until(&mut heard, "hi", true).await;
    let session = app.session;
    assert!(session.is_some());

    serving.abort();
    let (second, _) = connect(&tidy("the second"), true).await;
    *found.lock().unwrap() = Some(second);
    while app.server.instance == instance {
        let (home, news) = heard.next().await;
        // It kept its sessions in memory.
        if let Err(error) = app.on_heard(home, news).await {
            assert!(error.to_string().contains("no longer has this session"));
        }
    }
    assert!(app.session.is_none() && app.running().is_none());
    assert!(app.errors().iter().any(|e| e.contains("has stopped")));
    app.enter("/tidy this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the second tidied this");
    app.enter("/own this").await;
    app.settle(&mut heard).await;
    assert_eq!(app.input.text(), "the TUI tidied this");
}

#[tokio::test]
async fn test_an_instance_whose_time_was_up_isnt_replaced() {
    let (first, _) = connect("", true).await;
    let (mut server, serving) = dropping(&first).await;
    server.attached.info.expires_at = Some(chrono::Utc::now());
    let (redial, found) = redial();
    let (second, _) = connect("", true).await;
    *found.lock().unwrap() = Some(second);
    let (mut app, mut heard) = App::open(Options {
        server,
        own: Ok(None),
        patch: "chat".to_owned(),
        redial: Some(redial),
        lends: None,
    })
    .await
    .unwrap();
    serving.abort();
    while heard.any() {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }
    assert!(!app.reconnecting);
    let errors = app.errors();
    assert!(errors[1].contains("time limit was up"), "{errors:?}");
}

#[tokio::test]
async fn test_a_servers_new_triggers_keep_calls_with_their_own() {
    let (_first, server) = connect(&tidy("the first"), true).await;
    let (_own_host, own) = connect(&tidy("the TUI").replace("/tidy", "/own"), false).await;
    let (mut app, _heard) = App::open(Options {
        server,
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: None,
        lends: None,
    })
    .await
    .unwrap();
    // Both are named `tidy`: the TUI's, then the server's.
    let fired = |index| Fired {
        index,
        prompt: None,
        finish: false,
    };
    let (own, servers) = (RecordId::generate(), RecordId::generate());
    app.triggered.extend([(own, fired(0)), (servers, fired(1))]);

    let tidied = tidy("the second");
    let earlier = tidied[tidied.find("trigger").unwrap()..]
        .replace("trigger tidy", "trigger earlier")
        .replace("/tidy", "/earlier")
        .replace("ctrl-alt-t", "ctrl-alt-e");
    let (_second, more) = connect(&(earlier + &tidied), true).await;
    app.adopt(more.client.welcome());
    let bound = &app.triggers[app.triggered[&servers].index];
    assert_eq!(
        (bound.home, bound.trigger.name.as_str()),
        (Home::Server, "tidy")
    );
    assert_eq!(app.triggers.len(), 3);

    let (_third, none) = connect("", true).await;
    app.adopt(none.client.welcome());
    assert_eq!(app.triggered.keys().collect::<Vec<_>>(), [&own]);
}

// MARK: Lending

const BORROWER: &str = r#"
interface Echo {
    tool start {
        param text "string"
        returns "any"
    }
}

world Desk {
    profile echo "Echo"
    profile nvim "Neovim" optional=#true
}
input desk "Desk" optional=#true

export {
    profile chat "patch:chat"
    profile ask "patch:ask" { passing desk "desk" }
}

patch chat {
    hook start {
        param message "string"
        out "say"
    }
    render say {
        field text "{{message}}"
        out "reply"
    }
    terminal reply { param text "string" }
}

patch ask {
    input desk "Desk" optional=#true
    hook start {
        param text "string"
        out "call"
    }
    call call "desk/echo/start" {
        success "success"
        error "error"
    }
    terminal success { returns "any" }
    terminal error { param error "string" }
}
"#;

/// A harness that lends a desk whose echo is a model at `model`, and a Neovim
/// that isn't there.
fn desk(model: &TcpListener) -> String {
    let (_, provider) = chat(model);
    provider
        + r#"
world Desk {
    profile echo "patch:echo"
    profile nvim "Neovim"
}
instance desk "Desk" {
    profile nvim { socket "/nowhere/nvim.sock" }
}
lend desk

patch echo {
    hook start {
        param text "string"
        out "agent"
    }
    agent agent {
        provider "main"
        prompt "{{text}}"
        reply "reply"
    }
    terminal reply { param text "string" }
}
"#
}

/// Connects to what [`BORROWER`] runs, which is hung up on by aborting what's
/// returned.
async fn borrower() -> (Arc<Host>, Connected, tokio::task::JoinHandle<()>) {
    let (host, _) = connect_to(BORROWER, "").await;
    let (server, serving) = dropping(&host).await;
    (host, server, serving)
}

type Kept = Arc<Mutex<Vec<InstanceRef>>>;

/// Opens a TUI that lends `model` to `server`, and comes back to what the other
/// half holds. Returns which instances it keeps secrets of, too.
async fn lending(
    server: Connected,
    model: &TcpListener,
) -> (App, Heard, Arc<Mutex<Option<Arc<Host>>>>, Kept) {
    let (own_host, own) = connect(&desk(model), false).await;
    let instance = &own.attached.info.instance;
    let inputs = &server.client.welcome().inputs;
    let (lender, news) = lender(&own_host, instance, ["desk", "couch"], inputs).await;
    let lends = lender.offers(inputs);
    assert!(lends["desk"].profiles.keys().eq(["echo"]), "{lends:?}");
    let lifetime = Lifetime::Connection;
    let request = LendInstance { lifetime, lends };
    let (attached, secrets) = server.client.request(request).await.unwrap();
    let (mut redial, found) = redial();
    redial.lender = Some(lender.clone());
    let kept = Kept::default();
    let keeping = kept.clone();
    let lends = Lends {
        lender,
        news,
        secrets,
        keep: Box::new(move |made, secrets| {
            assert!(secrets.contains_key("desk"));
            keeping.lock().unwrap().push(made.instance.clone());
        }),
    };
    let (app, heard) = App::open(Options {
        server: Connected { attached, ..server },
        own: Ok(Some(own)),
        patch: "chat".to_owned(),
        redial: Some(redial),
        lends: Some(lends),
    })
    .await
    .unwrap();
    (app, heard, found, kept)
}

/// Asks the borrower's desk, in the TUI's instance of it.
async fn ask(app: &App) -> RecordId {
    ask_in(&app.server.client, &app.server.instance).await
}

async fn ask_in(client: &Client, instance: &InstanceRef) -> RecordId {
    let start = StartCall {
        instance: instance.clone(),
        side: Side::Image,
        profile: "ask".to_owned(),
        hook: "start".into(),
        input: serde_json::json!({"text": "anyone?"}),
        session: None,
        caller: None,
    };
    client.request(start).await.unwrap()
}

/// Returns how the call `root` of `host`'s `instance` ends, while the TUI goes
/// on.
async fn outcome(
    host: &Arc<Host>,
    instance: &InstanceRef,
    root: RecordId,
) -> (String, serde_json::Value) {
    let (client, mut notices) = host.connect(Identity::local(), "test").await.unwrap();
    let instance = instance.clone();
    let attached = client.request(AttachInstance { instance }).await.unwrap();
    let mut calls = attached.calls.into_iter();
    let mut ended = calls.find(|call| call.root == root).unwrap().outcome;
    let waiting = async {
        while ended.is_none() {
            if let Notice::Ended {
                root: over,
                outcome,
                ..
            } = notices.recv().await.unwrap()
                && over == root
            {
                ended = Some(outcome);
            }
        }
    };
    let waited = tokio::time::timeout(Duration::from_secs(10), waiting).await;
    waited.expect("the call ends");
    match ended.unwrap() {
        CallOutcome::Returned { terminal, data } => (terminal.to_string(), data),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn test_what_the_tui_lends_runs_in_its_own_harness() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (host, server, serving) = borrower().await;
    let (mut app, mut heard, found, kept) = lending(server, &model).await;
    app.until(&mut heard, "takes no `couch`", true).await;
    app.until(&mut heard, "`desk` is lent without its `nvim`", true)
        .await;
    let instance = app.server.instance.clone();
    let root = ask(&app).await;
    let socket = answer(&model).await;
    // The user sees what runs.
    let shown = |app: &App| {
        app.tree
            .records
            .iter()
            .any(|r| r.label.contains("lend:desk"))
    };
    while !shown(&app) {
        let (home, news) = heard.next().await;
        app.on_heard(home, news).await.unwrap();
    }

    // It goes on without a connection, and is answered over the next.
    serving.abort();
    app.until(&mut heard, " reconnecting ", true).await;
    finish(socket, "me").await;
    *found.lock().unwrap() = Some(host.clone());
    app.until(&mut heard, "reconnected", true).await;
    let (terminal, data) = outcome(&host, &instance, root).await;
    let text = &data["output"]["text"];
    assert_eq!((&*terminal, text), ("success", &"me".into()));
    assert!(kept.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_a_new_instance_is_lent_the_same() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_first, server, serving) = borrower().await;
    let (mut app, mut heard, found, kept) = lending(server, &model).await;
    let (second, _) = connect_to(BORROWER, "").await;
    *found.lock().unwrap() = Some(second.clone());
    serving.abort();
    app.until(&mut heard, "has stopped", true).await;
    let instance = app.server.instance.clone();
    assert_eq!(*kept.lock().unwrap(), std::slice::from_ref(&instance));
    let root = ask(&app).await;
    finish(answer(&model).await, "me").await;
    let (terminal, data) = outcome(&second, &instance, root).await;
    let text = &data["output"]["text"];
    assert_eq!((&*terminal, text), ("success", &"me".into()));
}

#[tokio::test]
async fn test_a_lent_call_is_cancelled_with_the_agents() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_host, server, _serving) = borrower().await;
    let (app, _heard, _found, _kept) = lending(server, &model).await;
    let root = ask(&app).await;
    let mut socket = answer(&model).await;
    let instance = app.server.instance.clone();
    let cancel = CancelCall { instance, root };
    app.server.client.request(cancel).await.unwrap();
    let hung_up = tokio::time::timeout(Duration::from_secs(10), socket.read_u8()).await;
    assert!(hung_up.expect("it hangs up").is_err());
}

#[tokio::test]
async fn test_quitting_answers_what_was_being_called() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (host, server, _serving) = borrower().await;
    let (mut app, _heard, _found, _kept) = lending(server, &model).await;
    let root = ask(&app).await;
    let _socket = answer(&model).await;
    app.lenders.take().unwrap().stop().await;
    let (terminal, data) = outcome(&host, &app.server.instance, root).await;
    assert_eq!(terminal, "error");
    let error = data["error"].as_str().unwrap();
    assert!(
        error.contains("quit, so this may have partly run"),
        "{error}"
    );
}

#[tokio::test]
async fn test_only_whats_lent_is_called() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (host, server) = connect_to(BORROWER, "").await;
    let (own_host, own) = connect(&desk(&model), false).await;
    let inputs = &server.client.welcome().inputs;
    let own = &own.attached.info.instance;
    let (everything, _news) = lender(&own_host, own, ["desk"], inputs).await;
    let everything = everything.offers(inputs);
    let mut no_tool = everything.clone();
    no_tool["desk"].profiles["echo"].clear();
    let mut no_profile = everything.clone();
    no_profile["desk"].profiles.clear();

    for offers in [no_tool, no_profile] {
        // The server has it that everything's lent.
        let request = LendInstance {
            lifetime: Lifetime::Connection,
            lends: everything.clone(),
        };
        let (attached, secrets) = server.client.request(request).await.unwrap();
        let instance = attached.info.instance;
        let (news, _heard) = mpsc::unbounded_channel();
        let lender = Lender::new(own_host.clone(), own.clone(), offers, news);
        let _lending = lender.lend(server.client.clone(), &instance, &secrets);
        let root = ask_in(&server.client, &instance).await;
        let (terminal, data) = outcome(&host, &instance, root).await;
        assert_eq!(terminal, "error");
        let error = data["error"].as_str().unwrap();
        assert!(error.contains("isn't lent with `desk`"), "{error}");
    }
}

#[tokio::test]
async fn test_a_lent_call_takes_as_long_as_it_needs() {
    let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (host, server) = connect_to(BORROWER, "").await;
    let (app, _heard, _found, _kept) = lending(server, &model).await;
    let root = ask(&app).await;
    let socket = answer(&model).await;
    // Far longer than the server waits for a lender it doesn't hear from.
    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(600)).await;
    tokio::time::resume();
    finish(socket, "me").await;
    let (terminal, data) = outcome(&host, &app.server.instance, root).await;
    let text = &data["output"]["text"];
    assert_eq!((&*terminal, text), ("success", &"me".into()), "{data}");
}
