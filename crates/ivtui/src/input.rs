//! The message editor: emacs/readline-style editing of multi-line text,
//! with history, incremental history search, and undo.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

/// Editable text with a cursor, a kill buffer, and history.
#[derive(Debug, Default)]
pub(crate) struct Input {
    text: String,
    /// A byte offset into `text`, always on a char boundary.
    cursor: usize,
    /// The most recently killed text, for Ctrl+Y.
    kill: String,
    /// Earlier messages, oldest first.
    history: Vec<String>,
    /// The history entry shown, while browsing history.
    browsing: Option<usize>,
    /// What was typed before browsing began, restored by browsing past the
    /// newest entry.
    draft: String,
    /// The column Up/Down aim for, kept through a run of them so passing a
    /// short line doesn't lose it.
    goal: Option<usize>,
    /// The incremental history search under way, after Ctrl+R.
    search: Option<Search>,
    /// Text and cursor before each edit, newest last, for Ctrl+_.
    undo: Vec<(String, usize)>,
    /// Whether the last edit was typing, so undo takes back a run of typed
    /// chars at once.
    typing: bool,
}

/// How many edits undo remembers.
const UNDO_LIMIT: usize = 200;

#[derive(Debug)]
struct Search {
    query: String,
    /// The history entry matched, if any.
    found: Option<usize>,
    /// Whether the query matches nothing at or before `found`.
    failed: bool,
    /// The text and cursor before the search, restored if it's abandoned.
    saved: (String, usize),
}

/// The input wrapped to a width.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Wrapped {
    pub(crate) rows: Vec<String>,
    /// The cursor's column and row.
    pub(crate) cursor: (usize, usize),
}

impl Input {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Clears the input; undo brings it back.
    pub(crate) fn clear(&mut self) {
        self.remember();
        self.text.clear();
        self.cursor = 0;
        self.browsing = None;
    }

    /// Clears the input, recording `sent` in history.
    pub(crate) fn submit(&mut self, sent: String) {
        if self.history.last() != Some(&sent) {
            self.history.push(sent);
        }
        self.clear();
        self.undo.clear();
    }

    /// Inserts pasted text at the cursor, as one edit.
    pub(crate) fn paste(&mut self, text: &str) {
        self.remember();
        self.insert_str(text);
    }

    /// While searching history, the prompt to show in place of hints.
    pub(crate) fn search_prompt(&self) -> Option<String> {
        self.search.as_ref().map(|search| {
            let failed = if search.failed { "failed " } else { "" };
            format!("{failed}reverse-i-search: {}", search.query)
        })
    }

    pub(crate) fn searching(&self) -> bool {
        self.search.is_some()
    }

    /// Replaces the history, e.g. with a session's earlier messages.
    pub(crate) fn set_history(&mut self, history: Vec<String>) {
        self.history = history;
        self.browsing = None;
    }

    /// Inserts text at the cursor, normalizing line endings to `\n`.
    pub(crate) fn insert_str(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.browsing = None;
    }

    /// Applies an editing key, returning whether it was one.
    pub(crate) fn handle(&mut self, key: KeyEvent) -> bool {
        if self.search.is_some()
            && let Some(handled) = self.search_key(key)
        {
            return handled;
        }
        let before = (self.text.clone(), self.cursor);
        let modified = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let typed = matches!(key.code, KeyCode::Char(_)) && !modified;
        let undoing = matches!(key.code, KeyCode::Char('_' | '/' | '7'))
            && key.modifiers.contains(KeyModifiers::CONTROL);
        if !self.edit(key) {
            return false;
        }
        if undoing {
            self.typing = false;
        } else if self.text != before.0 {
            if !(typed && self.typing) {
                self.undo.push(before);
                if self.undo.len() > UNDO_LIMIT {
                    self.undo.remove(0);
                }
            }
            self.typing = typed;
        }
        true
    }

    fn edit(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        // Any key but Up/Down ends browsing and the goal column; they put
        // them back.
        let browsing = self.browsing.take();
        let goal = self.goal.take();
        let at = self.cursor;
        match key.code {
            KeyCode::Up if !ctrl && !alt => self.up(browsing, goal),
            KeyCode::Char('p') if ctrl => self.up(browsing, goal),
            KeyCode::Down if !ctrl && !alt => self.down(browsing, goal),
            KeyCode::Char('n') if ctrl => self.down(browsing, goal),
            // Ctrl+_ and Ctrl+/ arrive as Ctrl+7 from most terminals.
            KeyCode::Char('_' | '/' | '7') if ctrl => self.undo(),
            KeyCode::Char('r') if ctrl => self.start_search(),
            KeyCode::Char(ch) if !ctrl && !alt => self.insert_str(ch.encode_utf8(&mut [0; 4])),
            KeyCode::Enter if alt || shift => self.insert_str("\n"),
            KeyCode::Char('j') if ctrl => self.insert_str("\n"),
            KeyCode::Left if ctrl || alt => self.cursor = self.word_start(),
            KeyCode::Char('b') if alt => self.cursor = self.word_start(),
            KeyCode::Right if ctrl || alt => self.cursor = self.word_end(),
            KeyCode::Char('f') if alt => self.cursor = self.word_end(),
            KeyCode::Char('<') if alt => self.cursor = 0,
            KeyCode::Char('>') if alt => self.cursor = self.text.len(),
            KeyCode::Left => self.cursor = self.prev(at),
            KeyCode::Char('b') if ctrl => self.cursor = self.prev(at),
            KeyCode::Right => self.cursor = self.next(at),
            KeyCode::Char('f') if ctrl => self.cursor = self.next(at),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Backspace if ctrl || alt => self.cut(self.word_start(), at),
            KeyCode::Backspace => self.delete(self.prev(at), at),
            KeyCode::Char('h') if ctrl => self.delete(self.prev(at), at),
            KeyCode::Delete if ctrl || alt => self.cut(at, self.word_end()),
            KeyCode::Char('d') if alt => self.cut(at, self.word_end()),
            KeyCode::Delete => self.delete(at, self.next(at)),
            KeyCode::Char('d') if ctrl => self.delete(at, self.next(at)),
            KeyCode::Char('w') if ctrl => self.cut(self.space_start(), at),
            KeyCode::Char('k') if ctrl => {
                // At the end of a line, joins the next one.
                let end = self.line_end();
                self.cut(at, if end == at { self.next(at) } else { end });
            }
            KeyCode::Char('u') if ctrl => {
                // At the start of a line, joins the previous one.
                let start = self.line_start();
                self.cut(if start == at { self.prev(at) } else { start }, at);
            }
            KeyCode::Char('y') if ctrl => self.insert_str(&self.kill.clone()),
            KeyCode::Char('t') if ctrl => self.transpose(),
            KeyCode::Char('u') if alt => self.recase(|word| word.to_uppercase()),
            KeyCode::Char('l') if alt => self.recase(|word| word.to_lowercase()),
            KeyCode::Char('c') if alt => self.recase(|word| {
                let mut chars = word.chars();
                chars.next().map_or_else(String::new, |first| {
                    first
                        .to_uppercase()
                        .chain(chars.flat_map(char::to_lowercase))
                        .collect()
                })
            }),
            _ => {
                self.browsing = browsing;
                self.goal = goal;
                return false;
            }
        }
        true
    }

    // MARK: Search

    fn start_search(&mut self) {
        self.search = Some(Search {
            query: String::new(),
            found: None,
            failed: false,
            saved: (self.text.clone(), self.cursor),
        });
    }

    /// Handles a key while searching: `Some(handled)` if the search took it,
    /// or `None` if the key ended the search and should then be applied as
    /// usual.
    fn search_key(&mut self, key: KeyEvent) -> Option<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let search = self.search.as_mut()?;
        match key.code {
            KeyCode::Char(ch) if !ctrl && !alt => {
                search.query.push(ch);
                let from = search.found.map_or(self.history.len(), |found| found + 1);
                self.find(from);
            }
            KeyCode::Backspace => {
                search.query.pop();
                self.find(self.history.len());
            }
            KeyCode::Char('r') if ctrl => {
                let from = search.found.unwrap_or(self.history.len());
                self.find(from);
            }
            KeyCode::Char('g' | 'c') if ctrl => {
                let (text, cursor) = self.search.take()?.saved;
                self.text = text;
                self.cursor = cursor;
            }
            KeyCode::Esc => {
                let (text, cursor) = self.search.take()?.saved;
                self.text = text;
                self.cursor = cursor;
            }
            KeyCode::Enter => self.search = None,
            _ => {
                self.search = None;
                return None;
            }
        }
        Some(true)
    }

    /// Shows the newest history entry before `from` containing the query.
    fn find(&mut self, from: usize) {
        let Some(search) = &mut self.search else {
            return;
        };
        let query = search.query.as_str();
        if query.is_empty() {
            search.found = None;
            search.failed = false;
            (self.text, self.cursor) = search.saved.clone();
            return;
        }
        let hit = self.history[..from.min(self.history.len())]
            .iter()
            .rposition(|entry| entry.contains(query));
        search.failed = hit.is_none();
        let Some(hit) = hit else {
            return;
        };
        search.found = Some(hit);
        self.text = self.history[hit].clone();
        self.cursor = self.text.find(query).unwrap_or(self.text.len());
    }

    // MARK: Undo and transforms

    fn remember(&mut self) {
        if self.undo.last().is_none_or(|(text, _)| *text != self.text) {
            self.undo.push((self.text.clone(), self.cursor));
        }
        self.typing = false;
    }

    fn undo(&mut self) {
        if let Some((text, cursor)) = self.undo.pop() {
            self.text = text;
            self.cursor = cursor;
        }
    }

    /// Swaps the chars either side of the cursor, or the two before it at a
    /// line's end, and moves past them.
    fn transpose(&mut self) {
        let at = self.cursor;
        let end = if at == self.line_end() {
            at
        } else {
            self.next(at)
        };
        let mid = self.prev(end);
        let start = self.prev(mid);
        if start == mid || start < self.line_start() {
            return;
        }
        let swapped = format!("{}{}", &self.text[mid..end], &self.text[start..mid]);
        self.text.replace_range(start..end, &swapped);
        self.cursor = end;
    }

    /// Rewrites the text from the cursor to the end of the next word.
    fn recase(&mut self, change: impl Fn(&str) -> String) {
        let (start, end) = (self.cursor, self.word_end());
        let word_start = self.forward_while(start, |ch| !is_word(ch));
        let changed = change(&self.text[word_start..end]);
        self.text.replace_range(word_start..end, &changed);
        self.cursor = word_start + changed.len();
    }

    /// Wraps the text into rows of at most `width` columns, breaking anywhere.
    /// Tabs show as one space and other control chars as nothing.
    pub(crate) fn wrap(&self, width: usize) -> Wrapped {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut row = String::new();
        let mut column = 0;
        let mut cursor = None;
        for (index, ch) in self.text.char_indices() {
            let cells = match ch {
                '\t' => 1,
                ch if ch.is_control() => 0,
                ch => ch.width().unwrap_or(0),
            };
            if column + cells > width && column > 0 {
                rows.push(std::mem::take(&mut row));
                column = 0;
            }
            if index == self.cursor {
                cursor = Some((column, rows.len()));
            }
            match ch {
                '\n' => {
                    rows.push(std::mem::take(&mut row));
                    column = 0;
                }
                '\t' => row.push(' '),
                ch if ch.is_control() => {}
                ch => row.push(ch),
            }
            column += cells;
        }
        let cursor = match cursor {
            Some(cursor) => cursor,
            // At the end of a full row, the cursor starts a new one.
            None if column >= width => {
                rows.push(std::mem::take(&mut row));
                (0, rows.len())
            }
            None => (column, rows.len()),
        };
        rows.push(row);
        Wrapped { rows, cursor }
    }

    // MARK: Positions

    fn prev(&self, at: usize) -> usize {
        self.text[..at]
            .chars()
            .next_back()
            .map_or(at, |ch| at - ch.len_utf8())
    }

    fn next(&self, at: usize) -> usize {
        self.text[at..]
            .chars()
            .next()
            .map_or(at, |ch| at + ch.len_utf8())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |index| self.cursor + index)
    }

    /// Moves back from `at` over chars that pass `test`.
    fn back_while(&self, mut at: usize, test: impl Fn(char) -> bool) -> usize {
        for (index, ch) in self.text[..at].char_indices().rev() {
            if !test(ch) {
                break;
            }
            at = index;
        }
        at
    }

    /// Moves forward from `at` over chars that pass `test`.
    fn forward_while(&self, mut at: usize, test: impl Fn(char) -> bool) -> usize {
        for ch in self.text[at..].chars() {
            if !test(ch) {
                break;
            }
            at += ch.len_utf8();
        }
        at
    }

    fn word_start(&self) -> usize {
        self.back_while(self.back_while(self.cursor, |ch| !is_word(ch)), is_word)
    }

    fn word_end(&self) -> usize {
        self.forward_while(self.forward_while(self.cursor, |ch| !is_word(ch)), is_word)
    }

    /// Where Ctrl+W deletes back to: across whitespace, then non-whitespace.
    fn space_start(&self) -> usize {
        self.back_while(self.back_while(self.cursor, char::is_whitespace), |ch| {
            !ch.is_whitespace()
        })
    }

    /// The byte offset `column` chars into the line `start..end`, clamped to
    /// its end.
    fn column_in(&self, start: usize, end: usize, column: usize) -> usize {
        self.text[start..end]
            .char_indices()
            .nth(column)
            .map_or(end, |(index, _)| start + index)
    }

    // MARK: Edits

    fn delete(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.cursor = start;
    }

    /// Deletes `start..end` into the kill buffer.
    fn cut(&mut self, start: usize, end: usize) {
        if start < end {
            self.kill = self.text[start..end].to_owned();
            self.delete(start, end);
        }
    }

    /// The cursor's column in chars, or the goal column during a run of
    /// vertical moves; it becomes the goal.
    fn aim(&mut self, goal: Option<usize>) -> usize {
        let column =
            goal.unwrap_or_else(|| self.text[self.line_start()..self.cursor].chars().count());
        self.goal = Some(column);
        column
    }

    /// Moves up a line, or to older history from the first line.
    fn up(&mut self, browsing: Option<usize>, goal: Option<usize>) {
        let start = self.line_start();
        if start == 0 {
            self.recall_older(browsing);
            return;
        }
        self.browsing = browsing;
        let column = self.aim(goal);
        let above = self.text[..start - 1]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        self.cursor = self.column_in(above, start - 1, column);
    }

    /// Moves down a line, or to newer history from the last line.
    fn down(&mut self, browsing: Option<usize>, goal: Option<usize>) {
        let end = self.line_end();
        if end == self.text.len() {
            self.recall_newer(browsing);
            return;
        }
        self.browsing = browsing;
        let column = self.aim(goal);
        let below = end + 1;
        let below_end = self.text[below..]
            .find('\n')
            .map_or(self.text.len(), |index| below + index);
        self.cursor = self.column_in(below, below_end, column);
    }

    fn recall_older(&mut self, browsing: Option<usize>) {
        let shown = browsing.unwrap_or(self.history.len());
        let Some(older) = shown.checked_sub(1) else {
            self.browsing = browsing;
            return;
        };
        if browsing.is_none() {
            self.draft = std::mem::take(&mut self.text);
        }
        self.show(self.history[older].clone());
        self.browsing = Some(older);
    }

    fn recall_newer(&mut self, browsing: Option<usize>) {
        match browsing {
            None => {}
            Some(shown) if shown + 1 < self.history.len() => {
                self.show(self.history[shown + 1].clone());
                self.browsing = Some(shown + 1);
            }
            Some(_) => {
                let draft = std::mem::take(&mut self.draft);
                self.show(draft);
            }
        }
    }

    fn show(&mut self, text: String) {
        self.text = text;
        self.cursor = self.text.len();
    }
}

fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an input from `text`, with `|` marking the cursor.
    fn input(text: &str) -> Input {
        let cursor = text.find('|').expect("text marks the cursor with `|`");
        Input {
            text: text.replacen('|', "", 1),
            cursor,
            ..Input::default()
        }
    }

    /// Renders the text with `|` at the cursor.
    fn shown(input: &Input) -> String {
        let mut text = input.text.clone();
        text.insert(input.cursor, '|');
        text
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn plain(code: KeyCode) -> KeyEvent {
        key(code, KeyModifiers::NONE)
    }

    fn ctrl(ch: char) -> KeyEvent {
        key(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn alt(code: KeyCode) -> KeyEvent {
        key(code, KeyModifiers::ALT)
    }

    /// Applies `keys` to `before` and checks the result and kill buffer.
    #[track_caller]
    fn check(before: &str, keys: &[KeyEvent], after: &str, kill: &str) {
        let mut input = input(before);
        for key in keys {
            assert!(input.handle(*key), "{key:?} wasn't handled");
        }
        assert_eq!(shown(&input), after, "{keys:?} on {before:?}");
        assert_eq!(input.kill, kill, "kill buffer after {keys:?} on {before:?}");
    }

    #[test]
    fn word_motion_and_deletion_match_the_spec() {
        let cases = [
            (alt(KeyCode::Char('b')), "foo.bar|", "foo.|bar", ""),
            (alt(KeyCode::Char('b')), "foo  |bar", "|foo  bar", ""),
            (alt(KeyCode::Char('f')), "|foo.bar", "foo|.bar", ""),
            (alt(KeyCode::Char('f')), "foo|.bar", "foo.bar|", ""),
            (alt(KeyCode::Backspace), "foo.bar|", "foo.|", "bar"),
            (alt(KeyCode::Backspace), "foo bar  |", "foo |", "bar  "),
            (alt(KeyCode::Char('d')), "foo|.bar baz", "foo| baz", ".bar"),
            (ctrl('w'), "foo.bar|", "|", "foo.bar"),
            (ctrl('w'), "foo bar  |", "foo |", "bar  "),
            (ctrl('w'), "foo ba|r", "foo |r", "ba"),
        ];
        for (key, before, after, kill) in cases {
            check(before, &[key], after, kill);
        }
    }

    #[test]
    fn word_motion_has_several_spellings() {
        for key in [
            alt(KeyCode::Left),
            key(KeyCode::Left, KeyModifiers::CONTROL),
        ] {
            check("foo bar|", &[key], "foo |bar", "");
        }
        for key in [
            alt(KeyCode::Right),
            key(KeyCode::Right, KeyModifiers::CONTROL),
        ] {
            check("|foo bar", &[key], "foo| bar", "");
        }
        check(
            "foo bar|",
            &[key(KeyCode::Backspace, KeyModifiers::CONTROL)],
            "foo |",
            "bar",
        );
        check("|foo bar", &[alt(KeyCode::Delete)], "| bar", "foo");
    }

    #[test]
    fn word_motion_stops_at_the_ends() {
        check("|foo", &[alt(KeyCode::Char('b'))], "|foo", "");
        check("foo|", &[alt(KeyCode::Char('f'))], "foo|", "");
        check("  |", &[alt(KeyCode::Char('b'))], "|  ", "");
        check("|  ", &[alt(KeyCode::Char('f'))], "  |", "");
    }

    #[test]
    fn char_motion_and_deletion() {
        check("ab|c", &[plain(KeyCode::Left)], "a|bc", "");
        check("ab|c", &[ctrl('b')], "a|bc", "");
        check("ab|c", &[plain(KeyCode::Right)], "abc|", "");
        check("ab|c", &[ctrl('f')], "abc|", "");
        check("|abc", &[plain(KeyCode::Left)], "|abc", "");
        check("abc|", &[plain(KeyCode::Right)], "abc|", "");
        check("ab|c", &[plain(KeyCode::Backspace)], "a|c", "");
        check("ab|c", &[ctrl('h')], "a|c", "");
        check("ab|c", &[plain(KeyCode::Delete)], "ab|", "");
        check("ab|c", &[ctrl('d')], "ab|", "");
        check("|abc", &[plain(KeyCode::Backspace)], "|abc", "");
        check("abc|", &[plain(KeyCode::Delete)], "abc|", "");
    }

    #[test]
    fn typing_inserts_at_the_cursor() {
        check(
            "a|c",
            &[
                plain(KeyCode::Char('b')),
                key(KeyCode::Char('B'), KeyModifiers::SHIFT),
            ],
            "abB|c",
            "",
        );
    }

    #[test]
    fn unbound_modified_keys_are_not_typed() {
        let mut input = input("|");
        assert!(!input.handle(alt(KeyCode::Char('x'))));
        assert!(!input.handle(ctrl('g')));
        assert_eq!(input.text, "");
    }

    #[test]
    fn multibyte_text_keeps_the_cursor_on_char_boundaries() {
        check(
            "héllo wörld 日本|",
            &[plain(KeyCode::Left), plain(KeyCode::Backspace)],
            "héllo wörld |本",
            "",
        );
        check(
            "héllo wörld 日本|",
            &[alt(KeyCode::Char('b'))],
            "héllo wörld |日本",
            "",
        );
        check(
            "héllo wörld 日本|",
            &[alt(KeyCode::Char('b')), alt(KeyCode::Char('b'))],
            "héllo |wörld 日本",
            "",
        );
        check("héllo| wörld", &[ctrl('w')], "| wörld", "héllo");
        check(
            "hé|llo",
            &[plain(KeyCode::Left), plain(KeyCode::Delete)],
            "h|llo",
            "",
        );
    }

    #[test]
    fn line_motion_and_kills() {
        check("ab|cd", &[plain(KeyCode::Home)], "|abcd", "");
        check("ab|cd", &[ctrl('a')], "|abcd", "");
        check("ab|cd", &[plain(KeyCode::End)], "abcd|", "");
        check("ab|cd", &[ctrl('e')], "abcd|", "");
        check("ab|cd", &[ctrl('k')], "ab|", "cd");
        check("ab|cd", &[ctrl('u')], "|cd", "ab");
        check("abcd|", &[ctrl('k')], "abcd|", "");
        check("|abcd", &[ctrl('u')], "|abcd", "");
    }

    #[test]
    fn line_keys_act_on_the_cursors_line() {
        check("one\ntw|o\nthree", &[ctrl('a')], "one\n|two\nthree", "");
        check("one\ntw|o\nthree", &[ctrl('e')], "one\ntwo|\nthree", "");
        check("one\ntw|o\nthree", &[ctrl('k')], "one\ntw|\nthree", "o");
        check("one\ntw|o\nthree", &[ctrl('u')], "one\n|o\nthree", "tw");
        // At a line's end or start, Ctrl+K and Ctrl+U join lines.
        check("one|\ntwo", &[ctrl('k')], "one|two", "\n");
        check("one\n|two", &[ctrl('u')], "one|two", "\n");
    }

    #[test]
    fn kill_then_yank_round_trips() {
        check("foo bar|", &[ctrl('w'), ctrl('y')], "foo bar|", "bar");
        check(
            "foo |bar",
            &[ctrl('k'), ctrl('a'), ctrl('y')],
            "bar|foo ",
            "bar",
        );
        check(
            "foo| bar",
            &[ctrl('u'), ctrl('e'), ctrl('y')],
            " barfoo|",
            "foo",
        );
        // An empty kill leaves the buffer alone.
        check("foo|", &[ctrl('w'), ctrl('k'), ctrl('y')], "foo|", "foo");
    }

    #[test]
    fn emacs_extras() {
        check("ab|c", &[ctrl('t')], "acb|", "");
        check("abc|", &[ctrl('t')], "acb|", "");
        check("|abc", &[ctrl('t')], "|abc", "");
        check("a\n|bc", &[ctrl('t')], "a\n|bc", "");
        check("one |two", &[alt(KeyCode::Char('u'))], "one TWO|", "");
        check("|  ONE two", &[alt(KeyCode::Char('l'))], "  one| two", "");
        check("x |hELLO", &[alt(KeyCode::Char('c'))], "x Hello|", "");
        check("a\nb|c", &[alt(KeyCode::Char('<'))], "|a\nbc", "");
        check("a|\nbc", &[alt(KeyCode::Char('>'))], "a\nbc|", "");
        check("ab|c\nd", &[ctrl('n')], "abc\nd|", "");
        check("abc\nd|", &[ctrl('p')], "a|bc\nd", "");
    }

    #[test]
    fn undo_takes_back_runs_of_typing_then_each_edit() {
        let mut input = input("|");
        for ch in "foo bar".chars() {
            input.handle(plain(KeyCode::Char(ch)));
        }
        input.handle(ctrl('w'));
        assert_eq!(shown(&input), "foo |");
        input.handle(ctrl('_'));
        assert_eq!(shown(&input), "foo bar|");
        // Ctrl+/ arrives as Ctrl+7 from most terminals.
        input.handle(ctrl('7'));
        assert_eq!(shown(&input), "|");
        assert!(
            input.handle(ctrl('_')),
            "undo with nothing to undo is still a key"
        );
        input.paste("pasted");
        input.clear();
        input.handle(ctrl('_'));
        assert_eq!(shown(&input), "pasted|");
        input.handle(ctrl('_'));
        assert_eq!(shown(&input), "|");
    }

    #[test]
    fn reverse_search_finds_older_matches_and_restores_on_cancel() {
        let mut input = input("dra|ft");
        input.set_history(vec![
            "cargo test".into(),
            "git log".into(),
            "cargo check".into(),
        ]);
        let typed = |input: &mut Input, text: &str| {
            for ch in text.chars() {
                assert!(input.handle(plain(KeyCode::Char(ch))));
            }
        };
        input.handle(ctrl('r'));
        typed(&mut input, "cargo");
        assert_eq!(shown(&input), "|cargo check");
        input.handle(ctrl('r'));
        assert_eq!(shown(&input), "|cargo test");
        // Nothing older: the match stays, marked failed.
        input.handle(ctrl('r'));
        assert_eq!(shown(&input), "|cargo test");
        assert_eq!(
            input.search_prompt().unwrap(),
            "failed reverse-i-search: cargo"
        );
        input.handle(ctrl('g'));
        assert_eq!(shown(&input), "dra|ft");
        assert!(!input.searching());

        // Another key accepts the match and then applies as usual.
        input.handle(ctrl('r'));
        typed(&mut input, "log");
        assert!(input.handle(plain(KeyCode::Enter)));
        assert!(!input.searching());
        assert_eq!(input.text(), "git log");
        input.handle(ctrl('r'));
        typed(&mut input, "test");
        assert!(input.handle(ctrl('e')));
        assert_eq!(shown(&input), "cargo test|");
    }

    #[test]
    fn newlines() {
        check("a|b", &[alt(KeyCode::Enter)], "a\n|b", "");
        check(
            "a|b",
            &[key(KeyCode::Enter, KeyModifiers::SHIFT)],
            "a\n|b",
            "",
        );
        check("a|b", &[ctrl('j')], "a\n|b", "");
        // Plain Enter belongs to the app (it sends).
        assert!(!input("a|").handle(plain(KeyCode::Enter)));
    }

    #[test]
    fn paste_inserts_at_the_cursor_with_normalized_newlines() {
        let mut input = input("a|z");
        input.insert_str("1\r\n2\r3\n4");
        assert_eq!(shown(&input), "a1\n2\n3\n4|z");
    }

    #[test]
    fn vertical_motion_keeps_the_column() {
        check("abc\nd|ef", &[plain(KeyCode::Up)], "a|bc\ndef", "");
        check("a|bc\ndef", &[plain(KeyCode::Down)], "abc\nd|ef", "");
        // Clamped to a shorter line.
        check("a\nlon|g", &[plain(KeyCode::Up)], "a|\nlong", "");
        check("lon|g\na", &[plain(KeyCode::Down)], "long\na|", "");
        // Across an empty line, keeping the goal column.
        check("ab|c\n\nxyz", &[plain(KeyCode::Down)], "abc\n|\nxyz", "");
        check(
            "ab|c\n\nxyz",
            &[plain(KeyCode::Down), plain(KeyCode::Down)],
            "abc\n\nxy|z",
            "",
        );
        // Any other key resets the goal.
        check(
            "ab|c\n\nxyz",
            &[plain(KeyCode::Down), ctrl('e'), plain(KeyCode::Down)],
            "abc\n\n|xyz",
            "",
        );
    }

    #[test]
    fn history_browsing_restores_the_draft() {
        let mut input = input("dra|ft");
        input.set_history(vec!["first".to_owned(), "two\nlines".to_owned()]);
        let up = plain(KeyCode::Up);
        let down = plain(KeyCode::Down);

        assert!(input.handle(up));
        assert_eq!(shown(&input), "two\nlines|");
        // Up within a multi-line entry moves the cursor first.
        assert!(input.handle(up));
        assert_eq!(shown(&input), "two|\nlines");
        assert!(input.handle(up));
        assert_eq!(shown(&input), "first|");
        // Nothing older.
        assert!(input.handle(up));
        assert_eq!(shown(&input), "first|");

        assert!(input.handle(down));
        assert_eq!(shown(&input), "two\nlines|");
        assert!(input.handle(down));
        assert_eq!(shown(&input), "draft|");
        // Not browsing, so Down on the last line does nothing.
        assert!(input.handle(down));
        assert_eq!(shown(&input), "draft|");
    }

    #[test]
    fn editing_a_recalled_entry_stops_browsing() {
        let mut input = input("|");
        input.set_history(vec!["old".to_owned()]);
        input.handle(plain(KeyCode::Up));
        input.handle(plain(KeyCode::Char('!')));
        input.handle(plain(KeyCode::Down));
        assert_eq!(shown(&input), "old!|");
    }

    #[test]
    fn submit_records_history_without_repeats() {
        let mut input = input("|");
        input.submit("a".to_owned());
        input.submit("a".to_owned());
        input.submit("b".to_owned());
        assert_eq!(input.history, ["a", "b"]);
        assert!(input.is_empty());
    }

    #[test]
    fn wrap_breaks_at_the_width_and_tracks_the_cursor() {
        let wrapped = input("abc|def").wrap(4);
        assert_eq!(wrapped.rows, ["abcd", "ef"]);
        assert_eq!(wrapped.cursor, (3, 0));

        let wrapped = input("abcd|ef").wrap(4);
        assert_eq!(wrapped.cursor, (0, 1));

        let wrapped = input("one\n|two").wrap(10);
        assert_eq!(wrapped.rows, ["one", "two"]);
        assert_eq!(wrapped.cursor, (0, 1));

        let wrapped = input("one\n|").wrap(10);
        assert_eq!(wrapped.rows, ["one", ""]);
        assert_eq!(wrapped.cursor, (0, 1));
    }

    #[test]
    fn wrap_moves_a_wide_char_that_does_not_fit_to_the_next_row() {
        let wrapped = input("ab日|").wrap(3);
        assert_eq!(wrapped.rows, ["ab", "日"]);
        assert_eq!(wrapped.cursor, (2, 1));

        let wrapped = input("ab|日").wrap(3);
        assert_eq!(wrapped.cursor, (0, 1));
    }

    #[test]
    fn wrap_puts_the_cursor_after_a_full_row_on_a_new_one() {
        let wrapped = input("abcd|").wrap(4);
        assert_eq!(wrapped.rows, ["abcd", ""]);
        assert_eq!(wrapped.cursor, (0, 1));
    }

    #[test]
    fn wrap_shows_tabs_as_a_space_and_hides_control_chars() {
        let wrapped = input("a\tb\u{1b}c|").wrap(10);
        assert_eq!(wrapped.rows, ["a bc"]);
        assert_eq!(wrapped.cursor, (4, 0));
    }

    #[test]
    fn wrap_of_empty_input_is_one_empty_row() {
        let wrapped = input("|").wrap(10);
        assert_eq!(wrapped.rows, [""]);
        assert_eq!(wrapped.cursor, (0, 0));
    }
}
