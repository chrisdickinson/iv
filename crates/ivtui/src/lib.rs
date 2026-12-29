//! A terminal UI for chatting with agents while watching the Activation Tree.
//!
//! One main pane shows a transcript: the session's, or that of a patch
//! running in the Activation Tree, e.g. a subagent, while it's watched. Below
//! it: a statusline, the prompt, and a substatus line whose segments open
//! menus of sessions and of running patches.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Context;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures::StreamExt;
use indexmap::IndexMap;
use ivagent::inbox::Inbox;
use ivagent::{
    AgentEvent, Capability, ConversationStore, Delivery, ExportInstance, IMAGES, Key, Keys, REPLY,
    Registry, Session, Side, Trigger,
};
use ivcore::{
    CallOptions, CallOutcome, HarnessHandle, NodeId, Patch, RecordId, RecordState, RecordView,
    SessionId, TreeSnapshot,
};
use ivllm::{ConversationId, Image, Message};
use ratatui::DefaultTerminal;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::Span;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};

use crate::attach::Attachments;
use crate::input::Input;
use crate::menu::{Kind, Menu, Outcome, Row, Target};
use crate::transcript::{Item, Transcript};

mod attach;
mod help;
mod input;
mod menu;
mod nvim;
mod rex;
mod transcript;
mod tty;
mod view;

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

pub struct Options {
    pub harness: HarnessHandle,
    pub store: Arc<dyn ConversationStore>,
    pub events: broadcast::Receiver<AgentEvent>,
    /// The instance of the image's exported world the TUI calls into.
    pub export: Arc<ExportInstance>,
    /// The instance of the runner's own patches, if it declares any, which
    /// triggers call too.
    pub runner: Option<Arc<ExportInstance>>,
    /// The exported profile new sessions talk to.
    pub patch: String,
    /// Commands and keys that call patches.
    pub triggers: Vec<Trigger>,
}

/// Runs the TUI until the user quits.
pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options {
        harness,
        store,
        events,
        export,
        runner,
        patch,
        triggers,
    } = options;
    let patches = export.world().profiles().clone();
    let images = export
        .world()
        .capabilities()
        .clone()
        .into_iter()
        .filter(|(_, declared)| declared.contains(&Capability::Image))
        .map(|(patch, _)| patch)
        .collect();
    let sessions = store.sessions().await?;
    // The TUI's own keys win; a trigger bound to one is left out, and said.
    let (triggers, shadowed): (Vec<_>, Vec<_>) = triggers
        .into_iter()
        .partition(|trigger| !trigger.keys.is_some_and(reserved));
    let mut app = App {
        harness,
        store,
        export,
        runner,
        patches,
        default_patch: patch.clone(),
        patch,
        sessions,
        selected: 0,
        session: None,
        transcript: Transcript::default(),
        input: Input::default(),
        attachments: Attachments::default(),
        images,
        menu: None,
        watch: None,
        live: HashMap::new(),
        running: None,
        inboxes: HashMap::new(),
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
    for trigger in shadowed {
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
    let mut terminal = tty::init(app.mouse)?;
    let result = app.run(&mut terminal, events).await;
    tty::restore();
    result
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

/// A call's conversations as they happen, kept while its Root Frame is in
/// the tree, or while it's watched.
#[derive(Default)]
struct Live {
    /// Each conversation seen, and its agent: to rebuild the transcript
    /// from the store after missing events.
    conversations: Vec<(ConversationId, String)>,
    transcript: Transcript,
    /// The Root Frame's label, kept for after it leaves the tree.
    label: String,
}

struct App {
    harness: HarnessHandle,
    store: Arc<dyn ConversationStore>,
    export: Arc<ExportInstance>,
    /// The runner's own patches.
    runner: Option<Arc<ExportInstance>>,
    /// The exported world's profiles' patches, by profile.
    patches: IndexMap<String, Arc<Patch>>,
    /// The patch new sessions start with; the sessions list names others.
    default_patch: String,
    patch: String,
    sessions: Vec<Session>,
    /// Zero selects a new, unsaved session; `n` selects `sessions[n - 1]`.
    selected: usize,
    session: Option<SessionId>,
    transcript: Transcript,
    input: Input,
    /// The images the input's `[image #N]` tokens stand for.
    attachments: Attachments,
    /// The patches whose agents' providers all take images.
    images: HashSet<String>,
    menu: Option<Menu>,
    /// The Root Frame whose conversations the main pane shows, in place of
    /// the session's transcript.
    watch: Option<RecordId>,
    live: HashMap<RecordId, Live>,
    /// The Root Frame of the call in flight.
    running: Option<RecordId>,
    /// Running calls' conversations' inboxes, by Root Frame: what the user
    /// says while the session's call runs goes to its inbox.
    inboxes: HashMap<RecordId, Weak<Inbox>>,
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
    triggers: Vec<Trigger>,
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

type Outcomes = mpsc::UnboundedSender<(RecordId, CallOutcome)>;

impl App {
    async fn run(
        &mut self,
        terminal: &mut DefaultTerminal,
        mut events: broadcast::Receiver<AgentEvent>,
    ) -> anyhow::Result<()> {
        let mut input = EventStream::new();
        let mut tree = self.harness.tree();
        let (outcomes, mut finished) = mpsc::unbounded_channel();
        let mut ticker = tokio::time::interval(Duration::from_millis(120));
        let (mut tree_open, mut events_open) = (true, true);

        loop {
            terminal.draw(|frame| self.draw(frame))?;
            tokio::select! {
                event = input.next() => match event {
                    Some(Ok(event)) => match self.on_event(event, &outcomes).await {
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
                changed = tree.changed(), if tree_open => match changed {
                    Ok(()) => {
                        self.tree = tree.borrow_and_update().clone();
                        self.prune();
                    }
                    Err(_) => tree_open = false,
                },
                event = events.recv(), if events_open => match event {
                    Ok(event) => self.on_agent(event),
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if let Err(error) = self.reload().await {
                            self.note(format!("{error:#}"), true);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => events_open = false,
                },
                Some((root, outcome)) = finished.recv() => {
                    if let Err(error) = self.on_outcome(root, outcome, &outcomes).await {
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
    async fn on_event(&mut self, event: Event, outcomes: &Outcomes) -> anyhow::Result<Flow> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                return self.on_key(key, outcomes).await;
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
    async fn on_key(&mut self, key: KeyEvent, outcomes: &Outcomes) -> anyhow::Result<Flow> {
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
            .position(|t| t.keys.is_some_and(|k| chord(k, key)))
        {
            let text = self.input.text().trim().to_owned();
            self.fire(index, &text, Some(text.clone()), outcomes)?;
            return Ok(Flow::Continue);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return Ok(self.interrupt()),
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
                } else if let Some(root) = self.running {
                    self.harness.cancel(root);
                } else if let Some((&root, _)) = self.triggered.last() {
                    // E.g. dictation begun by accident: nothing is delivered.
                    self.harness.cancel(root);
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.cycle_menu(key.code == KeyCode::Tab),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page),
            KeyCode::Enter if key.modifiers.is_empty() => self.send(outcomes).await?,
            KeyCode::Char('?') if self.input.is_empty() => self.help = Some(0),
            KeyCode::Home if self.input.is_empty() => self.scroll = usize::MAX,
            KeyCode::End if self.input.is_empty() => self.scroll = 0,
            _ => {
                self.input.handle(key);
            }
        }
        Ok(Flow::Continue)
    }

    /// Ctrl+C: cancels the running call, or else clears the input, or else
    /// quits.
    fn interrupt(&mut self) -> Flow {
        if let Some(root) = self.running {
            self.harness.cancel(root);
        } else if !self.input.is_empty() {
            self.input.clear();
        } else {
            return Flow::Quit;
        }
        Flow::Continue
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

    fn on_agent(&mut self, event: AgentEvent) {
        if let AgentEvent::Inbox { root, inbox, .. } = &event {
            // The first conversation in a call is the agent's own; a
            // subagent's runs in its own Root Frame.
            self.inboxes
                .entry(*root)
                .or_insert_with(|| Arc::downgrade(inbox));
            return;
        }
        let AgentEvent::Message {
            conversation,
            session,
            root,
            agent,
            message,
        } = event
        else {
            return;
        };
        let live = self.live.entry(root).or_default();
        if !live.conversations.iter().any(|(id, _)| *id == conversation) {
            live.conversations.push((conversation, agent.to_string()));
        }
        let item = Item::Message {
            agent: agent.to_string(),
            message,
        };
        if session.is_some() && session == self.session {
            self.transcript.push(item.clone());
        }
        live.transcript.push(item);
    }

    async fn on_outcome(
        &mut self,
        root: RecordId,
        outcome: CallOutcome,
        outcomes: &Outcomes,
    ) -> anyhow::Result<()> {
        if let Some(fired) = self.triggered.shift_remove(&root) {
            return self.deliver(fired, outcome, outcomes).await;
        }
        if self.running == Some(root) {
            self.running = None;
        }
        self.inboxes.remove(&root);
        match outcome {
            CallOutcome::Returned { terminal, .. } if terminal.as_str() == REPLY => {}
            CallOutcome::Returned { terminal, data } => {
                self.note(format!("exited through `{terminal}`: {data}"), false);
            }
            CallOutcome::Exhausted => {
                self.note(
                    "the call ended without reaching a terminal action".to_owned(),
                    true,
                );
            }
            CallOutcome::Cancelled => self.note("cancelled".to_owned(), true),
            CallOutcome::Failed { action, error } => {
                self.note(format!("`{action}` failed: {error}"), true);
            }
        }
        Ok(())
    }

    // MARK: Triggers

    /// Calls trigger `index`'s patch with `text`, apart from the session.
    /// `prompt` is the prompt's contents, if `text` is them. Fired again
    /// while its call runs, a trigger with `finish` calls that instead, to
    /// tell the call to finish.
    fn fire(
        &mut self,
        index: usize,
        text: &str,
        prompt: Option<String>,
        outcomes: &Outcomes,
    ) -> anyhow::Result<()> {
        let trigger = &self.triggers[index];
        let running = self
            .triggered
            .values()
            .any(|fired| fired.index == index && !fired.finish);
        let (target, finish) = match &trigger.finish {
            Some(finish) if running => (finish, true),
            _ => (&trigger.target, false),
        };
        let options = CallOptions {
            session: None,
            caller: Some(format!("trigger:{}", trigger.name)),
        };
        let instance = self
            .callee(target.side)
            .ok_or_else(|| anyhow::anyhow!("the runner declares no patches"))?;
        let call = instance.call(
            &target.profile,
            target.hook.clone(),
            target.input(text),
            options,
        )?;
        let fired = Fired {
            index,
            prompt: prompt.filter(|p| !p.is_empty() && !finish),
            finish,
        };
        self.triggered.insert(call.root(), fired);
        let outcomes = outcomes.clone();
        tokio::spawn(async move {
            let root = call.root();
            let outcome = call.outcome().await;
            let _ = outcomes.send((root, outcome));
        });
        Ok(())
    }

    /// The instance whose patches `side` names.
    fn callee(&self, side: Side) -> Option<&Arc<ExportInstance>> {
        match side {
            Side::Image => Some(&self.export),
            Side::Runner => self.runner.as_ref(),
        }
    }

    /// Puts a trigger's result where the trigger says. Only a result through
    /// the patch's first terminal (an agent's `reply`) is delivered; another,
    /// e.g. `failed`, is shown as an error.
    async fn deliver(
        &mut self,
        fired: Fired,
        outcome: CallOutcome,
        outcomes: &Outcomes,
    ) -> anyhow::Result<()> {
        let Fired {
            index,
            prompt,
            finish,
        } = fired;
        let trigger = &self.triggers[index];
        let name = trigger.name.clone();
        let target = match (&trigger.finish, finish) {
            (Some(finish), true) => finish,
            _ => &trigger.target,
        };
        let data = match outcome {
            CallOutcome::Returned { terminal, data } => {
                let first = self
                    .callee(target.side)
                    .and_then(|instance| instance.world().profiles().get(&target.profile))
                    .and_then(|patch| patch.terminals().next())
                    .map(|(id, _)| id.as_str());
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
                self.send(outcomes).await?;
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
            .position(|trigger| trigger.command.as_deref() == Some(name))?;
        Some((index, args.trim()))
    }

    fn note(&mut self, text: String, error: bool) {
        self.transcript.push(Item::Note { text, error });
        self.scroll = 0;
    }

    // MARK: Sessions

    async fn select(&mut self, index: usize) -> anyhow::Result<()> {
        if self.running.is_some() {
            self.note("a call is running; Esc cancels it".to_owned(), true);
            return Ok(());
        }
        self.selected = index;
        self.unwatch();
        match index
            .checked_sub(1)
            .and_then(|index| self.sessions.get(index))
        {
            None => self.session = None,
            Some(session) => {
                self.session = Some(session.id);
                if self.patches.contains_key(&session.agent) {
                    self.patch = session.agent.clone();
                }
            }
        }
        self.reload().await?;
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

    async fn reload(&mut self) -> anyhow::Result<()> {
        let items = match self.session {
            None => Vec::new(),
            Some(session) => self
                .store
                .transcript(session)
                .await?
                .into_iter()
                .map(|entry| Item::Message {
                    agent: entry.agent,
                    message: entry.message,
                })
                .collect(),
        };
        self.transcript.replace(items);
        for live in self.live.values_mut() {
            let mut items = Vec::new();
            for (conversation, agent) in &live.conversations {
                for message in self.store.messages(*conversation).await? {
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
        if let Some((name, _)) = self.patches.get_index((index + 1) % self.patches.len()) {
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

    /// Attaches an image to the message, inserting its token at the cursor,
    /// if the patch's providers take images.
    fn attach(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.images.contains(&self.patch),
            "patch `{}`'s providers don't all declare `image`, so it can't take images",
            self.patch
        );
        let image = attach::encode(bytes)?;
        let token = self.attachments.add(self.input.text(), image);
        self.input.paste(&token);
        Ok(())
    }

    async fn send(&mut self, outcomes: &Outcomes) -> anyhow::Result<()> {
        let text = self.input.text().trim().to_owned();
        if text.is_empty() {
            return Ok(());
        }
        if let Some((index, args)) = self.command(&text) {
            let args = args.to_owned();
            self.input.submit(text);
            return self.fire(index, &args, None, outcomes);
        }
        let (message, images) = self.attachments.resolve(&text);
        if let Some(root) = self.running {
            // Said while the call runs: the conversation hears it at its
            // next turn boundary.
            let inbox = self.inboxes.get(&root).and_then(Weak::upgrade);
            match inbox {
                Some(inbox) if images.is_empty() => {
                    inbox.say(message);
                    self.input.submit(text);
                    self.note("queued for the next turn".to_owned(), false);
                }
                Some(_) => self.note(
                    "images can't be sent while a call runs; Esc cancels it".to_owned(),
                    true,
                ),
                None => self.note("a call is running; Esc cancels it".to_owned(), true),
            }
            return Ok(());
        }
        if !images.is_empty() && !self.images.contains(&self.patch) {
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
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown patch `{}`", self.patch))?;
        let hooks: Vec<NodeId> = patch.hooks().map(|(hook, _)| hook.clone()).collect();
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
                let session = self.store.create_session(&self.patch, &title).await?;
                self.sessions = self.store.sessions().await?;
                self.selected = self
                    .sessions
                    .iter()
                    .position(|candidate| candidate.id == session)
                    .map_or(0, |index| index + 1);
                self.session = Some(session);
                session
            }
        };
        let options = CallOptions {
            session: Some(session),
            caller: Some("tui".to_owned()),
        };
        let call = self
            .export
            .call(&self.patch, hook, input(message, images), options)?;
        self.input.submit(text);
        self.scroll = 0;
        self.running = Some(call.root());
        let outcomes = outcomes.clone();
        tokio::spawn(async move {
            let root = call.root();
            let outcome = call.outcome().await;
            // The UI may have quit; nothing is left to report to.
            let _ = outcomes.send((root, outcome));
        });
        Ok(())
    }

    // MARK: Menus and patches

    /// Whether anything is running: the session's call, or another.
    fn busy(&self) -> bool {
        self.running.is_some()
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
            Target::Patch(Some(root)) if Some(root) == self.running => self.unwatch(),
            Target::Patch(Some(root)) => {
                let label = self.tree.records.iter().find(|record| record.id == root);
                let label = label.map(|record| record.label.clone());
                let live = self.live.entry(root).or_default();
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
        self.prune();
    }

    /// Forgets the conversations of calls that have left the tree, unless
    /// they're watched.
    fn prune(&mut self) {
        let roots: Vec<RecordId> = self.roots().map(|record| record.id).collect();
        let watch = self.watch;
        self.live
            .retain(|root, _| roots.contains(root) || Some(*root) == watch);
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
            .chain(self.sessions.iter().enumerate().map(|(index, session)| {
                let mut left = vec![Span::raw(session.title.replace(['\n', '\r'], " "))];
                if session.agent != self.default_patch {
                    left.push(Span::raw(format!(" · {}", session.agent)).dark_gray());
                }
                Row {
                    target: Target::Session(index + 1),
                    left,
                    right: age(now - session.created_at),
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
            if Some(record.id) == self.running {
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
            },
            state: RecordState::Running,
            caller,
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
