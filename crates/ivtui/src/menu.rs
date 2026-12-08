//! Pop-up menus that rise from the substatus line, like a taskbar's: one for
//! sessions, one for the patches running in the Activation Tree.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ivcore::RecordId;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Sessions,
    Patches,
}

impl Kind {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Kind::Sessions => " sessions ",
            Kind::Patches => " patches ",
        }
    }
}

/// What choosing a row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// Opens `sessions[n - 1]`, or a new session for zero.
    Session(usize),
    /// Watches a call's Root Frame in the main pane; `None` goes back to
    /// the session's transcript.
    Patch(Option<RecordId>),
}

pub(crate) struct Row {
    pub(crate) target: Target,
    pub(crate) left: Vec<Span<'static>>,
    /// Dim, right-aligned: e.g. an age.
    pub(crate) right: String,
    /// Kept whatever the filter says, e.g. "+ new session".
    pub(crate) pinned: bool,
}

impl Row {
    fn text(&self) -> String {
        self.left.iter().map(|span| span.content.as_ref()).collect()
    }
}

/// What a key did to the menu.
pub(crate) enum Outcome {
    Kept,
    Closed,
    Chose(Target),
}

pub(crate) struct Menu {
    pub(crate) kind: Kind,
    filter: String,
    /// Index into the filtered rows.
    selected: usize,
    /// The first filtered row shown.
    offset: usize,
    /// Where the last frame drew the menu, its rows, and the targets it
    /// drew there.
    pub(crate) rect: Rect,
    area: Rect,
    shown: Vec<Target>,
}

impl Menu {
    /// Opens a menu with `current` selected, when it's listed.
    pub(crate) fn new(kind: Kind, rows: &[Row], current: Target) -> Self {
        let selected = rows
            .iter()
            .position(|row| row.target == current)
            .unwrap_or(0);
        Self {
            kind,
            filter: String::new(),
            selected,
            offset: 0,
            rect: Rect::default(),
            area: Rect::default(),
            shown: Vec::new(),
        }
    }

    fn filtered<'r>(&self, rows: &'r [Row]) -> Vec<&'r Row> {
        let needle = self.filter.to_lowercase();
        rows.iter()
            .filter(|row| {
                if needle.is_empty() {
                    true
                } else {
                    !row.pinned && row.text().to_lowercase().contains(&needle)
                }
            })
            .collect()
    }

    /// Typing filters; arrows choose; Enter takes; Esc closes.
    pub(crate) fn handle(&mut self, key: KeyEvent, rows: &[Row], page: usize) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let count = self.filtered(rows).len();
        let last = count.saturating_sub(1);
        match key.code {
            KeyCode::Esc => return Outcome::Closed,
            KeyCode::Char('c' | 'g') if ctrl => return Outcome::Closed,
            KeyCode::Enter => {
                return match self.filtered(rows).get(self.selected) {
                    Some(row) => Outcome::Chose(row.target),
                    None => Outcome::Kept,
                };
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char('p') if ctrl => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(last),
            KeyCode::Char('n') if ctrl => self.selected = (self.selected + 1).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(page),
            KeyCode::PageDown => self.selected = (self.selected + page).min(last),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            KeyCode::Backspace => {
                self.filter.pop();
                self.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                self.filter.clear();
                self.selected = 0;
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.filter.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        Outcome::Kept
    }

    /// The wheel moves the selection.
    pub(crate) fn scroll(&mut self, down: bool, rows: &[Row]) {
        let last = self.filtered(rows).len().saturating_sub(1);
        self.selected = if down {
            (self.selected + 1).min(last)
        } else {
            self.selected.saturating_sub(1)
        };
    }

    /// The target of the row drawn at `at`.
    pub(crate) fn at(&self, at: Position) -> Option<Target> {
        if !self.area.contains(at) {
            return None;
        }
        self.shown.get(usize::from(at.y - self.area.y)).copied()
    }

    /// Draws the menu rising from `anchor`, the substatus segment that
    /// opens it, within `bounds`.
    pub(crate) fn draw(&mut self, frame: &mut Frame, rows: &[Row], anchor: Rect, bounds: Rect) {
        let rows = self.filtered(rows);
        self.selected = self.selected.min(rows.len().saturating_sub(1));
        let widest = rows
            .iter()
            .map(|row| {
                let right = if row.right.is_empty() {
                    0
                } else {
                    row.right.width() + 2
                };
                row.left.iter().map(Span::width).sum::<usize>() + right
            })
            .max()
            .unwrap_or(0);
        let width = u16::try_from(widest + 2)
            .unwrap_or(u16::MAX)
            .clamp(32, bounds.width.max(1));
        let height = u16::try_from(rows.len().max(1) + 2)
            .unwrap_or(u16::MAX)
            .min(bounds.height);
        let x = anchor.x.min(bounds.right().saturating_sub(width));
        let y = bounds.bottom().saturating_sub(height);
        let rect = Rect::new(x, y, width, height);
        let inner = Rect::new(
            x + 1,
            y + 1,
            width.saturating_sub(2),
            height.saturating_sub(2),
        );
        let visible = usize::from(inner.height).max(1);
        self.offset = self
            .offset
            .clamp((self.selected + 1).saturating_sub(visible), self.selected);

        let inner_width = usize::from(inner.width);
        let mut lines = Vec::new();
        self.shown.clear();
        for (index, row) in rows.iter().enumerate().skip(self.offset).take(visible) {
            let mut spans = row.left.clone();
            let used: usize = spans.iter().map(Span::width).sum();
            if !row.right.is_empty() {
                let pad = inner_width.saturating_sub(used + row.right.width());
                spans.push(Span::raw(" ".repeat(pad.max(1))));
                spans.push(Span::raw(row.right.clone()).dark_gray());
            }
            let line = Line::from(spans);
            lines.push(if index == self.selected {
                line.reversed()
            } else {
                line
            });
            self.shown.push(row.target);
        }
        if rows.is_empty() {
            lines.push(Line::from("nothing matches").dark_gray());
        }

        let hint = if self.filter.is_empty() {
            " type to filter ".to_owned()
        } else {
            format!(" /{} ", self.filter)
        };
        let block = Block::bordered()
            .title(self.kind.title())
            .title_bottom(Line::from(hint).right_aligned())
            .border_style(Style::new().cyan());
        frame.render_widget(Clear, rect);
        frame.render_widget(Paragraph::new(lines).block(block), rect);
        self.rect = rect;
        self.area = inner;
    }
}
