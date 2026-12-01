//! Key bindings as the user sees them: the status bar's hints and the help
//! overlay both come from [`BINDINGS`]. `App::on_key` and `Input::handle`
//! implement them; keep the table in step with those.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::Focus;

/// Where a binding applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Anywhere,
    /// The message input has focus.
    Message,
    /// Also the message input, but editing keys are too many to hint.
    Editing,
    /// The sessions list has focus.
    Sessions,
}

pub(crate) struct Binding {
    pub(crate) keys: &'static str,
    pub(crate) action: &'static str,
    pub(crate) scope: Scope,
    /// Whether the status bar hints it.
    pub(crate) hint: bool,
}

const fn bind(keys: &'static str, action: &'static str, scope: Scope, hint: bool) -> Binding {
    Binding {
        keys,
        action,
        scope,
        hint,
    }
}

use Scope::{Anywhere, Editing, Message, Sessions};

/// Every binding, in the order they're hinted and listed.
pub(crate) const BINDINGS: &[Binding] = &[
    bind("Enter", "send", Message, true),
    bind("Alt+Enter", "new line", Message, true),
    bind("↑/↓", "history", Message, true),
    bind("Home/End", "scroll to top/bottom, if empty", Message, false),
    bind("?", "this help, if empty", Message, false),
    bind("↑/↓", "choose a session", Sessions, true),
    bind("Enter/Esc", "back to the message", Sessions, true),
    bind("Tab", "switch focus", Anywhere, true),
    bind("^N", "new session", Anywhere, true),
    bind("^O", "next agent", Anywhere, true),
    bind("^R", "show reasoning", Anywhere, true),
    bind("PgUp/PgDn", "scroll", Anywhere, true),
    bind("F1", "help", Anywhere, true),
    bind("^C", "cancel, clear, or quit", Anywhere, true),
    bind("Esc", "cancel the call", Anywhere, false),
    bind("^Z", "suspend", Anywhere, false),
    bind("^L", "redraw", Anywhere, false),
    bind("^D/^Q", "quit (^D if empty)", Anywhere, false),
    bind("F2", "toggle mouse, to select text", Anywhere, false),
    bind("Wheel", "scroll the pane under it", Anywhere, false),
    bind("Click", "open session / focus input", Anywhere, false),
    bind("←/→ ^B/^F", "move by char", Editing, false),
    bind("Alt+←/→ Alt+B/F", "move by word", Editing, false),
    bind("Home/End ^A/^E", "line start/end", Editing, false),
    bind("↑/↓", "move between lines", Editing, false),
    bind("Shift+Enter ^J", "new line, too", Editing, false),
    bind("Bksp/Del ^H/^D", "delete char", Editing, false),
    bind("Alt+Bksp", "delete word", Editing, false),
    bind("Alt+D", "delete next word", Editing, false),
    bind("^W", "delete to whitespace", Editing, false),
    bind("^K/^U", "cut to line end/start", Editing, false),
    bind("^Y", "paste what was cut", Editing, false),
];

/// The status bar's hints for `focus`, most specific first.
pub(crate) fn hints(focus: Focus) -> impl Iterator<Item = &'static Binding> {
    let local = match focus {
        Focus::Input => Message,
        Focus::Sessions => Sessions,
    };
    let hinted = |scope| {
        BINDINGS
            .iter()
            .filter(move |binding| binding.hint && binding.scope == scope)
    };
    hinted(local).chain(hinted(Anywhere))
}

/// Draws every binding in a box over the middle of the screen, in two
/// columns when they fit, scrolled by `scroll` (clamped) when they don't.
pub(crate) fn draw(frame: &mut Frame, scroll: &mut usize) {
    let left = section_lines(&[(Anywhere, "anywhere"), (Sessions, "sessions")]);
    let right = section_lines(&[(Message, "message"), (Editing, "editing")]);
    let widest = |lines: &[Line]| lines.iter().map(Line::width).max().unwrap_or(0);
    let (left_width, right_width) = (widest(&left), widest(&right));
    let area = frame.area();
    let gap = 4;
    let lines: Vec<Line> = if left_width + gap + right_width + 2 <= usize::from(area.width) {
        let rows = left.len().max(right.len());
        let mut left = left.into_iter();
        let mut right = right.into_iter();
        (0..rows)
            .map(|_| {
                let mut line = left.next().unwrap_or_default();
                let pad = left_width + gap - line.width();
                line.spans.push(Span::raw(" ".repeat(pad)));
                line.spans.extend(right.next().unwrap_or_default().spans);
                line
            })
            .collect()
    } else {
        left.into_iter()
            .chain([Line::default()])
            .chain(right)
            .collect()
    };

    let width = u16::try_from(widest(&lines) + 2)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let height = u16::try_from(lines.len() + 2)
        .unwrap_or(u16::MAX)
        .min(area.height);
    let hidden = (lines.len() + 2).saturating_sub(usize::from(height));
    *scroll = (*scroll).min(hidden);
    let closes = if hidden > 0 {
        " ↑/↓ scroll · other keys close "
    } else {
        " any key closes "
    };
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let block = Block::bordered()
        .title(" keys ")
        .title_bottom(Line::from(closes).right_aligned())
        .border_style(Style::new().cyan());
    let offset = u16::try_from(*scroll).unwrap_or(u16::MAX);
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block).scroll((offset, 0)), rect);
}

/// Each section's title, then its bindings, keys aligned.
fn section_lines(sections: &[(Scope, &'static str)]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (scope, title) in sections {
        let bindings: Vec<_> = BINDINGS
            .iter()
            .filter(|binding| binding.scope == *scope)
            .collect();
        let keys = bindings
            .iter()
            .map(|binding| binding.keys.chars().count())
            .max()
            .unwrap_or(0);
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(*title).bold());
        for binding in bindings {
            lines.push(Line::from(vec![
                Span::raw(format!(" {:keys$}  ", binding.keys)).cyan(),
                Span::raw(binding.action),
            ]));
        }
    }
    lines
}
