//! The transcript: its items, and their wrapped layout.

use ivllm::Message;
use ratatui::style::{Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};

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
    /// The width and reasoning setting `ends` was measured at.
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

    /// Measures the items not yet measured at `width` and `reasoning`, and
    /// returns the transcript's height in wrapped rows.
    pub(crate) fn measure(&mut self, width: u16, reasoning: bool) -> usize {
        if self.measured != (width, reasoning) {
            self.measured = (width, reasoning);
            self.ends.clear();
        }
        let mut end = self.ends.last().copied().unwrap_or(0);
        for item in &self.items[self.ends.len()..] {
            end += wrapped(item.lines(reasoning)).line_count(width);
            self.ends.push(end);
        }
        end
    }

    /// Returns the `height` rows starting `top` rows down, as the last
    /// `measure` wrapped them.
    pub(crate) fn window(&self, top: usize, height: usize) -> Paragraph<'_> {
        let (_, reasoning) = self.measured;
        let first = self.ends.partition_point(|&end| end <= top);
        let last = (self.ends.partition_point(|&end| end < top + height) + 1)
            .clamp(first, self.ends.len());
        let start = first.checked_sub(1).map_or(0, |item| self.ends[item]);
        let lines = self.items[first..last]
            .iter()
            .flat_map(|item| item.lines(reasoning))
            .collect::<Vec<_>>();
        wrapped(lines).scroll((u16::try_from(top - start).unwrap_or(u16::MAX), 0))
    }
}

fn wrapped<'a>(lines: Vec<Line<'a>>) -> Paragraph<'a> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

impl Item {
    /// Returns the item's lines, unwrapped, with the blank line that follows
    /// it. `reasoning` shows reasoning in full.
    fn lines(&self, reasoning: bool) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        match self {
            Item::Note { text, error } => {
                let style = if *error {
                    Style::new().red()
                } else {
                    Style::new().dark_gray()
                };
                lines.push(Line::styled(format!("· {text}"), style));
            }
            Item::Message { agent, message } => {
                message_lines(agent, message, reasoning, &mut lines);
            }
        }
        lines.push(Line::default());
        lines
    }
}

fn message_lines<'a>(
    agent: &'a str,
    message: &'a Message,
    full_reasoning: bool,
    lines: &mut Vec<Line<'a>>,
) {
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
            ..
        } => {
            lines.push(Line::from(agent).green().bold());
            if let Some(reasoning) = reasoning {
                if full_reasoning {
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

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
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
                            transcript
                                .items()
                                .iter()
                                .flat_map(|item| item.lines(reasoning))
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
