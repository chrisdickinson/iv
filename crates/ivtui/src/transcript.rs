//! The transcript: its items, and their wrapped layout.

use ivllm::Message;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Debug)]
pub(crate) enum Item {
    Message { agent: String, message: Message },
    Note { text: String, error: bool },
}

/// The transcript's items, with where each ends once wrapped. Heights are
/// kept between frames, so a frame wraps only the items it shows: wrapping a
/// long transcript on every frame made scrolling lag behind the wheel.
#[derive(Debug, Default)]
pub(crate) struct Transcript {
    items: Vec<Item>,
    /// The width and detail setting `ends` was measured at.
    measured: (u16, bool),
    /// The wrapped row each measured item ends at, counting from the top.
    /// Items past its length haven't been measured yet.
    ends: Vec<usize>,
}

impl Transcript {
    pub(crate) fn items(&self) -> &[Item] {
        &self.items
    }

    pub(crate) fn push(&mut self, item: Item) {
        self.items.push(item);
    }

    pub(crate) fn replace(&mut self, items: Vec<Item>) {
        self.items = items;
        self.ends.clear();
    }

    /// Measures the items not yet measured at `width` and `detail`, and
    /// returns the transcript's height in wrapped rows.
    pub(crate) fn measure(&mut self, width: u16, detail: bool) -> usize {
        if self.measured != (width, detail) {
            self.measured = (width, detail);
            self.ends.clear();
        }
        let mut end = self.ends.last().copied().unwrap_or(0);
        for index in self.ends.len()..self.items.len() {
            end += wrapped(self.lines(index)).line_count(width);
            self.ends.push(end);
        }
        end
    }

    /// Returns the `height` rows starting `top` rows down, as the last
    /// `measure` wrapped them.
    pub(crate) fn window(&self, top: usize, height: usize) -> Paragraph<'_> {
        let first = self.ends.partition_point(|&end| end <= top);
        let last = (self.ends.partition_point(|&end| end < top + height) + 1)
            .clamp(first, self.ends.len());
        let start = first.checked_sub(1).map_or(0, |item| self.ends[item]);
        let lines = (first..last)
            .flat_map(|index| self.lines(index))
            .collect::<Vec<_>>();
        wrapped(lines).scroll((u16::try_from(top - start).unwrap_or(u16::MAX), 0))
    }

    /// Item `index`'s lines at the measured width and detail. How an item
    /// is set off depends on the shown item before it.
    fn lines(&self, index: usize) -> Vec<Line<'_>> {
        let (width, detail) = self.measured;
        let before = self.items[..index]
            .iter()
            .rev()
            .find(|item| item.shown(detail));
        self.items[index].lines(before, usize::from(width), detail)
    }
}

fn wrapped<'a>(lines: Vec<Line<'a>>) -> Paragraph<'a> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

impl Item {
    /// Whether the item draws anything: the system prompt, the same in every
    /// session, shows only in detail.
    fn shown(&self, detail: bool) -> bool {
        detail
            || !matches!(
                self,
                Item::Message {
                    message: Message::System { .. },
                    ..
                }
            )
    }

    /// The agent an assistant's turn belongs to, so its tool results and
    /// later replies run on without a break.
    fn turn(&self) -> Option<&str> {
        match self {
            Item::Message {
                agent,
                message: Message::Assistant { .. } | Message::Tool { .. },
            } => Some(agent),
            _ => None,
        }
    }

    /// Returns the item's lines, unwrapped. A blank line sets off each turn;
    /// within one, `detail` shows reasoning, tool calls, and their results in
    /// full, and otherwise each takes at most a row of `width`.
    fn lines(&self, before: Option<&Item>, width: usize, detail: bool) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        if !self.shown(detail) {
            return lines;
        }
        let continues = self.turn().is_some_and(|agent| {
            before
                .and_then(Item::turn)
                .is_some_and(|before| before == agent)
        });
        if before.is_some() && !continues {
            lines.push(Line::default());
        }
        let row = |text: &str| -> String {
            if detail {
                text.to_owned()
            } else {
                fit(text, width)
            }
        };
        match self {
            Item::Note { text, error } => {
                let style = if *error {
                    Style::new().red()
                } else {
                    Style::new().dark_gray()
                };
                lines.push(Line::styled(format!("· {text}"), style));
            }
            Item::Message { agent, message } => match message {
                Message::System { content } => {
                    lines.extend(content.lines().map(|line| Line::from(line).dark_gray()));
                }
                Message::User { content, images } => {
                    let mut rows = content.lines();
                    lines.push(Line::from(vec![
                        Span::raw("› ").cyan().bold(),
                        Span::raw(rows.next().unwrap_or_default()),
                    ]));
                    lines.extend(rows.map(|row| Line::from(format!("  {row}"))));
                    if !images.is_empty() {
                        let attached = images
                            .iter()
                            .enumerate()
                            .map(|(index, image)| {
                                format!("[image #{}: {}]", index + 1, image.format())
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        lines.push(Line::from(format!("  {attached}")).dark_gray());
                    }
                }
                Message::Assistant {
                    content,
                    reasoning,
                    tool_calls,
                    ..
                } => {
                    // Another agent's turn, e.g. in a session that changed
                    // agents, is named.
                    if before
                        .and_then(Item::turn)
                        .is_some_and(|other| other != agent)
                    {
                        lines.push(Line::from(agent.as_str()).green().bold());
                    }
                    if let Some(reasoning) = reasoning {
                        let thought = |line: String| Line::from(line).dark_gray().italic();
                        if detail {
                            lines.extend(reasoning.lines().map(|line| thought(line.to_owned())));
                        } else {
                            lines.push(thought(row(&flatten(reasoning))));
                        }
                    }
                    lines.extend(content.lines().map(Line::from));
                    for call in tool_calls {
                        let text = format!("→ {} {}", call.name, call.arguments);
                        lines.push(Line::from(row(&text)).yellow());
                    }
                }
                Message::Tool {
                    name,
                    content,
                    error,
                    ..
                } => {
                    let style = if *error {
                        Style::new().red()
                    } else {
                        Style::new().dark_gray()
                    };
                    if detail {
                        lines.push(Line::styled(format!("← {name}"), style));
                        lines.extend(content.lines().map(|line| Line::styled(line, style)));
                    } else {
                        let text = format!("← {name} {}", flatten(content));
                        lines.push(Line::styled(row(&text), style));
                    }
                }
            },
        }
        lines
    }
}

/// Collapses runs of whitespace, newlines included, to single spaces.
fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cuts `text` to fit `width` terminal cells, ending in `…` if cut.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut used = 1;
    let mut out = String::new();
    for ch in text.chars() {
        used += ch.width().unwrap_or(0);
        if used > width {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    use super::*;

    fn message(message: Message) -> Item {
        Item::Message {
            agent: "assistant".to_owned(),
            message,
        }
    }

    fn sample() -> Vec<Item> {
        let prose = "The quick brown fox jumps over the lazy dog. ".repeat(6);
        vec![
            message(Message::system("You are terse.\nSecond line.")),
            message(Message::user(format!("{prose}\n\n{prose}"))),
            message(Message::Assistant {
                content: format!("{prose}\nshort\n{}", "x".repeat(90)),
                reasoning: Some(format!("{prose}\nmore thought")),
                tool_calls: Vec::new(),
                native: None,
            }),
            message(Message::Assistant {
                content: String::new(),
                reasoning: None,
                tool_calls: vec![ivllm::ToolCall {
                    id: "1".to_owned(),
                    name: "read_file".to_owned(),
                    arguments: serde_json::json!({"path": prose}),
                }],
                native: None,
            }),
            message(Message::Tool {
                call_id: "1".to_owned(),
                name: "read_file".to_owned(),
                content: format!("{prose}\n{prose}"),
                error: false,
            }),
            Item::Note {
                text: prose.clone(),
                error: true,
            },
            message(Message::user("")),
            message(Message::assistant("done")),
        ]
    }

    fn render(paragraph: Paragraph, area: Rect) -> Buffer {
        let mut buffer = Buffer::empty(area);
        paragraph.render(area, &mut buffer);
        buffer
    }

    /// A window draws what the whole transcript would, scrolled to the same
    /// row, at every row, width, and reasoning setting, including after items
    /// are added to a measured transcript.
    #[test]
    fn window_matches_whole_transcript() {
        let height = 5;
        for reasoning in [false, true] {
            for width in [7, 40, 200] {
                let mut transcript = Transcript::default();
                for item in sample() {
                    transcript.push(item);
                    let total = transcript.measure(width, reasoning);
                    let whole = || {
                        wrapped(
                            (0..transcript.items().len())
                                .flat_map(|index| transcript.lines(index))
                                .collect(),
                        )
                    };
                    assert_eq!(total, whole().line_count(width), "width {width}");
                    let area = Rect::new(0, 0, width, height);
                    for top in 0..=total {
                        let scroll = u16::try_from(top).unwrap();
                        assert_eq!(
                            render(transcript.window(top, usize::from(height)), area),
                            render(whole().scroll((scroll, 0)), area),
                            "width {width}, top {top}, reasoning {reasoning}",
                        );
                    }
                }
            }
        }
    }
}
