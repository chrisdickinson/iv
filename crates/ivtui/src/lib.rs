//! A terminal UI for chatting with agents while watching the Activation Tree.
//!
//! One main pane shows a transcript: the session's, or that of a patch
//! running in the Activation Tree, e.g. a subagent, while it's watched. Below
//! it: a statusline, the prompt, and a substatus line whose segments open
//! menus of sessions and of running patches.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures::StreamExt;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use ivagent::server::protocol::{
    Attached, CallInfo, CancelCall, CreateSession, InstanceRef, ListSessions, Notice, Profile,
    ReadConversation, ReadSession, SayToCall, SessionInfo, SessionRef, StartCall, Welcome,
};
use ivagent::server::{Client, LoggedOut, Notices};
use ivagent::{Delivery, IMAGES, Key, Keys, REPLY, Registry, Side, Trigger};
use ivcore::{CallOutcome, NodeId, RecordId, RecordState, RecordView, SessionId, TreeSnapshot};
use ivllm::{ConversationId, Image, Message};
use ratatui::DefaultTerminal;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::Span;
use serde_json::json;
use tokio::sync::mpsc;

use crate::attach::Attachments;
use crate::input::Input;
use crate::lend::Lenders;
use crate::menu::{Kind, Menu, Outcome, Row, Target};
use crate::reconnect::{Reconnect, Reconnected, refused};
use crate::transcript::{Item, Transcript};

mod attach;
#[cfg(test)]
mod harnesses;
mod help;
mod input;
mod lend;
mod menu;
mod nvim;
mod reconnect;
mod rex;
mod transcript;
mod tty;
mod view;

pub use lend::{Keep, Lends, lender};
pub use reconnect::{Dial, Redial};

/// How far one wheel notch scrolls the transcript.
const WHEEL_LINES: usize = 3;

/// The interfaces the TUI defines, in KDL, for harnesses and runners to use:
/// its editor and terminal, and what triggers dictate and rewrite the prompt
/// with.
pub const INTERFACES: &str = include_str!("tui.kdl");

/// Registers the TUI's implementations of its [`INTERFACES`].
pub fn register(registry: &mut Registry) {
    nvim::register(registry);
    rex::register(registry);
}

/// The default `root` of its tools: `.`, which resolves to the runner's root.
fn here() -> PathBuf {
    PathBuf::from(".")
}

/// A connection to a harness, and an instance to call into.
pub struct Connected {
    pub client: Client,
    pub notices: Notices,
    pub attached: Attached,
}

pub struct Options {
    /// The harness the user talks to, wherever it runs. If its instance has
    /// been used before, the TUI opens on the session it was last used for.
    pub server: Connected,
    /// A harness beside the TUI, whose triggers work on the prompt. Its
    /// bindings win over the server's. An error says why it isn't running; the
    /// TUI shows it, and does without.
    pub own: anyhow::Result<Option<Connected>>,
    /// The exported profile new sessions talk to.
    pub patch: String,
    /// How to return to `server` if its connection drops. Without it, the
    /// TUI does without the server from then on.
    pub redial: Option<Redial>,
    /// What the TUI's own harness lends the server's instance.
    pub lends: Option<Lends>,
}

/// What the TUI was using when it ended. Either may not be what it began
/// with, if it had to reconnect.
pub struct Ended {
    pub client: Client,
    pub instance: InstanceRef,
    /// Whether the user quit, or why it failed.
    pub result: anyhow::Result<()>,
}

/// Runs the TUI until the user quits. Fails if it can't open.
pub async fn run(options: Options) -> anyhow::Result<Ended> {
    let (mut app, heard) = App::open(options).await?;
    let result = async {
        let mut terminal = tty::init(app.mouse)?;
        let result = app.run(&mut terminal, heard).await;
        tty::restore();
        result
    };
    let result = result.await;
    if let Some(lenders) = app.lenders.take() {
        lenders.stop().await;
    }
    let Harness {
        client, instance, ..
    } = app.server;
    Ok(Ended {
        client,
        instance,
        result,
    })
}

/// What the event loop does after an input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
    Suspend,
    Redraw,
}

/// Where the last frame drew each pane, for the mouse. A pane that wasn't
/// drawn is empty.
#[derive(Clone, Copy, Debug, Default)]
struct Areas {
    transcript: Rect,
    /// The substatus segments that open each menu.
    sessions: Rect,
    patches: Rect,
}

/// Which harness something runs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Home {
    /// The one the user talks to.
    Server,
    /// The TUI's own.
    Own,
}

/// A harness the TUI calls.
struct Harness {
    client: Client,
    /// What it calls into.
    instance: InstanceRef,
    /// What's running there.
    records: Vec<RecordView>,
}

/// What each harness tells of its instance, until it hangs up.
struct Heard {
    server: Option<Notices>,
    own: Option<Notices>,
    /// How to return to the server, while it's connected.
    reconnect: Option<Reconnect>,
    /// The return to it, once its connection has dropped.
    returning: Option<BoxFuture<'static, Returned>>,
    /// What there is to say of what's lent.
    lending: Option<mpsc::UnboundedReceiver<String>>,
}

type Returned = (Reconnect, anyhow::Result<(Reconnected, Notices)>);

/// What the TUI hears of a harness.
enum News {
    Notice(Notice),
    /// Its connection dropped, and the TUI is connecting again.
    Reconnecting,
    /// It won't take the TUI back until the user logs in, as this says.
    LoggedOut(String),
    Reconnected(Box<Reconnected>),
    /// It's gone for good, and this is why.
    Lost(String),
    /// Something isn't lent to it, and this is why.
    Unlent(String),
}

/// A trigger, and the harness that runs its patches. One whose bindings the
/// TUI's own triggers all take has none left, and is only listed.
struct Bound {
    home: Home,
    trigger: Trigger,
}

/// A call's conversations as they happen, kept while its Root Frame is in
/// the tree, or while it's watched.
struct Live {
    home: Home,
    /// Each conversation seen, and its agent: to rebuild the transcript
    /// from the store after missing events.
    conversations: Vec<(ConversationId, String)>,
    transcript: Transcript,
    /// The Root Frame's label, kept for after it leaves the tree.
    label: String,
}

impl Live {
    fn new(home: Home) -> Self {
        Self {
            home,
            conversations: Vec::new(),
            transcript: Transcript::default(),
            label: String::new(),
        }
    }
}

struct App {
    server: Harness,
    /// Whether the server's connection dropped, and isn't back yet. What was
    /// running there may still be.
    reconnecting: bool,
    own: Option<Harness>,
    lenders: Option<Lenders>,
    /// The exported world's profiles.
    patches: IndexMap<String, Profile>,
    /// The patch new sessions start with; the sessions list names others.
    default_patch: String,
    patch: String,
    sessions: Vec<SessionInfo>,
    /// Zero selects a new, unsaved session; `n` selects `sessions[n - 1]`.
    selected: usize,
    session: Option<SessionId>,
    transcript: Transcript,
    /// The transcripts of sessions left while their calls ran, which go on
    /// being written until the user returns.
    background: HashMap<SessionId, Transcript>,
    input: Input,
    /// The images the input's `[image #N]` tokens stand for.
    attachments: Attachments,
    menu: Option<Menu>,
    /// The Root Frame whose conversations the main pane shows, in place of
    /// the session's transcript.
    watch: Option<RecordId>,
    live: HashMap<RecordId, Live>,
    /// The Root Frame of each session's call in flight.
    calls: HashMap<SessionId, RecordId>,
    /// What's running in every harness.
    tree: TreeSnapshot,
    /// Lines scrolled back from the bottom of the transcript.
    scroll: usize,
    /// The transcript's width and wrapped line count when last drawn, so
    /// lines added while scrolled back don't move the view.
    seen: (u16, usize),
    /// How far PgUp/PgDn scroll: the transcript's height, less some overlap.
    page: usize,
    areas: Areas,
    /// Whether the transcript shows everything: the system prompt, and
    /// reasoning, tool calls, and results in full.
    detail: bool,
    /// While the key help covers the screen, how far it's scrolled.
    help: Option<usize>,
    /// Whether the TUI takes mouse events; off, the terminal selects text.
    mouse: bool,
    /// Whether the terminal has focus, e.g. among Neovim's windows; out of
    /// it, the cursor hides.
    focused: bool,
    tick: usize,
    triggers: Vec<Bound>,
    /// Root Frames that triggers started, oldest first.
    triggered: IndexMap<RecordId, Fired>,
}

/// A trigger's call in flight.
#[derive(Clone, Debug)]
struct Fired {
    /// The trigger it came from.
    index: usize,
    /// The prompt it took, if it took the prompt.
    prompt: Option<String>,
    /// Whether it's the trigger's `finish`, whose result is the call's own.
    finish: bool,
}

impl Harness {
    fn new(connected: Connected) -> (Self, Notices) {
        let Connected {
            client,
            notices,
            attached,
        } = connected;
        let harness = Self {
            client,
            instance: attached.info.instance,
            records: Vec::new(),
        };
        (harness, notices)
    }
}

impl Heard {
    fn any(&self) -> bool {
        self.server.is_some() || self.own.is_some() || self.returning.is_some()
    }

    /// Returns what's heard next, and of which harness. Never returns once
    /// both are gone for good.
    async fn next(&mut self) -> (Home, News) {
        let Self {
            server,
            own,
            reconnect,
            returning,
            lending,
        } = self;
        async fn hear_of(lending: &mut Option<mpsc::UnboundedReceiver<String>>) -> String {
            let heard = match lending {
                Some(lending) => lending.recv().await,
                None => None,
            };
            match heard {
                Some(heard) => heard,
                None => std::future::pending().await,
            }
        }
        async fn hear(notices: &mut Option<Notices>) -> Option<Notice> {
            match notices {
                Some(notices) => notices.recv().await,
                None => std::future::pending().await,
            }
        }
        async fn arrive(returning: &mut Option<BoxFuture<'static, Returned>>) -> Returned {
            match returning {
                Some(returning) => returning.await,
                None => std::future::pending().await,
            }
        }
        let (home, notice) = tokio::select! {
            notice = hear(server) => (Home::Server, notice),
            notice = hear(own) => (Home::Own, notice),
            why = hear_of(lending) => return (Home::Server, News::Unlent(why)),
            (back, result) = arrive(returning) => {
                *returning = None;
                let news = match result {
                    Ok((reconnected, notices)) => {
                        *server = Some(notices);
                        *reconnect = Some(back);
                        News::Reconnected(Box::new(reconnected))
                    }
                    Err(error) if error.is::<LoggedOut>() => {
                        *returning = Some(Box::pin(back.run()));
                        News::LoggedOut(error.to_string())
                    }
                    Err(error) => News::Lost(format!("won't have the TUI back: {error:#}")),
                };
                return (Home::Server, news);
            }
        };
        if let Some(notice) = notice {
            return (home, News::Notice(notice));
        }
        match home {
            Home::Server => {
                *server = None;
                if let Some(reconnect) = reconnect.take() {
                    *returning = Some(Box::pin(reconnect.run()));
                    return (home, News::Reconnecting);
                }
            }
            Home::Own => *own = None,
        }
        (home, News::Lost("disconnected".to_owned()))
    }
}

impl App {
    /// Opens on the session the server's instance was last used for, if any.
    async fn open(options: Options) -> anyhow::Result<(Self, Heard)> {
        let Options {
            server,
            own,
            patch,
            redial,
            lends,
        } = options;
        let welcome = server.client.welcome();
        let patches = welcome.image_profiles.clone();
        anyhow::ensure!(
            patches.contains_key(&patch),
            "the image exports no profile `{patch}` for the TUI to talk to; add one, e.g. `export \
             {{ profile {patch} \"patch:assistant\" }}`"
        );
        let (own, broken) = match own {
            Ok(own) => (own, None),
            Err(error) => (None, Some(error)),
        };
        let own_triggers = own
            .as_ref()
            .map(|own| own.client.welcome().triggers.clone());
        let mut taken = Vec::new();
        // The TUI's own keys win; a trigger bound to one is left out, and said.
        let mut free = |triggers: Vec<Trigger>| {
            let (free, shadowed): (Vec<_>, Vec<_>) = triggers
                .into_iter()
                .partition(|trigger| !trigger.keys.is_some_and(reserved));
            taken.extend(shadowed);
            free
        };
        let own_triggers = free(own_triggers.unwrap_or_default());
        let triggers = bind(own_triggers, free(welcome.triggers.clone()));
        let sessions = server.client.request(ListSessions {}).await?;
        let attached = server.attached.clone();
        let reconnect = redial.map(|redial| Reconnect::new(redial, &attached));
        let (server, server_notices) = Harness::new(server);
        let (own, own_notices) = own.map(Harness::new).unzip();
        let lenders = lends.map(|lends| Lenders::new(lends, &server.client, &server.instance));
        let (lenders, lending) = lenders.unzip();
        let mut app = Self {
            server,
            reconnecting: false,
            own,
            lenders,
            patches,
            default_patch: patch.clone(),
            patch,
            sessions,
            selected: 0,
            session: None,
            transcript: Transcript::default(),
            background: HashMap::new(),
            input: Input::default(),
            attachments: Attachments::default(),
            menu: None,
            watch: None,
            live: HashMap::new(),
            calls: HashMap::new(),
            tree: TreeSnapshot::default(),
            scroll: 0,
            seen: (0, 0),
            page: 10,
            areas: Areas::default(),
            detail: false,
            help: None,
            mouse: true,
            focused: true,
            tick: 0,
            triggers,
            triggered: IndexMap::new(),
        };
        // First, since it replaces the transcript.
        app.resume(&attached).await?;
        if let Some(error) = broken {
            app.note(
                format!("the TUI's own harness isn't running: {error:#}"),
                true,
            );
        }
        for trigger in taken {
            let keys = trigger
                .keys
                .map(|keys| keys.to_string())
                .unwrap_or_default();
            app.note(
                format!(
                    "trigger `{}`: {keys} is the TUI's own; it's left unbound",
                    trigger.name
                ),
                true,
            );
        }
        let heard = Heard {
            server: Some(server_notices),
            own: own_notices,
            reconnect,
            returning: None,
            lending,
        };
        Ok((app, heard))
    }

    async fn run(
        &mut self,
        terminal: &mut DefaultTerminal,
        mut heard: Heard,
    ) -> anyhow::Result<()> {
        let mut input = EventStream::new();
        let mut ticker = tokio::time::interval(Duration::from_millis(120));

        loop {
            terminal.draw(|frame| self.draw(frame))?;
            tokio::select! {
                event = input.next() => match event {
                    Some(Ok(event)) => match self.on_event(event).await {
                        Ok(Flow::Continue) => {}
                        Ok(Flow::Quit) => break,
                        Ok(Flow::Suspend) => {
                            if let Err(error) = tty::suspend(terminal, self.mouse) {
                                self.note(format!("suspending: {error}"), true);
                            }
                        }
                        Ok(Flow::Redraw) => terminal.clear()?,
                        Err(error) => self.note(format!("{error:#}"), true),
                    },
                    Some(Err(error)) => return Err(error.into()),
                    None => break,
                },
                (home, news) = heard.next(), if heard.any() => {
                    if let Err(error) = self.on_heard(home, news).await {
                        self.note(format!("{error:#}"), true);
                    }
                }
                _ = ticker.tick(), if self.busy() => {
                    self.tick = self.tick.wrapping_add(1);
                }
            }
        }
        Ok(())
    }

    /// Handles terminal input.
    async fn on_event(&mut self, event: Event) -> anyhow::Result<Flow> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                return self.on_key(key).await;
            }
            Event::Mouse(mouse) => match &mut self.help {
                Some(scroll) => match mouse.kind {
                    MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(1),
                    MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(1),
                    _ => {}
                },
                None => self.on_mouse(mouse).await?,
            },
            Event::Paste(text) if self.help.is_none() => {
                self.menu = None;
                // A terminal pastes nothing for an image on the clipboard,
                // and a dropped file's path.
                if text.trim().is_empty() {
                    self.paste_image().await?;
                } else if let Some(path) = attach::pasted_path(&text) {
                    let bytes = tokio::fs::read(&path)
                        .await
                        .with_context(|| format!("reading {}", path.display()))?;
                    self.attach(&bytes)?;
                } else {
                    self.input.paste(&text);
                }
            }
            Event::FocusGained => self.focused = true,
            Event::FocusLost => self.focused = false,
            _ => {}
        }
        Ok(Flow::Continue)
    }

    // Keep `help::BINDINGS` in step with these, and with `Input::handle`.
    async fn on_key(&mut self, key: KeyEvent) -> anyhow::Result<Flow> {
        if let Some(scroll) = &mut self.help {
            match key.code {
                KeyCode::Up => *scroll = scroll.saturating_sub(1),
                KeyCode::Down => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(self.page),
                KeyCode::PageDown => *scroll = scroll.saturating_add(self.page),
                _ => self.help = None,
            }
            return Ok(Flow::Continue);
        }
        if let Some(menu) = &mut self.menu {
            let kind = menu.kind;
            match key.code {
                KeyCode::Tab | KeyCode::BackTab => {
                    self.cycle_menu(key.code == KeyCode::Tab);
                    return Ok(Flow::Continue);
                }
                KeyCode::Char('s') if alt(key) => return self.toggle_menu(Kind::Sessions),
                KeyCode::Char('p') if alt(key) => return self.toggle_menu(Kind::Patches),
                _ => {}
            }
            let rows = self.rows(kind);
            let page = self.page;
            if let Some(menu) = &mut self.menu {
                match menu.handle(key, &rows, page) {
                    Outcome::Kept => {}
                    Outcome::Closed => self.menu = None,
                    Outcome::Chose(target) => self.choose(target).await?,
                }
            }
            return Ok(Flow::Continue);
        }
        // History search takes keys first: Esc and Ctrl+C end it.
        if self.input.searching() && self.input.handle(key) {
            return Ok(Flow::Continue);
        }
        if let Some(index) = self
            .triggers
            .iter()
            .position(|bound| bound.trigger.keys.is_some_and(|keys| chord(keys, key)))
        {
            let text = self.input.text().trim().to_owned();
            self.fire(index, &text, Some(text.clone())).await?;
            return Ok(Flow::Continue);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return self.interrupt().await,
            KeyCode::Char('q') if ctrl => return Ok(Flow::Quit),
            KeyCode::Char('d') if ctrl && self.input.is_empty() => return Ok(Flow::Quit),
            KeyCode::Char('z') if ctrl => return Ok(Flow::Suspend),
            KeyCode::Char('l') if ctrl => return Ok(Flow::Redraw),
            KeyCode::Char('n') if alt(key) => self.select(0).await?,
            KeyCode::Char('s') if alt(key) => return self.toggle_menu(Kind::Sessions),
            KeyCode::Char('p') if alt(key) => return self.toggle_menu(Kind::Patches),
            KeyCode::Char('o') if ctrl => self.cycle_patch(),
            KeyCode::Char('v') if ctrl => self.paste_image().await?,
            KeyCode::Char('r') if alt(key) => self.detail = !self.detail,
            KeyCode::F(1) => self.help = Some(0),
            KeyCode::F(2) => {
                self.mouse = !self.mouse;
                tty::set_mouse(self.mouse)?;
            }
            KeyCode::Esc => {
                if self.watch.is_some() {
                    self.unwatch();
                } else if let Some(root) = self.running() {
                    self.cancel(root).await?;
                } else if let Some((&root, _)) = self.triggered.last() {
                    // E.g. dictation begun by accident: nothing is delivered.
                    self.cancel(root).await?;
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.cycle_menu(key.code == KeyCode::Tab),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Enter if key.modifiers.is_empty() => self.send().await?,
            KeyCode::Char('?') if self.input.is_empty() => self.help = Some(0),
            KeyCode::Home if self.input.is_empty() => self.scroll = usize::MAX,
            KeyCode::End if self.input.is_empty() => self.scroll = 0,
            _ => {
                self.input.handle(key);
            }
        }
        Ok(Flow::Continue)
    }

    /// Ctrl+C: cancels the session's running call, or else clears the input,
    /// or else quits. While the server's away, there's no cancelling.
    async fn interrupt(&mut self) -> anyhow::Result<Flow> {
        if let Some(root) = self.running()
            && !self.reconnecting
        {
            self.cancel(root).await?;
        } else if !self.input.is_empty() {
            self.input.clear();
        } else {
            return Ok(Flow::Quit);
        }
        Ok(Flow::Continue)
    }

    async fn cancel(&self, root: RecordId) -> anyhow::Result<()> {
        let fired = self.triggered.get(&root);
        let home = fired.map_or(Home::Server, |fired| self.triggers[fired.index].home);
        let harness = self.harness(home)?;
        let instance = harness.instance.clone();
        harness.client.request(CancelCall { instance, root }).await
    }

    fn harness(&self, home: Home) -> anyhow::Result<&Harness> {
        match home {
            Home::Server => Ok(&self.server),
            Home::Own => self.own.as_ref().context("the TUI has no harness"),
        }
    }

    /// The wheel scrolls the transcript, or the open menu; a click on a
    /// substatus segment opens its menu, and a click on a menu row takes it.
    async fn on_mouse(&mut self, mouse: MouseEvent) -> anyhow::Result<()> {
        let at = Position::new(mouse.column, mouse.row);
        let Areas {
            transcript,
            sessions,
            patches,
        } = self.areas;
        let in_menu = self
            .menu
            .as_ref()
            .is_some_and(|menu| menu.rect.contains(at));
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = mouse.kind == MouseEventKind::ScrollDown;
                if in_menu {
                    let kind = self.menu.as_ref().map_or(Kind::Sessions, |menu| menu.kind);
                    let rows = self.rows(kind);
                    if let Some(menu) = &mut self.menu {
                        menu.scroll(down, &rows);
                    }
                } else if transcript.contains(at) {
                    // Transcript scroll counts back from the bottom.
                    self.scroll = if down {
                        self.scroll.saturating_sub(WHEEL_LINES)
                    } else {
                        self.scroll.saturating_add(WHEEL_LINES)
                    };
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if in_menu {
                    if let Some(target) = self.menu.as_ref().and_then(|menu| menu.at(at)) {
                        self.choose(target).await?;
                    }
                } else if sessions.contains(at) {
                    self.toggle_menu(Kind::Sessions)?;
                } else if patches.contains(at) {
                    self.toggle_menu(Kind::Patches)?;
                } else {
                    self.menu = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Handles what's heard of `home`.
    async fn on_heard(&mut self, home: Home, news: News) -> anyhow::Result<()> {
        match news {
            News::Notice(notice) => return self.on_notice(home, notice).await,
            News::Reconnecting => {
                self.reconnecting = true;
                // That's routine, and over at once.
                if !self.server.client.lapsed() {
                    self.note("the harness disconnected; reconnecting".to_owned(), true);
                }
            }
            News::LoggedOut(how) => {
                self.note(format!("{how}; this carries on once you have"), true);
            }
            News::Reconnected(reconnected) => return self.on_reconnected(*reconnected).await,
            News::Lost(why) => self.lost(home, &why),
            News::Unlent(why) => self.note(why, true),
        }
        Ok(())
    }

    /// Handles a notice of `home`'s instance.
    async fn on_notice(&mut self, home: Home, notice: Notice) -> anyhow::Result<()> {
        match notice {
            Notice::Message {
                conversation,
                session,
                root,
                agent,
                message,
                ..
            } => self.on_message(
                home,
                root,
                session,
                conversation,
                Item::Message { agent, message },
            ),
            Notice::Delta {
                conversation,
                session,
                root,
                agent,
                part,
                at,
                text,
                ..
            } => {
                let of = (root, conversation);
                if let Some(transcript) = self.transcript_of(session) {
                    transcript.write(of, &agent, part, at, &text);
                }
                let live = self.live(home, of, &agent);
                live.transcript.write(of, &agent, part, at, &text);
            }
            Notice::Tree { records, .. } => {
                self.set_records(home, records);
                self.prune(home);
            }
            Notice::Ended { root, outcome, .. } => {
                for transcript in self.transcripts() {
                    transcript.abandon(Some(root));
                }
                if let Some(live) = self.live.get_mut(&root) {
                    live.transcript.abandon(Some(root));
                }
                self.on_outcome(root, outcome).await?;
            }
            Notice::Missed { .. } => self.reload().await?,
            Notice::Closed { reason, .. } => {
                self.lost(home, &format!("closed the instance: {reason}"));
            }
            Notice::Status { .. } => {}
        }
        Ok(())
    }

    fn set_records(&mut self, home: Home, records: Vec<RecordView>) {
        match (home, &mut self.own) {
            (Home::Server, _) => self.server.records = records,
            (Home::Own, Some(own)) => own.records = records,
            (Home::Own, None) => return,
        }
        let own = self.own.iter().flat_map(|own| &own.records);
        self.tree.records = self.server.records.iter().chain(own).cloned().collect();
    }

    /// Catches up with the server after its connection dropped.
    async fn on_reconnected(&mut self, reconnected: Reconnected) -> anyhow::Result<()> {
        let Reconnected {
            client,
            attached,
            fresh,
            secrets,
        } = reconnected;
        self.reconnecting = false;
        if fresh {
            self.stopped(Home::Server);
            // Nor can its conversations be read any more.
            if self.watch.is_some_and(|root| {
                let live = self.live.get(&root);
                live.is_some_and(|live| live.home == Home::Server)
            }) {
                self.watch = None;
            }
            self.prune(Home::Server);
        }
        self.adopt(client.welcome());
        let lapsed = self.server.client.lapsed();
        self.server.client = client;
        match &mut self.lenders {
            Some(lenders) if fresh => lenders.lend(&self.server.client, &attached.info, &secrets),
            Some(lenders) => lenders.reconnected(&self.server.client),
            None => {}
        }
        self.server.instance = attached.info.instance;
        let caught_up = self.catch_up().await;
        if fresh {
            self.note(
                "reconnected, but what was running on the harness has stopped".to_owned(),
                true,
            );
        } else if !lapsed {
            self.note("reconnected".to_owned(), false);
        }

        // How calls ended meanwhile.
        let calls = attached.calls;
        let known = |root: &RecordId| calls.iter().any(|call| call.root == *root);
        self.calls.retain(|_, root| known(root));
        // The answer to starting one may be what was lost.
        self.calls.extend(in_flight(&calls));
        let triggers = &self.triggers;
        self.triggered
            .retain(|root, fired| triggers[fired.index].home != Home::Server || known(root));
        for call in calls {
            if let Some(outcome) = call.outcome {
                self.on_outcome(call.root, outcome).await?;
            }
        }
        caught_up
    }

    /// Takes up what the server offers, which may have started again with
    /// another image and runner.
    fn adopt(&mut self, welcome: &Welcome) {
        self.patches = welcome.image_profiles.clone();
        let old = std::mem::take(&mut self.triggers);
        let own = old.iter().filter(|bound| bound.home == Home::Own);
        let own = own.map(|bound| bound.trigger.clone()).collect();
        let mut triggers = welcome.triggers.clone();
        triggers.retain(|trigger| !trigger.keys.is_some_and(reserved));
        self.triggers = bind(own, triggers);
        // A call whose trigger is gone has nowhere to deliver to.
        let new = &self.triggers;
        self.triggered.retain(|_, fired| {
            let Bound { home, trigger } = &old[fired.index];
            let index = new
                .iter()
                .position(|bound| bound.home == *home && bound.trigger.name == trigger.name);
            fired.index = index.unwrap_or(fired.index);
            index.is_some()
        });
    }

    /// Reads again what the server may have changed while it couldn't say.
    async fn catch_up(&mut self) -> anyhow::Result<()> {
        self.sessions = self.server.client.request(ListSessions {}).await?;
        let sessions = &self.sessions;
        self.background
            .retain(|id, _| sessions.iter().any(|listed| listed.session.id == *id));
        if let Some(session) = self.session {
            let mut sessions = self.sessions.iter();
            let Some(index) = sessions.position(|candidate| candidate.session.id == session) else {
                // Its messages stay up, though no agent has them any more.
                self.session = None;
                self.selected = 0;
                anyhow::bail!("the harness no longer has this session; a message starts a new one");
            };
            self.selected = index + 1;
        }
        self.reload().await
    }

    /// Gives up on `home`, for the reason `why`.
    fn lost(&mut self, home: Home, why: &str) {
        self.stopped(home);
        let who = match home {
            Home::Server => {
                self.reconnecting = false;
                "the harness"
            }
            Home::Own => "the TUI's own harness",
        };
        self.note(format!("{who} {why}"), true);
    }

    /// Nothing more comes of what was running in `home`.
    fn stopped(&mut self, home: Home) {
        let triggers = &self.triggers;
        self.triggered
            .retain(|_, fired| triggers[fired.index].home != home);
        self.set_records(home, Vec::new());
        for live in self.live.values_mut().filter(|live| live.home == home) {
            live.transcript.abandon(None);
        }
        if home == Home::Server {
            self.calls.clear();
            for transcript in self.transcripts() {
                transcript.abandon(None);
            }
        }
    }

    fn on_message(
        &mut self,
        home: Home,
        root: RecordId,
        session: Option<SessionId>,
        conversation: ConversationId,
        item: Item,
    ) {
        let Item::Message { agent, .. } = &item else {
            return;
        };
        if let Some(transcript) = self.transcript_of(session) {
            transcript.wrote(conversation);
            transcript.push(item.clone());
        }
        let live = self.live(home, (root, conversation), agent);
        live.transcript.wrote(conversation);
        live.transcript.push(item);
    }

    /// Returns what's kept of the call `root` in `home`, noting that `agent`
    /// has `conversation` in it.
    fn live(
        &mut self,
        home: Home,
        (root, conversation): (RecordId, ConversationId),
        agent: &str,
    ) -> &mut Live {
        let live = self.live.entry(root).or_insert_with(|| Live::new(home));
        if !live.conversations.iter().any(|(id, _)| *id == conversation) {
            live.conversations.push((conversation, agent.to_owned()));
        }
        live
    }

    async fn on_outcome(&mut self, root: RecordId, outcome: CallOutcome) -> anyhow::Result<()> {
        if let Some(fired) = self.triggered.shift_remove(&root) {
            return self.deliver(fired, outcome).await;
        }
        // Another client's call isn't among these.
        let mut calls = self.calls.iter();
        let Some((&session, _)) = calls.find(|(_, running)| **running == root) else {
            return Ok(());
        };
        self.calls.remove(&session);
        let (text, error) = match outcome {
            CallOutcome::Returned { terminal, .. } if terminal.as_str() == REPLY => return Ok(()),
            CallOutcome::Returned { terminal, data } => {
                (format!("exited through `{terminal}`: {data}"), false)
            }
            CallOutcome::Exhausted => (
                "the call ended without reaching a terminal action".to_owned(),
                true,
            ),
            CallOutcome::Cancelled => ("cancelled".to_owned(), true),
            CallOutcome::Failed { action, error } => (format!("`{action}` failed: {error}"), true),
        };
        if Some(session) == self.session {
            self.note(text, error);
        } else if let Some(transcript) = self.background.get_mut(&session) {
            transcript.push(Item::Note { text, error });
        }
        Ok(())
    }

    // MARK: Triggers

    /// Calls trigger `index`'s patch with `text`, apart from the session.
    /// `prompt` is the prompt's contents, if `text` is them. Fired again
    /// while its call runs, a trigger with `finish` calls that instead, to
    /// tell the call to finish.
    async fn fire(
        &mut self,
        index: usize,
        text: &str,
        prompt: Option<String>,
    ) -> anyhow::Result<()> {
        let Bound { home, trigger } = &self.triggers[index];
        let harness = self.harness(*home)?;
        let running = self
            .triggered
            .values()
            .any(|fired| fired.index == index && !fired.finish);
        let (target, finish) = match &trigger.finish {
            Some(finish) if running => (finish, true),
            _ => (&trigger.target, false),
        };
        let call = StartCall {
            instance: harness.instance.clone(),
            side: target.side,
            profile: target.profile.clone(),
            hook: target.hook.clone(),
            input: target.input(text),
            session: None,
            caller: Some(format!("trigger:{}", trigger.name)),
        };
        let root = harness.client.request(call).await?;
        let fired = Fired {
            index,
            prompt: prompt.filter(|p| !p.is_empty() && !finish),
            finish,
        };
        self.triggered.insert(root, fired);
        Ok(())
    }

    /// Puts a trigger's result where the trigger says. Only a result through
    /// the patch's first terminal (an agent's `reply`) is delivered; another,
    /// e.g. `failed`, is shown as an error.
    async fn deliver(&mut self, fired: Fired, outcome: CallOutcome) -> anyhow::Result<()> {
        let Fired {
            index,
            prompt,
            finish,
        } = fired;
        let Bound { home, trigger } = &self.triggers[index];
        let name = trigger.name.clone();
        let target = match (&trigger.finish, finish) {
            (Some(finish), true) => finish,
            _ => &trigger.target,
        };
        let data = match outcome {
            CallOutcome::Returned { terminal, data } => {
                let profiles = self.harness(*home)?.client.welcome().profiles(target.side);
                let first = profiles
                    .get(&target.profile)
                    .and_then(|profile| profile.terminals.keys().next())
                    .map(NodeId::as_str);
                if terminal.as_str() != REPLY
                    && first.is_some_and(|first| first != terminal.as_str())
                {
                    let text = Trigger::text(&data);
                    self.note(
                        format!("`{name}` exited through `{terminal}`: {text}"),
                        true,
                    );
                    return Ok(());
                }
                // The call it finished delivers.
                if finish {
                    return Ok(());
                }
                data
            }
            CallOutcome::Exhausted => {
                self.note(
                    format!("`{name}` ended without reaching a terminal action"),
                    true,
                );
                return Ok(());
            }
            CallOutcome::Cancelled => {
                self.note(format!("`{name}` was cancelled"), false);
                return Ok(());
            }
            CallOutcome::Failed { action, error } => {
                self.note(format!("`{name}`: `{action}` failed: {error}"), true);
                return Ok(());
            }
        };
        let text = Trigger::text(&data);
        match trigger.delivery {
            Delivery::Input => self.input.paste(&text),
            Delivery::Replace => {
                if prompt.is_some_and(|prompt| prompt == self.input.text().trim()) {
                    self.input.clear();
                }
                self.input.paste(&text);
            }
            Delivery::Note => self.note(format!("{name}: {text}"), false),
            Delivery::Send => {
                self.input.clear();
                self.input.paste(&text);
                self.send().await?;
            }
        }
        Ok(())
    }

    /// The trigger `text` invokes as a command, and its arguments.
    fn command<'t>(&self, text: &'t str) -> Option<(usize, &'t str)> {
        let rest = text.strip_prefix('/')?;
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let index = self
            .triggers
            .iter()
            .position(|bound| bound.trigger.command.as_deref() == Some(name))?;
        Some((index, args.trim()))
    }

    fn note(&mut self, text: String, error: bool) {
        self.transcript.push(Item::Note { text, error });
        self.scroll = 0;
    }

    // MARK: Sessions

    /// Opens on the session the instance was last called for, and follows
    /// the calls still running.
    async fn resume(&mut self, attached: &Attached) -> anyhow::Result<()> {
        let sessions = &self.sessions;
        let last = attached.calls.iter().rev().find_map(|call| {
            let id = call.session?;
            sessions.iter().position(|listed| listed.session.id == id)
        });
        self.calls.extend(in_flight(&attached.calls));
        if let Some(index) = last {
            self.select(index + 1).await?;
        }
        Ok(())
    }

    /// The Root Frame of the shown session's call in flight.
    fn running(&self) -> Option<RecordId> {
        self.calls.get(&self.session?).copied()
    }

    /// Returns `session`'s transcript, if it's shown or kept up to date in the
    /// background.
    fn transcript_of(&mut self, session: Option<SessionId>) -> Option<&mut Transcript> {
        let session = session?;
        if Some(session) == self.session {
            Some(&mut self.transcript)
        } else {
            self.background.get_mut(&session)
        }
    }

    /// Returns the shown transcript, and those in the background.
    fn transcripts(&mut self) -> impl Iterator<Item = &mut Transcript> {
        std::iter::once(&mut self.transcript).chain(self.background.values_mut())
    }

    /// Shows session `index`. A call running in the one it leaves goes on.
    async fn select(&mut self, index: usize) -> anyhow::Result<()> {
        let listed = index.checked_sub(1).and_then(|i| self.sessions.get(i));
        let session = listed.map(|listed| listed.session.id);
        let patch = listed.map(|listed| listed.session.agent.clone());
        if session.is_some() && session == self.session && self.running().is_some() {
            self.unwatch();
            return Ok(());
        }
        let kept = session.and_then(|session| self.background.remove(&session));
        let transcript = match (kept, session) {
            (Some(kept), _) => kept,
            (None, None) => Transcript::default(),
            (None, Some(session)) => {
                let mut transcript = Transcript::default();
                transcript.replace(self.read(session).await?);
                transcript
            }
        };
        let left = std::mem::replace(&mut self.transcript, transcript);
        if let Some(session) = self.session
            && self.running().is_some()
        {
            self.background.insert(session, left);
        }
        self.selected = index;
        self.session = session;
        if let Some(patch) = patch.filter(|patch| self.patches.contains_key(patch)) {
            self.patch = patch;
        }
        self.unwatch();
        let history = self
            .transcript
            .items()
            .iter()
            .filter_map(|item| match item {
                Item::Message {
                    agent,
                    message: Message::User { content, .. },
                } if runs_in(agent, &self.patch) => Some(content.clone()),
                _ => None,
            })
            .collect();
        self.input.set_history(history);
        Ok(())
    }

    /// Returns what the server calls `session`, one of those it listed.
    fn signed(&self, session: SessionId) -> anyhow::Result<SessionRef> {
        let mut sessions = self.sessions.iter();
        let listed = sessions.find(|listed| listed.session.id == session);
        let listed = listed.context("the harness no longer has this session")?;
        Ok(listed.signed.clone())
    }

    /// Reads `session`'s messages from the server.
    async fn read(&self, session: SessionId) -> anyhow::Result<Vec<Item>> {
        let session = self.signed(session)?;
        let entries = self.server.client.request(ReadSession { session }).await?;
        let items = entries.into_iter().map(|entry| Item::Message {
            agent: entry.agent,
            message: entry.message,
        });
        Ok(items.collect())
    }

    async fn reload(&mut self) -> anyhow::Result<()> {
        let items = match self.session {
            None => Vec::new(),
            Some(session) => self.read(session).await?,
        };
        self.transcript.replace(items);
        let background: Vec<SessionId> = self.background.keys().copied().collect();
        for session in background {
            let items = self.read(session).await?;
            if let Some(transcript) = self.background.get_mut(&session) {
                transcript.replace(items);
            }
        }
        'live: for live in self.live.values_mut() {
            let harness = match live.home {
                Home::Server => &self.server,
                Home::Own => self.own.as_ref().context("the TUI has no harness")?,
            };
            let mut items = Vec::new();
            for (conversation, agent) in &live.conversations {
                let read = ReadConversation {
                    instance: harness.instance.clone(),
                    conversation: *conversation,
                };
                let messages = match harness.client.request(read).await {
                    Ok(messages) => messages,
                    // A server that started again tells only of conversations
                    // since. What's shown of this one stays.
                    Err(error) if refused(&error) => continue 'live,
                    Err(error) => return Err(error),
                };
                for message in messages {
                    items.push(Item::Message {
                        agent: agent.clone(),
                        message,
                    });
                }
            }
            live.transcript.replace(items);
        }
        Ok(())
    }

    fn cycle_patch(&mut self) {
        if self.session.is_some() {
            self.note(
                "a session keeps its patch; Alt+N starts a new one".to_owned(),
                true,
            );
            return;
        }
        let index = self.patches.get_index_of(&self.patch).unwrap_or(0);
        if let Some((name, _)) = self
            .patches
            .get_index((index + 1) % self.patches.len().max(1))
        {
            self.patch = name.clone();
        }
    }

    /// Ctrl+V: attaches the image on the clipboard.
    async fn paste_image(&mut self) -> anyhow::Result<()> {
        match attach::clipboard().await? {
            Some(bytes) => self.attach(&bytes),
            None => {
                self.note("the clipboard holds no image".to_owned(), true);
                Ok(())
            }
        }
    }

    /// Whether the patch's agents' providers all take images.
    fn takes_images(&self) -> bool {
        let patch = self.patches.get(&self.patch);
        patch.is_some_and(|patch| patch.images)
    }

    /// Attaches an image to the message, inserting its token at the cursor,
    /// if the patch's providers take images.
    fn attach(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.takes_images(),
            "patch `{}`'s providers don't all declare `image`, so it can't take images",
            self.patch
        );
        let image = attach::encode(bytes)?;
        let token = self.attachments.add(self.input.text(), image);
        self.input.paste(&token);
        Ok(())
    }

    async fn send(&mut self) -> anyhow::Result<()> {
        let text = self.input.text().trim().to_owned();
        if text.is_empty() {
            return Ok(());
        }
        if let Some((index, args)) = self.command(&text) {
            let args = args.to_owned();
            self.input.submit(text);
            return self.fire(index, &args, None).await;
        }
        let (message, images) = self.attachments.resolve(&text);
        if let Some(root) = self.running() {
            // Said while the call runs: the conversation hears it at its
            // next turn boundary.
            if !images.is_empty() {
                self.note(
                    "images can't be sent while a call runs; Esc cancels it".to_owned(),
                    true,
                );
                return Ok(());
            }
            let say = SayToCall {
                instance: self.server.instance.clone(),
                root,
                text: message,
            };
            if self.server.client.request(say).await? {
                self.input.submit(text);
                self.note("queued for the next turn".to_owned(), false);
            } else {
                self.note("a call is running; Esc cancels it".to_owned(), true);
            }
            return Ok(());
        }
        if !images.is_empty() && !self.takes_images() {
            self.note(
                format!(
                    "patch `{}`'s providers don't all declare `image`; remove the images to send",
                    self.patch
                ),
                true,
            );
            return Ok(());
        }
        let patch = self
            .patches
            .get(&self.patch)
            .ok_or_else(|| anyhow::anyhow!("unknown patch `{}`", self.patch))?;
        let hooks: Vec<NodeId> = patch.hooks.keys().cloned().collect();
        let [hook] = hooks.as_slice() else {
            self.note(
                format!(
                    "patch `{}` has {} hooks; the TUI talks to a patch with one",
                    self.patch,
                    hooks.len()
                ),
                true,
            );
            return Ok(());
        };
        let hook = hook.clone();
        let session = match self.session {
            Some(session) => session,
            None => {
                let title: String = text.chars().take(48).collect();
                let create = CreateSession {
                    profile: self.patch.clone(),
                    title,
                };
                let session = self.server.client.request(create).await?.session.id;
                self.sessions = self.server.client.request(ListSessions {}).await?;
                self.selected = self
                    .sessions
                    .iter()
                    .position(|candidate| candidate.session.id == session)
                    .map_or(0, |index| index + 1);
                self.session = Some(session);
                session
            }
        };
        let call = StartCall {
            instance: self.server.instance.clone(),
            side: Side::Image,
            profile: self.patch.clone(),
            hook,
            input: input(message, images),
            session: Some(self.signed(session)?),
            caller: Some("tui".to_owned()),
        };
        let root = self.server.client.request(call).await?;
        self.input.submit(text);
        self.scroll = 0;
        self.calls.insert(session, root);
        Ok(())
    }

    // MARK: Menus and patches

    /// Whether anything is running (a session's call, or another), or being
    /// waited for.
    fn busy(&self) -> bool {
        !self.calls.is_empty()
            || self.reconnecting
            || self
                .tree
                .records
                .iter()
                .any(|record| record.parent.is_none())
    }

    fn toggle_menu(&mut self, kind: Kind) -> anyhow::Result<Flow> {
        if self.menu.as_ref().is_some_and(|menu| menu.kind == kind) {
            self.menu = None;
        } else {
            self.open_menu(kind);
        }
        Ok(Flow::Continue)
    }

    fn open_menu(&mut self, kind: Kind) {
        let current = match kind {
            Kind::Sessions => Target::Session(self.selected),
            Kind::Patches => Target::Patch(self.watch),
        };
        self.menu = Some(Menu::new(kind, &self.rows(kind), current));
    }

    /// Tab steps through the sessions menu, the patches menu, and neither;
    /// Shift+Tab, back.
    fn cycle_menu(&mut self, forward: bool) {
        let order = [None, Some(Kind::Sessions), Some(Kind::Patches)];
        let now = self.menu.as_ref().map(|menu| menu.kind);
        let index = order.iter().position(|kind| *kind == now).unwrap_or(0);
        let next = if forward {
            index + 1
        } else {
            index + order.len() - 1
        };
        match order[next % order.len()] {
            None => self.menu = None,
            Some(kind) => self.open_menu(kind),
        }
    }

    async fn choose(&mut self, target: Target) -> anyhow::Result<()> {
        self.menu = None;
        match target {
            Target::Session(index) => self.select(index).await?,
            Target::Patch(None) => self.unwatch(),
            Target::Patch(Some(root)) if Some(root) == self.running() => self.unwatch(),
            Target::Patch(Some(root)) => {
                let label = self.tree.records.iter().find(|record| record.id == root);
                let label = label.map(|record| record.label.clone());
                let runs = |own: &Harness| own.records.iter().any(|record| record.id == root);
                let home = match self.own.as_ref().is_some_and(runs) {
                    true => Home::Own,
                    false => Home::Server,
                };
                let live = self.live.entry(root).or_insert_with(|| Live::new(home));
                if let Some(label) = label {
                    live.label = label;
                }
                self.watch = Some(root);
                self.scroll = 0;
                self.seen = (0, 0);
            }
        }
        Ok(())
    }

    fn unwatch(&mut self) {
        self.watch = None;
        self.scroll = 0;
        self.seen = (0, 0);
        self.prune(Home::Server);
        self.prune(Home::Own);
    }

    /// Forgets the conversations of `home`'s calls that have left the tree,
    /// unless they're watched. Another harness's may be ahead of its tree.
    fn prune(&mut self, home: Home) {
        let roots: Vec<RecordId> = self.roots().map(|record| record.id).collect();
        let watch = self.watch;
        self.live
            .retain(|root, live| live.home != home || roots.contains(root) || Some(*root) == watch);
    }

    fn roots(&self) -> impl Iterator<Item = &RecordView> {
        self.tree
            .records
            .iter()
            .filter(|record| record.parent.is_none())
    }

    /// The newest running record under `root`: what its call is doing.
    fn activity(&self, root: RecordId) -> Option<&RecordView> {
        let root_of = root_of(&self.tree.records);
        self.tree
            .records
            .iter()
            .filter(|record| {
                record.id != root
                    && record.state == RecordState::Running
                    && root_of.get(&record.id) == Some(&root)
            })
            .max_by_key(|record| record.seq)
    }

    fn rows(&self, kind: Kind) -> Vec<Row> {
        match kind {
            Kind::Sessions => self.session_rows(),
            Kind::Patches => self.patch_rows(),
        }
    }

    fn session_rows(&self) -> Vec<Row> {
        let now = chrono::Utc::now();
        let new = Row {
            target: Target::Session(0),
            left: vec![Span::raw("+ new session").dark_gray()],
            right: String::new(),
            pinned: true,
        };
        std::iter::once(new)
            .chain(self.sessions.iter().enumerate().map(|(index, listed)| {
                let session = &listed.session;
                let mut left = vec![Span::raw(session.title.replace(['\n', '\r'], " "))];
                if session.agent != self.default_patch {
                    left.push(Span::raw(format!(" · {}", session.agent)).dark_gray());
                }
                let right = if self.calls.contains_key(&session.id) {
                    format!("{} running", SPINNER[self.tick % SPINNER.len()])
                } else if self.background.contains_key(&session.id) {
                    // Its call ended, and the user hasn't seen how.
                    "ended".to_owned()
                } else {
                    age(now - session.created_at)
                };
                Row {
                    target: Target::Session(index + 1),
                    left,
                    right,
                    pinned: false,
                }
            }))
            .collect()
    }

    fn patch_rows(&self) -> Vec<Row> {
        let mut rows = vec![Row {
            target: Target::Patch(None),
            left: vec![Span::raw("↩ this session").dark_gray()],
            right: String::new(),
            pinned: true,
        }];
        let jobs = job_counts(&self.tree.records);
        for (depth, record) in patch_tree(&self.tree.records) {
            let running = self.activity(record.id).is_some();
            let glyph = if running {
                SPINNER[self.tick % SPINNER.len()]
            } else {
                "◇"
            };
            let mut left = vec![
                Span::raw("  ".repeat(depth)),
                Span::raw(format!("{glyph} ")).style(if running {
                    Style::new().yellow()
                } else {
                    Style::new()
                }),
                Span::raw(record.label.clone()),
            ];
            match jobs.get(&record.id) {
                Some(1) => left.push(Span::raw(" · 1 job").dark_gray()),
                Some(count) => left.push(Span::raw(format!(" · {count} jobs")).dark_gray()),
                None => {}
            }
            if Some(record.id) == self.running() {
                left.push(Span::raw(" · this session").dark_gray());
            }
            let right = self
                .activity(record.id)
                .map(|activity| activity.label.clone())
                .unwrap_or_default();
            rows.push(Row {
                target: Target::Patch(Some(record.id)),
                left,
                right,
                pinned: false,
            });
        }
        if let Some(watch) = self.watch
            && !self.roots().any(|record| record.id == watch)
        {
            rows.push(Row {
                target: Target::Patch(Some(watch)),
                left: vec![Span::raw(format!(
                    "✓ {}",
                    self.live.get(&watch).map_or("", |live| live.label.as_str())
                ))],
                right: "finished".to_owned(),
                pinned: false,
            });
        }
        rows
    }
}

/// Returns every trigger, the TUI's own first. A command or keys one of its
/// own takes don't fire the server's.
fn bind(own: Vec<Trigger>, server: Vec<Trigger>) -> Vec<Bound> {
    let server: Vec<Trigger> = server
        .into_iter()
        .map(|mut trigger| {
            trigger
                .command
                .take_if(|command| own.iter().any(|t| t.command.as_ref() == Some(command)));
            trigger
                .keys
                .take_if(|keys| own.iter().any(|t| t.keys == Some(*keys)));
            trigger
        })
        .collect();
    let bound = |home| move |trigger| Bound { home, trigger };
    own.into_iter()
        .map(bound(Home::Own))
        .chain(server.into_iter().map(bound(Home::Server)))
        .collect()
}

/// Returns the sessions with a call running among `calls`, and each one's
/// latest.
fn in_flight(calls: &[CallInfo]) -> impl Iterator<Item = (SessionId, RecordId)> {
    let running = calls.iter().filter(|call| call.outcome.is_none());
    running.filter_map(|call| Some((call.session?, call.root)))
}

/// Spinner frames, for anything running.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Whether `agent`, a conversation's agent (`<patch>/<node>`), is a node of
/// `patch`.
fn runs_in(agent: &str, patch: &str) -> bool {
    agent
        .strip_prefix(patch)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// An agent's input: the message, and the images that go with it.
fn input(message: String, images: Vec<Image>) -> serde_json::Value {
    let mut input = json!({"message": message});
    if !images.is_empty() {
        input[IMAGES] = json!(images);
    }
    input
}

fn alt(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::ALT)
}

/// Whether `key` is the chord `keys`.
fn chord(keys: Keys, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if ctrl != keys.ctrl || alt(key) != keys.alt {
        return false;
    }
    match (keys.key, key.code) {
        // Terminals report a shifted letter as its capital, with or without
        // Shift.
        (Key::Char(want), KeyCode::Char(got)) => want == got,
        (Key::F(want), KeyCode::F(got)) => want == got && shift == keys.shift,
        _ => false,
    }
}

/// Whether the TUI binds `keys` itself; see `help::BINDINGS`.
fn reserved(keys: Keys) -> bool {
    match keys.key {
        Key::F(n) => !keys.ctrl && !keys.alt && matches!(n, 1 | 2),
        Key::Char(c) if keys.ctrl && !keys.alt => "abcdefhjklnopqrtuwyz_/".contains(c),
        Key::Char(c) if keys.alt && !keys.ctrl => "bcdflnprsu<>".contains(c),
        Key::Char(_) => false,
    }
}

/// A short age: `now`, `5m`, `3h`, `2d`, `6w`.
fn age(elapsed: chrono::TimeDelta) -> String {
    let minutes = elapsed.num_minutes();
    match minutes {
        ..1 => "now".to_owned(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        1440..20160 => format!("{}d", minutes / 1440),
        _ => format!("{}w", minutes / 10080),
    }
}

// MARK: The patch tree

/// The Root Frame each record runs under.
fn root_of(records: &[RecordView]) -> HashMap<RecordId, RecordId> {
    let parents: HashMap<RecordId, Option<RecordId>> = records
        .iter()
        .map(|record| (record.id, record.parent))
        .collect();
    parents
        .keys()
        .map(|&id| {
            let mut root = id;
            while let Some(Some(parent)) = parents.get(&root) {
                root = *parent;
            }
            (id, root)
        })
        .collect()
}

/// The record whose tool call started a Root Frame: a subagent's or patch
/// tool's (`tool:<record>`), or a job's (`job:<record>/<id>`).
fn started_by(record: &RecordView) -> Option<RecordId> {
    let caller = record.caller.as_deref()?;
    match caller.strip_prefix("tool:") {
        Some(record) => record.parse().ok(),
        None => ivagent::jobs::job_of(caller).map(|(record, _)| record),
    }
}

/// Running Root Frames, each beneath the call whose tool made it, so a
/// subagent or job sits under the agent that called it.
fn patch_tree(records: &[RecordView]) -> Vec<(usize, &RecordView)> {
    let root_of = root_of(records);
    let parent_of =
        |record: &RecordView| started_by(record).and_then(|caller| root_of.get(&caller).copied());
    let roots: Vec<&RecordView> = records.iter().filter(|r| r.parent.is_none()).collect();
    let mut children: HashMap<Option<RecordId>, Vec<&RecordView>> = HashMap::new();
    for record in &roots {
        let parent = parent_of(record).filter(|parent| *parent != record.id);
        let parent = parent.filter(|parent| roots.iter().any(|root| root.id == *parent));
        children.entry(parent).or_default().push(record);
    }
    let mut out = Vec::new();
    let mut stack: Vec<(&RecordView, usize)> = children
        .get(&None)
        .into_iter()
        .flatten()
        .rev()
        .map(|record| (*record, 0))
        .collect();
    while let Some((record, depth)) = stack.pop() {
        out.push((depth, record));
        if let Some(kids) = children.get(&Some(record.id)) {
            stack.extend(kids.iter().rev().map(|kid| (*kid, depth + 1)));
        }
    }
    out
}

/// How many jobs each Root Frame has running: those started by a tool call
/// in the frame itself, not in frames beneath it.
fn job_counts(records: &[RecordView]) -> HashMap<RecordId, usize> {
    let root_of = root_of(records);
    let mut counts = HashMap::new();
    for record in records.iter().filter(|record| record.parent.is_none()) {
        if let Some((caller, _)) = record.caller.as_deref().and_then(ivagent::jobs::job_of)
            && let Some(&frame) = root_of.get(&caller)
        {
            *counts.entry(frame).or_insert(0) += 1;
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn chords_match_their_keys_only() {
        let keys: Keys = "ctrl-alt-t".parse().unwrap();
        let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert!(chord(keys, key(KeyCode::Char('t'), both)));
        assert!(!chord(keys, key(KeyCode::Char('t'), KeyModifiers::ALT)));
        assert!(!chord(keys, key(KeyCode::Char('u'), both)));
        let shifted: Keys = "alt-V".parse().unwrap();
        assert!(chord(
            shifted,
            key(KeyCode::Char('V'), KeyModifiers::ALT | KeyModifiers::SHIFT)
        ));
        assert!(!chord(shifted, key(KeyCode::Char('v'), KeyModifiers::ALT)));
        let f5: Keys = "f5".parse().unwrap();
        assert!(chord(f5, key(KeyCode::F(5), KeyModifiers::NONE)));
    }

    fn record(parent: Option<RecordId>, caller: Option<String>, label: &str) -> RecordView {
        RecordView {
            id: RecordId::generate(),
            parent,
            seq: 0,
            label: label.to_owned(),
            kind: if parent.is_none() {
                "root"
            } else {
                "intrinsic"
            }
            .into(),
            state: RecordState::Running,
            caller,
            actor: None,
            instance: None,
        }
    }

    #[test]
    fn jobs_sit_under_and_count_toward_the_frame_that_started_them() {
        use ivagent::jobs::caller;

        let agent = record(None, Some("tui".into()), "assistant");
        let facilitator = record(Some(agent.id), None, "facilitator");
        let build = record(None, Some(caller(facilitator.id, "j1")), "job");
        let test = record(None, Some(caller(facilitator.id, "j2")), "job");
        let sub = record(None, Some(format!("tool:{}", facilitator.id)), "researcher");
        let sub_facilitator = record(Some(sub.id), None, "facilitator");
        let grep = record(None, Some(caller(sub_facilitator.id, "j1")), "job");
        let records = [
            agent.clone(),
            facilitator,
            build,
            test,
            sub.clone(),
            sub_facilitator,
            grep,
        ];

        let counts = job_counts(&records);
        assert_eq!(counts.get(&agent.id), Some(&2));
        // A subagent's jobs are its own, not its caller's.
        assert_eq!(counts.get(&sub.id), Some(&1));

        let tree: Vec<(usize, &str)> = patch_tree(&records)
            .into_iter()
            .map(|(depth, record)| (depth, record.label.as_str()))
            .collect();
        assert_eq!(
            tree,
            [
                (0, "assistant"),
                (1, "job"),
                (1, "job"),
                (1, "researcher"),
                (2, "job"),
            ]
        );
    }

    #[test]
    fn the_tuis_own_keys_are_reserved() {
        for taken in ["ctrl-c", "ctrl-o", "alt-s", "alt-p", "alt-b", "f1"] {
            assert!(reserved(taken.parse().unwrap()), "{taken}");
        }
        for free in ["alt-v", "ctrl-alt-t", "ctrl-g", "f5"] {
            assert!(!reserved(free.parse().unwrap()), "{free}");
        }
    }
}
