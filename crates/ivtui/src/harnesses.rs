//! Tests of the TUI with two harnesses: a server's, and its own.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ivagent::MemoryStore;
use ivagent::server::protocol::{AttachInstance, Attached, CreateInstance, Lifetime, Notice};
use ivagent::server::{self, Host, Identity, Mode};
use ivconfig::{Config, RunnerConfig};
use ivcore::RecordId;
use ivsrv::Harness;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::transcript::Item;
use crate::{App, Connected, Fired, Heard, Home, Live, News, Options, Redial};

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
    let config = Config::parse(image, Path::new("iv.kdl")).unwrap();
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

/// A connection to `host` that drops when what's returned with it is aborted.
async fn dropping(host: &Arc<Host>) -> (Connected, tokio::task::JoinHandle<()>) {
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
    (Redial { dial, made: true }, found)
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
