//! Rendering.

use std::collections::HashMap;

use ivcore::{RecordId, RecordState, RecordView};
use ivllm::Message;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};

use crate::{App, Focus, Item};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Below this width, only the transcript and input are shown.
const NARROW: u16 = 100;

impl App {
    pub(crate) fn draw(&mut self, frame: &mut Frame) {
        let [main, input, status] = Layout::vertical([
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        if main.width < NARROW {
            // Stack the tree beneath the transcript; the sessions list takes
            // the transcript's place while it has focus.
            let height = u16::try_from(self.tree.records.len().max(1) + 2).unwrap_or(u16::MAX);
            let [top, tree] = Layout::vertical([
                Constraint::Fill(1),
                Constraint::Length(height.min(main.height / 3)),
            ])
            .areas(main);
            match self.focus {
                Focus::Sessions => self.draw_sessions(frame, top),
                Focus::Input => self.draw_transcript(frame, top),
            }
            self.draw_tree(frame, tree);
        } else {
            let [sessions, transcript, tree] = Layout::horizontal([
                Constraint::Length(28),
                Constraint::Fill(1),
                Constraint::Length(38),
            ])
            .areas(main);
            self.draw_sessions(frame, sessions);
            self.draw_transcript(frame, transcript);
            self.draw_tree(frame, tree);
        }
        self.draw_input(frame, input);
        self.draw_status(frame, status);
    }

    fn border(&self, focus: Focus) -> Style {
        if self.focus == focus {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().dark_gray()
        }
    }

    fn draw_sessions(&self, frame: &mut Frame, area: Rect) {
        let items = std::iter::once(ListItem::new(Line::from("+ new session").italic())).chain(
            self.sessions.iter().map(|session| {
                ListItem::new(Line::from(vec![
                    Span::raw(session.title.as_str()),
                    Span::raw(format!(" · {}", session.agent)).dark_gray(),
                ]))
            }),
        );
        let list = List::new(items)
            .block(
                Block::bordered()
                    .title(" sessions ")
                    .border_style(self.border(Focus::Sessions)),
            )
            .highlight_style(Style::new().reversed());
        let mut state = ListState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect) {
        let title = match self.session {
            Some(_) => format!(" {} ", self.agent),
            None => format!(" {} · new session ", self.agent),
        };
        let block = Block::bordered()
            .title(title)
            .border_style(Style::new().dark_gray());
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let paragraph = Paragraph::new(self.transcript_lines()).wrap(Wrap { trim: false });
        let total = paragraph.line_count(inner.width);
        let bottom = total.saturating_sub(usize::from(inner.height));
        let scroll = self.scroll.min(bottom);
        let offset = u16::try_from(bottom - scroll).unwrap_or(u16::MAX);
        frame.render_widget(paragraph.scroll((offset, 0)), inner);
        // Clamp, so scrolling forward responds immediately after overshooting.
        self.scroll = scroll;
    }

    fn transcript_lines(&self) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        for item in &self.transcript {
            match item {
                Item::Note { text, error } => {
                    let style = if *error {
                        Style::new().red()
                    } else {
                        Style::new().dark_gray()
                    };
                    lines.push(Line::styled(format!("· {text}"), style));
                }
                Item::Message { agent, message } => self.message_lines(agent, message, &mut lines),
            }
            lines.push(Line::default());
        }
        lines
    }

    fn message_lines<'a>(&self, agent: &'a str, message: &'a Message, lines: &mut Vec<Line<'a>>) {
        match message {
            Message::System { content } => {
                let first = content.lines().next().unwrap_or_default();
                lines.push(
                    Line::from(format!(
                        "system: {} ({} chars)",
                        truncate(first, 60),
                        content.len()
                    ))
                    .dark_gray(),
                );
            }
            Message::User { content } => {
                lines.push(Line::from("you").cyan().bold());
                lines.extend(content.lines().map(Line::from));
            }
            Message::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                lines.push(Line::from(agent).green().bold());
                if let Some(reasoning) = reasoning {
                    if self.reasoning {
                        lines.extend(
                            reasoning
                                .lines()
                                .map(|line| Line::from(line).dark_gray().italic()),
                        );
                    } else {
                        let preview = reasoning.split_whitespace().collect::<Vec<_>>().join(" ");
                        lines.push(
                            Line::from(format!("thinking: {}", truncate(&preview, 100)))
                                .dark_gray()
                                .italic(),
                        );
                    }
                }
                lines.extend(content.lines().map(Line::from));
                for call in tool_calls {
                    let arguments = truncate(&call.arguments.to_string(), 200);
                    lines.push(Line::from(format!("→ {}({arguments})", call.name)).yellow());
                }
            }
            Message::Tool {
                name,
                content,
                error,
                ..
            } => {
                let flat = content.split_whitespace().collect::<Vec<_>>().join(" ");
                let line = Line::from(format!("← {name}: {}", truncate(&flat, 300)));
                lines.push(if *error { line.red() } else { line.dark_gray() });
            }
        }
    }

    fn draw_tree(&self, frame: &mut Frame, area: Rect) {
        let mut children: HashMap<Option<RecordId>, Vec<&RecordView>> = HashMap::new();
        for record in &self.tree.records {
            children.entry(record.parent).or_default().push(record);
        }
        let mut lines = Vec::new();
        let mut stack: Vec<(&RecordView, usize)> = children
            .get(&None)
            .into_iter()
            .flatten()
            .rev()
            .map(|record| (*record, 0))
            .collect();
        while let Some((record, depth)) = stack.pop() {
            let glyph = match (record.kind, record.state) {
                ("root", _) => "●",
                (_, RecordState::Suspended) => "◇",
                (_, RecordState::Parked) => "‖",
                (_, RecordState::Running) => SPINNER[self.tick % SPINNER.len()],
            };
            let style = match record.state {
                RecordState::Running => Style::new().yellow(),
                _ => Style::new(),
            };
            lines.push(Line::from(vec![
                Span::raw("  ".repeat(depth)),
                Span::styled(format!("{glyph} "), style),
                Span::raw(record.label.as_str()),
            ]));
            if let Some(kids) = children.get(&Some(record.id)) {
                stack.extend(kids.iter().rev().map(|kid| (*kid, depth + 1)));
            }
        }
        if lines.is_empty() {
            lines.push(Line::from("idle").dark_gray());
        }
        let block = Block::bordered()
            .title(" activation tree ")
            .border_style(Style::new().dark_gray());
        frame.render_widget(Paragraph::new(lines).block(block), area);
    }

    fn draw_input(&self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered()
            .title(format!(" message → {} ", self.agent))
            .border_style(self.border(Focus::Input));
        let inner = block.inner(area);
        // Show the tail of long input, so the cursor stays visible.
        let flat = self.input.replace('\n', "⏎");
        let mut visible = flat.as_str();
        while Line::from(visible).width() >= usize::from(inner.width.max(1)) {
            let mut chars = visible.chars();
            chars.next();
            visible = chars.as_str();
        }
        let width = u16::try_from(Line::from(visible).width()).unwrap_or(inner.width);
        frame.render_widget(Paragraph::new(visible).block(block), area);
        if self.focus == Focus::Input {
            frame.set_cursor_position(Position::new(inner.x + width, inner.y));
        }
    }

    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let state = match self.running {
            Some(_) => Span::raw(format!(
                " {} running · Esc cancels ",
                SPINNER[self.tick % SPINNER.len()]
            ))
            .yellow(),
            None => Span::raw(" ready ").green(),
        };
        let keys = Span::raw(
            "Enter send · Tab focus · ^N new · ^A agent · ^R reasoning · PgUp/PgDn scroll · ^C quit",
        )
        .dark_gray();
        frame.render_widget(Line::from(vec![state, keys]), area);
    }
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}
