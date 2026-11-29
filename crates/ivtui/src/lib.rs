//! A terminal UI for chatting with agents while watching the Activation Tree.

use std::io::stdout;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
};
use futures::StreamExt;
use indexmap::IndexMap;
use ivagent::{AgentEvent, ConversationStore, REPLY, START, Session};
use ivcore::{CallOptions, CallOutcome, HarnessHandle, Patch, RecordId, SessionId, TreeSnapshot};
use ivllm::Message;
use ratatui::DefaultTerminal;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};

mod view;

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
        agent,
        sessions,
        selected: 0,
        session: None,
        transcript: Vec::new(),
        input: String::new(),
        focus: Focus::Input,
        running: None,
        tree: TreeSnapshot::default(),
        scroll: 0,
        reasoning: false,
        tick: 0,
    };
    let mut terminal = ratatui::init();
    crossterm::execute!(stdout(), EnableBracketedPaste)?;
    let result = app.run(&mut terminal, events).await;
    // Restoring is best-effort; the terminal is going away either way.
    let _ = crossterm::execute!(stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Input,
    Sessions,
}

#[derive(Clone, Debug)]
enum Item {
    Message { agent: String, message: Message },
    Note { text: String, error: bool },
}

struct App {
    harness: HarnessHandle,
    store: Arc<dyn ConversationStore>,
    agents: IndexMap<String, Arc<Patch>>,
    agent: String,
    sessions: Vec<Session>,
    /// Zero selects a new, unsaved session; `n` selects `sessions[n - 1]`.
    selected: usize,
    session: Option<SessionId>,
    transcript: Vec<Item>,
    input: String,
    focus: Focus,
    /// The Root Frame of the call in flight.
    running: Option<RecordId>,
    tree: TreeSnapshot,
    /// Lines scrolled back from the bottom of the transcript.
    scroll: usize,
    /// Whether reasoning is shown in full.
    reasoning: bool,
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
                        Ok(true) => break,
                        Ok(false) => {}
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

    /// Handles terminal input, returning whether to quit.
    async fn on_event(&mut self, event: Event, outcomes: &Outcomes) -> anyhow::Result<bool> {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key, outcomes).await,
            Event::Paste(text) if self.focus == Focus::Input => {
                self.input.push_str(&text);
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    async fn on_key(&mut self, key: KeyEvent, outcomes: &Outcomes) -> anyhow::Result<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'q') if ctrl => return Ok(true),
            KeyCode::Char('n') if ctrl => self.select(0).await?,
            KeyCode::Char('r') if ctrl => self.reasoning = !self.reasoning,
            KeyCode::Char('a') if ctrl => self.cycle_agent(),
            KeyCode::Esc => {
                if let Some(root) = self.running {
                    self.harness.cancel(root);
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Input => Focus::Sessions,
                    Focus::Sessions => Focus::Input,
                };
            }
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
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
                    KeyCode::Enter => self.send(outcomes).await?,
                    KeyCode::Backspace => {
                        self.input.pop();
                    }
                    KeyCode::Char(character) if !ctrl => self.input.push(character),
                    _ => {}
                },
            },
        }
        Ok(false)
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
        self.reload().await
    }

    async fn reload(&mut self) -> anyhow::Result<()> {
        self.transcript = match self.session {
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
        Ok(())
    }

    fn cycle_agent(&mut self) {
        if self.session.is_some() {
            self.note(
                "a session keeps its agent; ^N starts a new one".to_owned(),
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
        let text = self.input.trim().to_owned();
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
        self.input.clear();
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
