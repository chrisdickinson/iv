//! Key bindings as the user sees them, in the help overlay. `App::on_key`
//! and `Input::handle` implement them; keep [`BINDINGS`] in step with those.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::{Bound, Home};

/// Where a binding applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Anywhere,
    /// The message input has focus.
    Message,
    /// Also the message input: editing keys, emacs-style.
    Editing,
    /// A sessions or patches menu is open.
    Menu,
}

pub(crate) struct Binding {
    pub(crate) keys: &'static str,
    pub(crate) action: &'static str,
    pub(crate) scope: Scope,
}

const fn bind(keys: &'static str, action: &'static str, scope: Scope) -> Binding {
    Binding {
        keys,
        action,
        scope,
    }
}

use Scope::{Anywhere, Editing, Menu, Message};

/// Every binding, in the order they're listed.
pub(crate) const BINDINGS: &[Binding] = &[
    bind("Enter", "send", Message),
    bind("Alt+Enter", "new line", Message),
    bind("↑/↓ ^P/^N", "history", Message),
    bind("^R", "search history", Message),
    bind("^V", "attach the clipboard's image", Message),
    bind("Home/End", "scroll to top/bottom, if empty", Message),
    bind("?", "this help, if empty", Message),
    bind("type", "filter", Menu),
    bind("↑/↓ ^P/^N", "choose", Menu),
    bind("Enter/Click", "open, or watch a patch", Menu),
    bind("Esc", "close", Menu),
    bind("Tab/S-Tab", "sessions, patches, neither", Anywhere),
    bind("Alt+S", "sessions menu", Anywhere),
    bind("Alt+P", "patches menu: watch one", Anywhere),
    bind("Alt+N", "new session", Anywhere),
    bind("^O", "next patch", Anywhere),
    bind("Alt+R", "show everything", Anywhere),
    bind("PgUp/PgDn", "scroll", Anywhere),
    bind("F1", "help", Anywhere),
    bind("^C", "cancel, clear, or quit", Anywhere),
    bind("Esc", "stop watching, or cancel", Anywhere),
    bind("^Z", "suspend", Anywhere),
    bind("^L", "redraw", Anywhere),
    bind("^D/^Q", "quit (^D if empty)", Anywhere),
    bind("F2", "toggle mouse, to select text", Anywhere),
    bind("Wheel", "scroll transcript or menu", Anywhere),
    bind("Click", "substatus opens a menu", Anywhere),
    bind("←/→ ^B/^F", "move by char", Editing),
    bind("Alt+←/→ Alt+B/F", "move by word", Editing),
    bind("Home/End ^A/^E", "line start/end", Editing),
    bind("Alt+< Alt+>", "start/end of message", Editing),
    bind("↑/↓ ^P/^N", "move between lines", Editing),
    bind("Shift+Enter ^J", "new line, too", Editing),
    bind("Bksp/Del ^H/^D", "delete char", Editing),
    bind("Alt+Bksp", "delete word", Editing),
    bind("Alt+D", "delete next word", Editing),
    bind("^W", "delete to whitespace", Editing),
    bind("^K/^U", "cut to line end/start", Editing),
    bind("^Y", "paste what was cut", Editing),
    bind("^T", "swap chars", Editing),
    bind("Alt+U/L/C", "upper/lower/capitalize word", Editing),
    bind("^_ ^/", "undo", Editing),
    bind("^R ^G", "search again / give up", Editing),
];

/// Draws every binding in a box over the middle of the screen, in two
/// columns when they fit, scrolled by `scroll` (clamped) when they don't.
pub(crate) fn draw(frame: &mut Frame, scroll: &mut usize, triggers: &[Bound]) {
    let mut left = section_lines(&[(Anywhere, "anywhere"), (Menu, "menus")]);
    left.extend(trigger_lines(triggers, Home::Own, "the TUI's triggers"));
    left.extend(trigger_lines(
        triggers,
        Home::Server,
        "the harness's triggers",
    ));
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

/// The triggers `home` runs, as a section, if it has any.
fn trigger_lines(triggers: &[Bound], home: Home, title: &'static str) -> Vec<Line<'static>> {
    let rows: Vec<(String, String)> = triggers
        .iter()
        .filter(|bound| bound.home == home)
        .map(|Bound { trigger, .. }| {
            let keys = [
                trigger
                    .command
                    .as_ref()
                    .map(|command| format!("/{command}")),
                trigger.keys.map(|keys| keys.to_string()),
            ];
            let keys = keys.into_iter().flatten().collect::<Vec<_>>().join(" ");
            let name = match trigger.finish {
                _ if keys.is_empty() => format!("{} (the TUI's is used)", trigger.name),
                Some(_) => format!("{} (again to finish)", trigger.name),
                None => trigger.name.clone(),
            };
            (keys, name)
        })
        .collect();
    let Some(width) = rows.iter().map(|(keys, _)| keys.chars().count()).max() else {
        return Vec::new();
    };
    let mut lines = vec![Line::default(), Line::from(title).bold()];
    for (keys, name) in rows {
        lines.push(Line::from(vec![
            Span::raw(format!(" {keys:width$}  ")).cyan(),
            Span::raw(name),
        ]));
    }
    lines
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
