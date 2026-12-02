//! Rendering.

use std::collections::HashMap;

use ivcore::{RecordId, RecordState, RecordView};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::input::Wrapped;
use crate::{App, Areas, Focus, help};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Below this width, only the transcript and input are shown.
const NARROW: u16 = 100;
/// The input box grows to this many rows of text, then scrolls.
const INPUT_ROWS: usize = 8;

impl App {
    pub(crate) fn draw(&mut self, frame: &mut Frame) {
        self.areas = Areas::default();
        let wrapped = self.input.wrap(usize::from(frame.area().width));
        let rows = wrapped.rows.len().min(INPUT_ROWS);
        let content_rows = rows.max(1);
        let [main, input] = Layout::vertical([
            Constraint::Min(5),
            Constraint::Length(u16::try_from(content_rows + 1).unwrap_or(u16::MAX)),
        ])
        .areas(frame.area());
        if main.width < NARROW {
            // Stack the tree beneath the transcript, while there is one; the
            // sessions list takes the transcript's place while it has focus.
            let height = u16::try_from(self.tree.records.len()).unwrap_or(u16::MAX);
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
            let [sessions, divider1, transcript, divider2, tree] = Layout::horizontal([
                Constraint::Length(28),
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(1),
                Constraint::Length(38),
            ])
            .areas(main);
            self.draw_sessions(frame, sessions);
            self.draw_divider(frame, divider1, Focus::Sessions);
            self.draw_transcript(frame, transcript);
            self.draw_divider(frame, divider2, Focus::Input);
            self.draw_tree(frame, tree);
        }
        self.draw_input(frame, input, &wrapped);
        if let Some(scroll) = &mut self.help {
            help::draw(frame, scroll);
        }
    }

    fn border(&self, focus: Focus) -> Style {
        if self.focused && self.focus == focus {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().dark_gray()
        }
    }

    /// Draws a single vertical divider line between two panes. It lights up
    /// when the pane on its left has focus.
    fn draw_divider(&self, frame: &mut Frame, area: Rect, focus: Focus) {
        let block = Block::default()
            .borders(Borders::LEFT)
            .border_style(self.border(focus));
        frame.render_widget(block, area);
    }

    /// Draws the sessions list. Its viewport is `sessions_offset`, which the
    /// wheel moves apart from the selection.
    fn draw_sessions(&mut self, frame: &mut Frame, area: Rect) {
        self.areas.sessions = area;
        let height = usize::from(area.height).max(1);
        let rows = self.sessions.len() + 1;
        if std::mem::take(&mut self.reveal) {
            self.sessions_offset = self
                .sessions_offset
                .clamp((self.selected + 1).saturating_sub(height), self.selected);
        }
        self.sessions_offset = self.sessions_offset.min(rows.saturating_sub(height));

        let new = Line::from("+ new session").dark_gray();
        let lines = std::iter::once(new)
            .chain(self.sessions.iter().map(|session| {
                let mut spans = vec![Span::raw(session.title.replace(['\n', '\r'], " "))];
                if session.agent != self.default_agent {
                    spans.push(Span::raw(format!(" · {}", session.agent)).dark_gray());
                }
                Line::from(spans)
            }))
            .enumerate()
            .skip(self.sessions_offset)
            .take(height)
            .map(|(row, line)| {
                if row == self.selected {
                    line.reversed()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect) {
        self.areas.transcript = area;
        let inner = area;
        // Reserve a row for the "more below" indicator when scrolled back.
        let scroll_indicator = self.scroll > 0;
        let height = usize::from(inner.height).saturating_sub(usize::from(scroll_indicator)).max(1);
        self.page = height;

        let total = self.transcript.measure(inner.width, self.detail);
        // Scrolled back, keep the view still as lines arrive below it.
        let (width, seen) = self.seen;
        let mut scroll = self.scroll;
        if scroll > 0 && width == inner.width {
            scroll = scroll.saturating_add(total.saturating_sub(seen));
        }
        let bottom = total.saturating_sub(height);
        // Clamp, so scrolling forward responds immediately after overshooting.
        let scroll = scroll.min(bottom);
        let content = Rect::new(inner.x, inner.y, inner.width, u16::try_from(height).unwrap_or(u16::MAX));
        frame.render_widget(self.transcript.window(bottom - scroll, height), content);
        if scroll > 0 {
            let indicator = Rect::new(inner.x, inner.y + u16::try_from(height).unwrap_or(u16::MAX), inner.width, 1);
            frame.render_widget(
                Line::from(format!(" ↓ {scroll} more ")).right_aligned().yellow(),
                indicator,
            );
        }
        self.seen = (inner.width, total);
        self.scroll = scroll;
    }

    fn draw_tree(&mut self, frame: &mut Frame, area: Rect) {
        self.areas.tree = area;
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
        let height = usize::from(area.height);
        self.tree_scroll = self.tree_scroll.min(lines.len().saturating_sub(height));
        let scroll = u16::try_from(self.tree_scroll).unwrap_or(u16::MAX);
        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), area);
    }

    fn draw_input(&mut self, frame: &mut Frame, area: Rect, wrapped: &Wrapped) {
        self.areas.input = area;
        let (rule, content) = (
            Rect::new(area.x, area.y, area.width, 1),
            Rect::new(area.x, area.y + 1, area.width, area.height.saturating_sub(1)),
        );
        self.draw_rule(frame, rule);
        let cursor = if self.input.is_empty() {
            let hint = Line::from("F1 for keys").dark_gray();
            frame.render_widget(Paragraph::new(hint), content);
            Position::new(content.x, content.y)
        } else {
            // Scroll just far enough to show the cursor's row.
            let (column, row) = wrapped.cursor;
            let height = usize::from(content.height).max(1);
            let top = (row + 1).saturating_sub(height);
            let lines: Vec<Line> = wrapped.rows[top..]
                .iter()
                .take(height)
                .map(|row| Line::from(row.as_str()))
                .collect();
            frame.render_widget(Paragraph::new(lines), content);
            let x = u16::try_from(column).unwrap_or(u16::MAX);
            let y = u16::try_from(row - top).unwrap_or(u16::MAX);
            Position::new(content.x + x, content.y + y)
        };
        if self.focused && self.focus == Focus::Input {
            frame.set_cursor_position(cursor);
        }
    }

    /// The rule above the input carries the status: who the message goes
    /// to, then, on the right, the search, the call in flight, and the mouse,
    /// each only while it applies.
    fn draw_rule(&self, frame: &mut Frame, area: Rect) {
        let rule = self.border(Focus::Input);
        let mut right = Vec::new();
        if let Some(prompt) = self.input.search_prompt() {
            right.push(Span::raw(format!(" {prompt} ")).cyan());
        }
        if self.running.is_some() {
            let spinner = SPINNER[self.tick % SPINNER.len()];
            right.push(Span::raw(format!(" {spinner} running · Esc cancels ")).yellow());
        }
        if !self.mouse {
            right.push(Span::raw(" mouse off · F2 ").magenta());
        }
        if self.detail {
            right.push(Span::raw(" everything · Alt+R ").dark_gray());
        }
        let left = vec![
            Span::styled("─ ", rule),
            Span::raw(self.agent.as_str()).bold(),
            Span::raw(" "),
        ];
        let used: usize = left.iter().chain(&right).map(Span::width).sum();
        let fill = usize::from(area.width).saturating_sub(used + 1);
        let mut spans = left;
        spans.push(Span::styled("─".repeat(fill), rule));
        spans.extend(right);
        spans.push(Span::styled("─", rule));
        frame.render_widget(Line::from(spans), area);
    }
}
