//! Rendering.

use indexmap::IndexSet;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::input::Wrapped;
use crate::menu::Kind;
use crate::{App, Areas, SPINNER, help};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The prompt grows to this many rows of text, then scrolls.
const INPUT_ROWS: usize = 8;

impl App {
    /// From the top: the main pane, the statusline, the prompt, and the
    /// substatus line. Menus rise from the substatus over the main pane.
    pub(crate) fn draw(&mut self, frame: &mut Frame) {
        self.areas = Areas::default();
        let wrapped = self.input.wrap(usize::from(frame.area().width));
        let rows = wrapped.rows.len().clamp(1, INPUT_ROWS);
        let [main, status, prompt, substatus] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(u16::try_from(rows).unwrap_or(u16::MAX)),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.draw_transcript(frame, main);
        self.draw_status(frame, status);
        self.draw_prompt(frame, prompt, &wrapped);
        self.draw_substatus(frame, substatus);
        if let Some(kind) = self.menu.as_ref().map(|menu| menu.kind) {
            let rows = self.rows(kind);
            let anchor = match kind {
                Kind::Sessions => self.areas.sessions,
                Kind::Patches => self.areas.patches,
            };
            // Over the main pane and statusline, leaving the prompt in view.
            let bounds = Rect::new(main.x, main.y, main.width, main.height + status.height);
            if let Some(menu) = &mut self.menu {
                menu.draw(frame, &rows, anchor, bounds);
            }
        }
        if let Some(scroll) = &mut self.help {
            help::draw(frame, scroll, &self.triggers);
        }
    }

    fn rule(&self) -> Style {
        if self.focused && self.menu.is_none() {
            Style::new().fg(Color::Cyan)
        } else {
            Style::new().dark_gray()
        }
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect) {
        self.areas.transcript = area;
        let inner = area;
        // Reserve a row for the "more below" indicator when scrolled back.
        let scroll_indicator = self.scroll > 0;
        let height = usize::from(inner.height)
            .saturating_sub(usize::from(scroll_indicator))
            .max(1);
        self.page = height;

        let transcript = match self.watch.and_then(|root| self.live.get_mut(&root)) {
            Some(live) => &mut live.transcript,
            None => &mut self.transcript,
        };
        let total = transcript.measure(inner.width, self.detail);
        // Scrolled back, keep the view still as lines arrive below it.
        let (width, seen) = self.seen;
        let mut scroll = self.scroll;
        if scroll > 0 && width == inner.width {
            scroll = scroll.saturating_add(total.saturating_sub(seen));
        }
        let bottom = total.saturating_sub(height);
        // Clamp, so scrolling forward responds immediately after overshooting.
        let scroll = scroll.min(bottom);
        let content = Rect::new(
            inner.x,
            inner.y,
            inner.width,
            u16::try_from(height).unwrap_or(u16::MAX),
        );
        frame.render_widget(transcript.window(bottom - scroll, height), content);
        if scroll > 0 {
            let indicator = Rect::new(
                inner.x,
                inner.y + u16::try_from(height).unwrap_or(u16::MAX),
                inner.width,
                1,
            );
            frame.render_widget(
                Line::from(format!(" ↓ {scroll} more "))
                    .right_aligned()
                    .yellow(),
                indicator,
            );
        }
        self.seen = (inner.width, total);
        self.scroll = scroll;
    }

    fn draw_prompt(&mut self, frame: &mut Frame, area: Rect, wrapped: &Wrapped) {
        let cursor = if self.input.is_empty() {
            let hint = Line::from("F1 for keys").dark_gray();
            frame.render_widget(Paragraph::new(hint), area);
            Position::new(area.x, area.y)
        } else {
            // Scroll just far enough to show the cursor's row.
            let (column, row) = wrapped.cursor;
            let height = usize::from(area.height).max(1);
            let top = (row + 1).saturating_sub(height);
            let lines: Vec<Line> = wrapped.rows[top..]
                .iter()
                .take(height)
                .map(|row| Line::from(row.as_str()))
                .collect();
            frame.render_widget(Paragraph::new(lines), area);
            let x = u16::try_from(column).unwrap_or(u16::MAX);
            let y = u16::try_from(row - top).unwrap_or(u16::MAX);
            Position::new(area.x + x, area.y + y)
        };
        if self.focused && self.menu.is_none() {
            frame.set_cursor_position(cursor);
        }
    }

    /// The statusline: who the prompt goes to, or what the main pane is
    /// watching; then, on the right, the search, the call in flight and
    /// what it's doing, and the mouse, each only while it applies.
    fn draw_status(&self, frame: &mut Frame, area: Rect) {
        let rule = self.rule();
        let spinner = SPINNER[self.tick % SPINNER.len()];
        let mut left = vec![Span::styled("─ ", rule)];
        match self.watch {
            None => left.push(Span::raw(self.patch.as_str()).bold()),
            Some(root) => {
                let label = self.live.get(&root).map_or("", |live| live.label.as_str());
                left.push(Span::raw("watching ").dark_gray());
                left.push(Span::raw(label.to_owned()).bold());
                left.push(Span::raw(" · Esc returns").dark_gray());
            }
        }
        left.push(Span::raw(" "));
        let mut right = Vec::new();
        if let Some(prompt) = self.input.search_prompt() {
            right.push(Span::raw(format!(" {prompt} ")).cyan());
        }
        let watched = self.watch.or(self.running());
        if let Some(root) = watched {
            match self.activity(root) {
                Some(activity) => {
                    right.push(Span::raw(format!(" {spinner} {} ", activity.label)).yellow());
                }
                None if self.watch.is_some()
                    && !self.tree.records.iter().any(|record| record.id == root) =>
                {
                    right.push(Span::raw(" ✓ finished ").dark_gray());
                }
                None => {}
            }
        }
        if self.running().is_some() && self.watch.is_none() && !self.reconnecting {
            right.push(Span::raw("· Esc cancels ").yellow());
        }
        // Triggers' calls, e.g. dictation: what finishes and cancels them.
        let mut fired: IndexSet<usize> = IndexSet::new();
        for call in self.triggered.values().filter(|call| !call.finish) {
            fired.insert(call.index);
        }
        if let Some(&last) = fired.last() {
            let trigger = &self.triggers[last].trigger;
            let finish = trigger
                .keys
                .filter(|_| trigger.finish.is_some())
                .map(|keys| format!("{keys} finishes · "))
                .unwrap_or_default();
            let esc = if self.running().is_none() && self.watch.is_none() {
                "Esc cancels "
            } else {
                ""
            };
            let names: Vec<&str> = fired
                .iter()
                .map(|&index| self.triggers[index].trigger.name.as_str())
                .collect();
            right
                .push(Span::raw(format!(" {spinner} {} · {finish}{esc}", names.join(", "))).cyan());
        }
        if self.reconnecting {
            right.push(Span::raw(format!(" {spinner} reconnecting ")).red());
        }
        if !self.mouse {
            right.push(Span::raw(" mouse off · F2 ").magenta());
        }
        if self.detail {
            right.push(Span::raw(" everything · Alt+R ").dark_gray());
        }
        let used: usize = left.iter().chain(&right).map(Span::width).sum();
        let fill = usize::from(area.width).saturating_sub(used + 1);
        let mut spans = left;
        spans.push(Span::styled("─".repeat(fill), rule));
        spans.extend(right);
        spans.push(Span::styled("─", rule));
        frame.render_widget(Line::from(spans), area);
    }

    /// The substatus: on the left, the session, which opens the sessions
    /// menu; on the right, the running patches, which opens theirs.
    fn draw_substatus(&mut self, frame: &mut Frame, area: Rect) {
        let open = self.menu.as_ref().map(|menu| menu.kind);
        let segment = |text: String, kind: Kind| {
            let span = Span::raw(text);
            if open == Some(kind) {
                span.reversed()
            } else {
                span.dark_gray()
            }
        };
        let title = self
            .session
            .and_then(|id| self.sessions.iter().find(|listed| listed.session.id == id))
            .map_or_else(
                || "new session".to_owned(),
                |listed| {
                    listed
                        .session
                        .title
                        .replace(['\n', '\r'], " ")
                        .trim()
                        .to_owned()
                },
            );
        let max = usize::from(area.width / 2).saturating_sub(6);
        let title = truncate(&title, max);
        let sessions = segment(format!(" ≡ {title} ▴ "), Kind::Sessions);

        let count = self.roots().count();
        let glyph = if count > 0 {
            SPINNER[self.tick % SPINNER.len()]
        } else {
            "◇"
        };
        let label = match count {
            0 => "no patches running".to_owned(),
            1 => format!("{glyph} 1 patch running"),
            _ => format!("{glyph} {count} patches running"),
        };
        let patches = segment(format!(" {label} ▴ "), Kind::Patches);

        let (left, right) = (
            u16::try_from(sessions.width())
                .unwrap_or(u16::MAX)
                .min(area.width),
            u16::try_from(patches.width()).unwrap_or(u16::MAX),
        );
        let right = right.min(area.width.saturating_sub(left));
        self.areas.sessions = Rect::new(area.x, area.y, left, 1);
        self.areas.patches = Rect::new(area.right() - right, area.y, right, 1);
        frame.render_widget(Line::from(sessions), self.areas.sessions);
        frame.render_widget(Line::from(patches), self.areas.patches);
    }
}

/// Cuts `text` to `max` columns, marking the cut with an ellipsis.
fn truncate(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let width = c.width().unwrap_or(0);
        if used + width + 1 > max {
            break;
        }
        used += width;
        out.push(c);
    }
    out.push('…');
    out
}
