//! A terminal UI for chatting with agents while watching the Activation Tree.

use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use futures::StreamExt;
use indexmap::IndexMap;
use ivagent::{AgentEvent, ConversationStore, REPLY, START, Session};
use ivcore::{CallOptions, CallOutcome, HarnessHandle, Patch, RecordId, SessionId, TreeSnapshot};
use ivllm::Message;
use ratatui::DefaultTerminal;
use ratatui::layout::{Position, Rect};
use serde_json::json;
use tokio::sync::{broadcast, mpsc};

use crate::input::Input;
use crate::transcript::{Item, Transcript};

mod help;
mod input;
mod transcript;
mod tty;
mod view;

/// How far one wheel notch scrolls the transcript.
const WHEEL_LINES: usize = 3;

pub struct Options {
    pub harness: HarnessHandle,
    pub store: Arc<dyn ConversationStore>,
    pub events: broadcast::Receiver<AgentEvent>,
    pub agents: IndexMap<String, Arc<Patch>>,
    /// The agent new sessions talk to.
    pub agent: String,
}

/// Runs the TUI until the user quits.
pub async fn run(options: Options) -> anyhow::Result<()> {
    let Options {
        harness,
        store,
        events,
        agents,
        agent,
    } = options;
    let sessions = store.sessions().await?;
    let mut app = App {
        harness,
        store,
        agents,
        default_agent: agent.clone(),
        agent,
        sessions,
        selected: 0,
        session: None,
        transcript: Transcript::default(),
        input: Input::default(),
        focus: Focus::Input,
        running: None,
        tree: TreeSnapshot::default(),
        scroll: 0,
        seen: (0, 0),
        page: 10,
        tree_scroll: 0,
        sessions_offset: 0,
        reveal: true,
        areas: Areas::default(),
        detail: false,
        help: None,
        mouse: true,
        focused: true,
        tick: 0,
    };
    let mut terminal = tty::init(app.mouse)?;
    let result = app.run(&mut terminal, events).await;
    tty::restore();
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Input,
    Sessions,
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
    sessions: Rect,
    transcript: Rect,
    tree: Rect,
    input: Rect,
}

struct App {
    harness: HarnessHandle,
    store: Arc<dyn ConversationStore>,
    agents: IndexMap<String, Arc<Patch>>,
    /// The agent new sessions start with; the sessions list names others.
    default_agent: String,
    agent: String,
    sessions: Vec<Session>,
    /// Zero selects a new, unsaved session; `n` selects `sessions[n - 1]`.
    selected: usize,
    session: Option<SessionId>,
    transcript: Transcript,
    input: Input,
    focus: Focus,
    /// The Root Frame of the call in flight.
    running: Option<RecordId>,
    tree: TreeSnapshot,
    /// Lines scrolled back from the bottom of the transcript.
    scroll: usize,
    /// The transcript's width and wrapped line count when last drawn, so
    /// lines added while scrolled back don't move the view.
    seen: (u16, usize),
    /// How far PgUp/PgDn scroll: the transcript's height, less some overlap.
    page: usize,
    /// Lines scrolled down from the top of the activation tree.
    tree_scroll: usize,
    /// The first session row shown (row zero is "new session").
    sessions_offset: usize,
    /// Whether the next draw scrolls the sessions list to the selection.
    reveal: bool,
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
                    Ok(()) => self.tree = tree.borrow_and_update().clone(),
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
                Some((root, outcome)) = finished.recv() => self.on_outcome(root, outcome),
                _ = ticker.tick(), if self.running.is_some() => {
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
                self.focus = Focus::Input;
                self.input.paste(&text);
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
        // History search takes keys first: Esc and Ctrl+C end it.
        if self.focus == Focus::Input && self.input.searching() && self.input.handle(key) {
            return Ok(Flow::Continue);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => return Ok(self.interrupt()),
            KeyCode::Char('q') if ctrl => return Ok(Flow::Quit),
            KeyCode::Char('d') if ctrl && self.input.is_empty() => return Ok(Flow::Quit),
            KeyCode::Char('z') if ctrl => return Ok(Flow::Suspend),
            KeyCode::Char('l') if ctrl => return Ok(Flow::Redraw),
            KeyCode::Char('n') if alt => self.select(0).await?,
            KeyCode::Char('o') if ctrl => self.cycle_agent(),
            KeyCode::Char('r') if alt => self.detail = !self.detail,
            KeyCode::F(1) => self.help = Some(0),
            KeyCode::F(2) => {
                self.mouse = !self.mouse;
                tty::set_mouse(self.mouse)?;
            }
            KeyCode::Esc => match self.running {
                Some(root) => self.harness.cancel(root),
                None => self.focus = Focus::Input,
            },
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Input => Focus::Sessions,
                    Focus::Sessions => Focus::Input,
                };
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(self.page),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(self.page),
            code => match self.focus {
                Focus::Sessions => match code {
                    KeyCode::Up if self.selected > 0 => self.select(self.selected - 1).await?,
                    KeyCode::Down if self.selected < self.sessions.len() => {
                        self.select(self.selected + 1).await?;
                    }
                    KeyCode::Enter => self.focus = Focus::Input,
                    _ => {}
                },
                Focus::Input => match code {
                    KeyCode::Enter if key.modifiers.is_empty() => self.send(outcomes).await?,
                    KeyCode::Char('?') if self.input.is_empty() => self.help = Some(0),
                    KeyCode::Home if self.input.is_empty() => self.scroll = usize::MAX,
                    KeyCode::End if self.input.is_empty() => self.scroll = 0,
                    _ => {
                        self.input.handle(key);
                    }
                },
            },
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

    /// The wheel scrolls whatever pane is under the pointer; a click opens a
    /// session or focuses the input.
    async fn on_mouse(&mut self, mouse: MouseEvent) -> anyhow::Result<()> {
        let at = Position::new(mouse.column, mouse.row);
        let Areas {
            sessions,
            transcript,
            tree,
            input,
        } = self.areas;
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = mouse.kind == MouseEventKind::ScrollUp;
                // Transcript scroll counts from the bottom; the others, the top.
                let step = |value: usize, by: usize, back: bool| {
                    if back {
                        value.saturating_add(by)
                    } else {
                        value.saturating_sub(by)
                    }
                };
                if transcript.contains(at) {
                    self.scroll = step(self.scroll, WHEEL_LINES, up);
                } else if tree.contains(at) {
                    self.tree_scroll = step(self.tree_scroll, 1, !up);
                } else if sessions.contains(at) {
                    self.sessions_offset = step(self.sessions_offset, 1, !up);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if input.contains(at) {
                    self.focus = Focus::Input;
                } else if sessions.contains(at) {
                    let row = self.sessions_offset + usize::from(at.y - sessions.y);
                    if row <= self.sessions.len() {
                        self.select(row).await?;
                        self.focus = Focus::Input;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_agent(&mut self, event: AgentEvent) {
        if let AgentEvent::Message {
            session: Some(session),
            agent,
            message,
            ..
        } = event
            && self.session == Some(session)
        {
            self.transcript.push(Item::Message {
                agent: agent.to_string(),
                message,
            });
        }
    }

    fn on_outcome(&mut self, root: RecordId, outcome: CallOutcome) {
        if self.running == Some(root) {
            self.running = None;
        }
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
        self.scroll = 0;
        self.reveal = true;
        match index
            .checked_sub(1)
            .and_then(|index| self.sessions.get(index))
        {
            None => self.session = None,
            Some(session) => {
                self.session = Some(session.id);
                if self.agents.contains_key(&session.agent) {
                    self.agent = session.agent.clone();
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
                    message: Message::User { content },
                } if *agent == self.agent => Some(content.clone()),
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
        Ok(())
    }

    fn cycle_agent(&mut self) {
        if self.session.is_some() {
            self.note(
                "a session keeps its agent; Alt+N starts a new one".to_owned(),
                true,
            );
            return;
        }
        let index = self.agents.get_index_of(&self.agent).unwrap_or(0);
        if let Some((name, _)) = self.agents.get_index((index + 1) % self.agents.len()) {
            self.agent = name.clone();
        }
    }

    async fn send(&mut self, outcomes: &Outcomes) -> anyhow::Result<()> {
        let text = self.input.text().trim().to_owned();
        if text.is_empty() {
            return Ok(());
        }
        if self.running.is_some() {
            self.note("a call is running; Esc cancels it".to_owned(), true);
            return Ok(());
        }
        let patch = self
            .agents
            .get(&self.agent)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown agent `{}`", self.agent))?;
        let session = match self.session {
            Some(session) => session,
            None => {
                let title: String = text.chars().take(48).collect();
                let session = self.store.create_session(&self.agent, &title).await?;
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
            .harness
            .call(&patch, START, json!({"message": text}), options)?;
        self.input.submit(text);
        self.scroll = 0;
        self.running = Some(call.root);
        let outcomes = outcomes.clone();
        tokio::spawn(async move {
            let root = call.root;
            let outcome = call.outcome().await;
            // The UI may have quit; nothing is left to report to.
            let _ = outcomes.send((root, outcome));
        });
        Ok(())
    }
}
