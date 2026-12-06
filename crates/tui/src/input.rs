use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;
use crate::ui::text::{self, Selection};

const MAX_HISTORY: usize = 200;
const GUTTER: usize = 2;
const MAX_VISIBLE_ROWS: usize = 6;
const PASTE_COLLAPSE_LINES: usize = 10;
const PASTE_COLLAPSE_CHARS: usize = 1000;

fn normalize_line_breaks(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

fn paste_marker(index: usize, text: &str) -> String {
    let lines = text.lines().count();
    if lines > 1 {
        format!("[pasted #{index}: {lines} lines]")
    } else {
        format!("[pasted #{index}: {} chars]", text.chars().count())
    }
}

pub(crate) type Point = (usize, usize);

pub enum ComposerAction {
    None,
    Submit(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    line: usize,
    start: usize,
    end: usize,
    last: bool,
}

// Row spans of each logical line at `width`, in chars. An empty entry is a line that needs
// wrapping, since a wrapped line has at least one row; every line below `stale_from` is wrapped.
#[derive(Default)]
struct Wrap {
    width: usize,
    lines: Vec<Vec<(usize, usize)>>,
    rows: usize,
    stale_from: usize,
}

pub struct Composer {
    lines: Vec<String>,
    row: usize,
    col: usize,
    scroll: usize,
    follow: bool,
    selection: Option<Selection<Point>>,
    dragging: bool,
    wrap: Wrap,
    #[cfg(test)]
    wraps: usize,
    #[cfg(test)]
    char_inserts: usize,
    #[cfg(test)]
    steps: std::cell::Cell<usize>,
    history: Vec<String>,
    hist_idx: Option<usize>,
    stash: String,
    history_path: PathBuf,
    // `None` tombstones an in-place expansion so sibling marker numbers stay stable.
    pastes: Vec<Option<String>>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::blank()
    }
}

impl Composer {
    pub fn new(data_dir: &Path, project_root: &Path) -> Self {
        let history_path = data_dir.join("history").join(format!(
            "{}.json",
            open_max_core::text::project_key(project_root)
        ));
        let history: Vec<String> = std::fs::read_to_string(&history_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            history,
            history_path,
            ..Self::blank()
        }
    }

    pub fn blank() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            scroll: 0,
            follow: true,
            selection: None,
            dragging: false,
            wrap: Wrap {
                lines: vec![Vec::new()],
                ..Wrap::default()
            },
            #[cfg(test)]
            wraps: 0,
            #[cfg(test)]
            char_inserts: 0,
            #[cfg(test)]
            steps: std::cell::Cell::new(0),
            history: Vec::new(),
            hist_idx: None,
            stash: String::new(),
            history_path: PathBuf::new(),
            pastes: Vec::new(),
        }
    }

    pub fn text(&self) -> String {
        self.expand_pastes(&self.lines.join("\n"))
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    pub fn history_entries(&self) -> Vec<String> {
        self.history.clone()
    }

    pub fn cursor_context(&self) -> (usize, usize, &str) {
        (self.row, self.col, &self.lines[self.row])
    }

    fn cur_len(&self) -> usize {
        self.lines[self.row].chars().count()
    }

    fn delete_char_range(&mut self, start: usize, end: usize) {
        let line = &mut self.lines[self.row];
        let (from, to) = (char_to_byte(line, start), char_to_byte(line, end));
        line.replace_range(from..to, "");
        self.touch(self.row);
    }

    fn touch(&mut self, line: usize) {
        let wrap = &mut self.wrap;
        if let Some(spans) = wrap.lines.get_mut(line) {
            wrap.rows -= spans.len();
            spans.clear();
        }
        wrap.stale_from = wrap.stale_from.min(line);
    }

    fn splice_lines(&mut self, range: std::ops::Range<usize>, with: impl IntoIterator<Item = String>) {
        let before = self.lines.len();
        self.lines.splice(range.clone(), with);
        let added = self.lines.len() + range.len() - before;
        let wrap = &mut self.wrap;
        let fresh = std::iter::repeat_with(Vec::new).take(added);
        wrap.rows -= wrap.lines.splice(range.clone(), fresh).map(|s| s.len()).sum::<usize>();
        wrap.stale_from = wrap.stale_from.min(range.start);
    }

    fn take_line(&mut self, line: usize) -> String {
        let text = std::mem::take(&mut self.lines[line]);
        self.splice_lines(line..line + 1, None);
        text
    }

    fn rewrap_all(&mut self) {
        self.wrap = Wrap {
            lines: std::iter::repeat_with(Vec::new).take(self.lines.len()).collect(),
            ..Wrap::default()
        };
    }

    pub fn replace_token(&mut self, start: usize, len: usize, replacement: &str) {
        self.on_input();
        let replacement = normalize_line_breaks(replacement);
        if !replacement.contains('\n') {
            let line = &mut self.lines[self.row];
            let (from, to) = (char_to_byte(line, start), char_to_byte(line, start + len));
            let prefix_chars = line[..from].chars().count();
            line.replace_range(from..to, &replacement);
            self.touch(self.row);
            self.col = prefix_chars + replacement.chars().count();
            return;
        }
        let row_text = &self.lines[self.row];
        let (from, to) = (char_to_byte(row_text, start), char_to_byte(row_text, start + len));
        let (before, after) = (&row_text[..from], &row_text[to..]);
        let mut rows: Vec<String> = replacement.split('\n').map(str::to_string).collect();
        rows[0].insert_str(0, before);
        let last_col = rows.last().map_or(0, |r| r.chars().count());
        if let Some(last) = rows.last_mut() {
            last.push_str(after);
        }
        let last_row = self.row + rows.len() - 1;
        self.splice_lines(self.row..self.row + 1, rows);
        (self.row, self.col) = (last_row, last_col);
    }

    pub fn load(&mut self, text: &str) {
        self.set_text(text);
        self.hist_idx = None;
    }

    pub fn take(&mut self) -> String {
        let text = self.text().trim().to_string();
        if !text.is_empty() {
            self.remember(&text);
        }
        self.clear();
        text
    }

    pub fn height(&mut self, width: u16) -> u16 {
        self.ensure_rows(text_width(width));
        self.wrap.rows.clamp(1, MAX_VISIBLE_ROWS) as u16
    }

    pub fn insert_str(&mut self, s: &str) {
        self.on_input();
        // Splice whole segments per logical line to stay O(n) on large single-line pastes.
        for (i, seg) in normalize_line_breaks(s).split('\n').enumerate() {
            if i > 0 {
                self.newline();
            }
            if seg.is_empty() {
                continue;
            }
            let line = &mut self.lines[self.row];
            let byte = char_to_byte(line, self.col);
            line.insert_str(byte, seg);
            self.touch(self.row);
            self.col += seg.chars().count();
        }
    }

    pub fn insert_paste(&mut self, text: &str) {
        let text = normalize_line_breaks(text).into_owned();
        if text.lines().count() < PASTE_COLLAPSE_LINES
            && text.chars().count() < PASTE_COLLAPSE_CHARS
        {
            self.insert_str(&text);
            return;
        }
        let mut marker = paste_marker(self.pastes.len() + 1, &text);
        while self.lines.iter().any(|l| l.contains(&marker)) {
            self.pastes.push(None);
            marker = paste_marker(self.pastes.len() + 1, &text);
        }
        self.pastes.push(Some(text));
        self.insert_str(&marker);
    }

    fn expand_pastes(&self, text: &str) -> String {
        // Locate all markers in the original draft first so expanded bytes are never rescanned.
        let mut sites: Vec<(usize, usize, &str)> = Vec::new();
        for (i, paste) in self.pastes.iter().enumerate() {
            let Some(paste) = paste.as_deref() else {
                continue;
            };
            let marker = paste_marker(i + 1, paste);
            for (pos, _) in text.match_indices(&marker) {
                sites.push((pos, marker.len(), paste));
            }
        }
        sites.sort_by_key(|s| s.0);
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for (pos, len, paste) in sites {
            if pos < cursor {
                continue;
            }
            out.push_str(&text[cursor..pos]);
            out.push_str(paste);
            cursor = pos + len;
        }
        out.push_str(&text[cursor..]);
        out
    }

    pub fn append_block(&mut self, text: &str) {
        self.row = self.lines.len() - 1;
        self.col = self.cur_len();
        if !self.is_empty() {
            self.insert_str("\n");
        }
        self.insert_str(text);
    }

    pub fn expand_paste_at_cursor(&mut self) -> bool {
        let row_text = &self.lines[self.row];
        let found = self.pastes.iter().enumerate().find_map(|(i, slot)| {
            let marker = paste_marker(i + 1, slot.as_deref()?);
            let pos = row_text.match_indices(&marker).map(|(p, _)| p).find(|&p| {
                let start = row_text[..p].chars().count();
                self.col >= start && self.col <= start + marker.chars().count()
            })?;
            Some((i, pos, marker.len()))
        });
        let Some((i, pos, marker_len)) = found else {
            return false;
        };
        let paste = self.pastes[i].take().unwrap();
        self.on_input();
        let row_text = self.lines[self.row].clone();
        let (before, after) = (&row_text[..pos], &row_text[pos + marker_len..]);
        let rows: Vec<String> = format!("{before}{paste}{after}")
            .split('\n')
            .map(str::to_string)
            .collect();
        let last_row = self.row + rows.len() - 1;
        let last_col = rows
            .last()
            .map_or(0, |r| r.chars().count() - after.chars().count());
        self.splice_lines(self.row..self.row + 1, rows);
        (self.row, self.col) = (last_row, last_col);
        true
    }

    fn on_input(&mut self) {
        self.selection = None;
        self.dragging = false;
        self.follow = true;
    }

    fn newline(&mut self) {
        let line = &mut self.lines[self.row];
        let byte = char_to_byte(line, self.col);
        let rest = line.split_off(byte);
        self.touch(self.row);
        self.splice_lines(self.row + 1..self.row + 1, [rest]);
        self.row += 1;
        self.col = 0;
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        self.rewrap_all();
        (self.row, self.col, self.scroll) = (0, 0, 0);
        self.hist_idx = None;
        self.pastes.clear();
        self.on_input();
    }

    fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.rewrap_all();
        self.row = self.lines.len() - 1;
        self.col = self.cur_len();
        self.scroll = 0;
        self.pastes.clear();
        self.on_input();
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        self.on_input();
        let newline_mod = key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);

        match (key.code, ctrl) {
            (KeyCode::Enter, _) if newline_mod => self.newline(),
            (KeyCode::Enter, _) => {
                let text = self.text().trim().to_string();
                if text.is_empty() {
                    return ComposerAction::None;
                }
                self.remember(&text);
                self.clear();
                return ComposerAction::Submit(text);
            }
            (KeyCode::Char('u'), true) => {
                self.lines[self.row].clear();
                self.touch(self.row);
                self.col = 0;
                if self.lines.len() > 1 {
                    self.take_line(self.row);
                    self.row = self.row.min(self.lines.len() - 1);
                    self.col = self.cur_len();
                }
            }
            (KeyCode::Char('w'), true) => self.delete_word(),
            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => self.col = 0,
            (KeyCode::End, _) | (KeyCode::Char('e'), true) => self.col = self.cur_len(),
            (KeyCode::Char('k'), true) => {
                let byte = char_to_byte(&self.lines[self.row], self.col);
                self.lines[self.row].truncate(byte);
                self.touch(self.row);
            }
            (KeyCode::Char(c), false) => {
                self.hist_idx = None;
                #[cfg(test)]
                {
                    self.char_inserts += 1;
                }
                let line = &mut self.lines[self.row];
                let byte = char_to_byte(line, self.col);
                line.insert(byte, c);
                self.touch(self.row);
                self.col += 1;
            }
            (KeyCode::Backspace, _) => {
                if self.col > 0 {
                    let start = previous_grapheme_boundary(&self.lines[self.row], self.col);
                    self.delete_char_range(start, self.col);
                    self.col = start;
                } else if self.row > 0 {
                    let removed = self.take_line(self.row);
                    self.row -= 1;
                    self.col = self.cur_len();
                    self.lines[self.row].push_str(&removed);
                    self.touch(self.row);
                }
            }
            (KeyCode::Delete, _) => {
                if self.col < self.cur_len() {
                    let end = next_grapheme_boundary(&self.lines[self.row], self.col);
                    self.delete_char_range(self.col, end);
                } else if self.row + 1 < self.lines.len() {
                    let next = self.take_line(self.row + 1);
                    self.lines[self.row].push_str(&next);
                    self.touch(self.row);
                }
            }
            (KeyCode::Left, _) => {
                if self.col > 0 {
                    self.col = previous_grapheme_boundary(&self.lines[self.row], self.col);
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.cur_len();
                }
            }
            (KeyCode::Right, _) => {
                if self.col < self.cur_len() {
                    self.col = next_grapheme_boundary(&self.lines[self.row], self.col);
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            (KeyCode::Up, _) if self.row > 0 => {
                self.row -= 1;
                self.col = floor_grapheme_boundary(&self.lines[self.row], self.col);
            }
            (KeyCode::Up, _) => self.step_history(true),
            (KeyCode::Down, _) if self.row + 1 < self.lines.len() => {
                self.row += 1;
                self.col = floor_grapheme_boundary(&self.lines[self.row], self.col);
            }
            (KeyCode::Down, _) => self.step_history(false),
            _ => {}
        }
        ComposerAction::None
    }

    fn delete_word(&mut self) {
        let line = &self.lines[self.row];
        let graphemes: Vec<&str> = line.graphemes(true).collect();
        let boundaries: Vec<usize> = boundary_iter(line).collect();
        let mut i = boundaries
            .partition_point(|&b| b <= self.col)
            .saturating_sub(1);
        while i > 0 && graphemes[i - 1].chars().all(char::is_whitespace) {
            i -= 1;
        }
        while i > 0 && !graphemes[i - 1].chars().all(char::is_whitespace) {
            i -= 1;
        }
        let start_col = boundaries[i];
        self.delete_char_range(start_col, self.col);
        self.col = start_col;
    }

    fn step_history(&mut self, prev: bool) {
        let next = if prev {
            let i = match self.hist_idx {
                None if self.history.is_empty() => return,
                None => {
                    self.stash = self.text();
                    self.history.len() - 1
                }
                Some(0) => return,
                Some(i) => i - 1,
            };
            self.hist_idx = Some(i);
            self.history[i].clone()
        } else {
            let Some(i) = self.hist_idx else { return };
            self.hist_idx = (i + 1 < self.history.len()).then_some(i + 1);
            self.hist_idx
                .map_or_else(|| self.stash.clone(), |j| self.history[j].clone())
        };
        self.set_text(&next);
    }

    fn remember(&mut self, text: &str) {
        if self.history.last().is_some_and(|l| l == text) {
            return;
        }
        self.history.push(text.to_string());
        if self.history.len() > MAX_HISTORY {
            self.history.drain(..self.history.len() - MAX_HISTORY);
        }
        if let Ok(json) = serde_json::to_string(&self.history) {
            if let Some(dir) = self.history_path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "saved on every Enter, where a sync would stall the screen; the history is a convenience"
            )]
            let _ = std::fs::write(&self.history_path, json);
        }
    }

    fn ensure_rows(&mut self, text_width: usize) {
        let wrap = &mut self.wrap;
        if wrap.width != text_width || wrap.lines.len() != self.lines.len() {
            wrap.lines.iter_mut().for_each(Vec::clear);
            wrap.lines.resize_with(self.lines.len(), Vec::new);
            (wrap.width, wrap.rows, wrap.stale_from) = (text_width, 0, 0);
        }
        let from = wrap.stale_from.min(self.lines.len());
        for (spans, text) in wrap.lines[from..].iter_mut().zip(&self.lines[from..]) {
            if spans.is_empty() {
                wrap_cols_into(text, text_width, spans);
                wrap.rows += spans.len();
                #[cfg(test)]
                {
                    self.wraps += 1;
                }
            }
        }
        wrap.stale_from = self.lines.len();
        #[cfg(all(test, debug_assertions))]
        {
            let steps = self.steps.get();
            let rows = self.wrap_from_scratch(text_width);
            assert!(self.rows_from(0).eq(rows.iter().copied()), "composer wrap cache went stale");
            let (row, start, near) = self.cursor_row();
            assert_eq!((self.wrap.rows, row), (rows.len(), self.scan_cursor_row(&rows)));
            assert_eq!(start, rows.get(row).map_or(0, |r| r.start));
            assert!(self.rows_near(self.scroll, near).eq(rows.iter().skip(self.scroll).copied()));
            self.steps.set(steps);
        }
    }

    fn rows_from(&self, row: usize) -> impl Iterator<Item = Row> + '_ {
        self.rows_near(row, (0, 0))
    }

    // Rows from index `row` on, found by walking per-line row counts from whichever is nearest of
    // the two ends and `near`, a line paired with the index of its first row.
    fn rows_near(&self, row: usize, near: (usize, usize)) -> impl Iterator<Item = Row> + '_ {
        let spans = &self.wrap.lines;
        let starts = [(0, 0), (spans.len(), self.wrap.rows), near];
        let (mut line, mut first) = starts.into_iter().min_by_key(|s| s.1.abs_diff(row)).unwrap_or_default();
        while line > 0 && first > row {
            line -= 1;
            first -= spans[line].len();
            #[cfg(test)]
            self.steps.set(self.steps.get() + 1);
        }
        while line < spans.len() && first + spans[line].len() <= row {
            first += spans[line].len();
            line += 1;
            #[cfg(test)]
            self.steps.set(self.steps.get() + 1);
        }
        spans[line..]
            .iter()
            .enumerate()
            .flat_map(move |(i, cols)| {
                cols.iter().enumerate().map(move |(k, &(start, end))| Row {
                    line: line + i,
                    start,
                    end,
                    last: k + 1 == cols.len(),
                })
            })
            .skip(row - first)
    }

    // The cursor's row, the first column of that row, and its line paired with the line's first row.
    fn cursor_row(&self) -> (usize, usize, (usize, usize)) {
        let spans = &self.wrap.lines;
        let found = spans.get(self.row).and_then(|cols| {
            cols.iter().enumerate().position(|(k, &(start, end))| {
                self.col >= start && (self.col < end || (k + 1 == cols.len() && self.col <= end))
            })
        });
        let Some(k) = found else {
            let start = spans.last().and_then(|cols| cols.last()).map_or(0, |s| s.0);
            return (self.wrap.rows.saturating_sub(1), start, (spans.len(), self.wrap.rows));
        };
        #[cfg(test)]
        self.steps.set(self.steps.get() + self.row.min(spans.len() - self.row));
        let first = if self.row > spans.len() / 2 {
            self.wrap.rows - spans[self.row..].iter().map(Vec::len).sum::<usize>()
        } else {
            spans[..self.row].iter().map(Vec::len).sum()
        };
        (first + k, spans[self.row][k].0, (self.row, first))
    }

    #[cfg(test)]
    fn scan_cursor_row(&self, rows: &[Row]) -> usize {
        rows.iter()
            .position(|r| {
                r.line == self.row
                    && self.col >= r.start
                    && (self.col < r.end || (r.last && self.col <= r.end))
            })
            .unwrap_or_else(|| rows.len().saturating_sub(1))
    }

    #[cfg(test)]
    fn wrap_from_scratch(&self, text_width: usize) -> Vec<Row> {
        let mut out = Vec::new();
        for (line, text) in self.lines.iter().enumerate() {
            let cols = wrap_cols(text, text_width);
            let last = cols.len() - 1;
            out.extend(cols.into_iter().enumerate().map(|(i, (start, end))| Row {
                line,
                start,
                end,
                last: i == last,
            }));
        }
        out
    }

    fn visible(rows: usize, max_h: u16) -> usize {
        rows.min(max_h.max(1) as usize).clamp(1, MAX_VISIBLE_ROWS)
    }

    pub fn render(&mut self, width: u16, max_h: u16) -> (Vec<Line<'static>>, u16, u16) {
        self.ensure_rows(text_width(width));
        let total = self.wrap.rows;
        let visible = Self::visible(total, max_h);
        let (cursor_row, anchor, near) = self.cursor_row();

        if self.follow {
            if cursor_row < self.scroll {
                self.scroll = cursor_row;
            } else if cursor_row >= self.scroll + visible {
                self.scroll = cursor_row + 1 - visible;
            }
        }
        self.scroll = self.scroll.min(total.saturating_sub(visible));

        let selection = self.selection_bounds();
        let mut out = Vec::with_capacity(visible);
        for (seen, row) in self.rows_near(self.scroll, near).take(visible).enumerate() {
            let prefix = if row.line == 0 && row.start == 0 {
                Span::styled("❯ ", theme::ACCENT_BOLD)
            } else if seen == 0 {
                Span::styled("… ", Style::default().fg(theme::DIM))
            } else {
                Span::raw("  ")
            };
            if self.is_empty() {
                out.push(Line::from(vec![
                    prefix,
                    Span::styled("Describe a task", theme::DIM_ITALIC),
                ]));
                continue;
            }
            let mut spans = vec![prefix];
            let text = &self.lines[row.line];
            let (sel_start, sel_end) = selection
                .and_then(|(lo, hi)| {
                    let start = lo.max((row.line, row.start));
                    let hi_end = if hi.0 == row.line {
                        next_grapheme_boundary(text, hi.1)
                    } else {
                        hi.1
                    };
                    let end = (hi.0, hi_end).min((row.line, row.end));
                    (start < end).then_some((start.1, end.1))
                })
                .unwrap_or((row.start, row.start));
            for (from, to, style) in [
                (row.start, sel_start, Style::default()),
                (sel_start, sel_end, Style::default().bg(theme::SELECT)),
                (sel_end, row.end, Style::default()),
            ] {
                if from < to {
                    spans.push(Span::styled(
                        text[char_to_byte(text, from)..char_to_byte(text, to)].to_string(),
                        style,
                    ));
                }
            }
            out.push(Line::from(spans));
        }

        let cursor_y = cursor_row.saturating_sub(self.scroll).min(visible - 1) as u16;
        let line = &self.lines[self.row];
        let to = char_to_byte(line, self.col);
        let from = char_to_byte(line, anchor).min(to);
        let cursor_x = (GUTTER + text::width(&line[from..to])) as u16;
        (out, cursor_x.min(width.saturating_sub(1)), cursor_y)
    }

    pub fn click_at(&mut self, width: u16, max_h: u16, cell: u16, row: u16) {
        let point = self.point_at(width, max_h, cell, row);
        (self.row, self.col) = point;
        self.follow = true;
        self.hist_idx = None;
        self.selection = Some(Selection::press(point));
        self.dragging = true;
    }

    pub fn drag_to(&mut self, width: u16, max_h: u16, cell: u16, row: u16) {
        if !self.dragging || self.selection.is_none() {
            return;
        }
        let point = self.point_at(width, max_h, cell, row);
        if let Some(selection) = &mut self.selection {
            selection.drag_to(point);
            (self.row, self.col) = selection.head;
            self.follow = true;
        }
    }

    pub fn select_word_at(&mut self, width: u16, max_h: u16, cell: u16, row: u16) -> bool {
        self.select_range_at(width, max_h, cell, row, text::word_bounds)
    }

    pub fn select_line_at(&mut self, width: u16, max_h: u16, cell: u16, row: u16) -> bool {
        self.select_range_at(width, max_h, cell, row, text::line_bounds)
    }

    fn select_range_at(
        &mut self,
        width: u16,
        max_h: u16,
        cell: u16,
        row: u16,
        bounds: fn(&str, usize) -> (usize, usize),
    ) -> bool {
        self.click_at(width, max_h, cell, row);
        let (line, col) = (self.row, self.col);
        let (raw_start, raw_end) = bounds(&self.lines[line], col);
        if raw_start >= raw_end {
            return false;
        }
        let text = &self.lines[line];
        let start = floor_grapheme_boundary(text, raw_start);
        let end = ceil_grapheme_boundary(text, raw_end);
        let hi = previous_grapheme_boundary(text, end).max(start);
        self.col = end;
        self.selection = Some(Selection::range((line, start), (line, hi)));
        true
    }

    pub fn finish_selection(&mut self) {
        self.dragging = false;
        self.selection = self.selection.filter(|s| !s.is_empty());
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn scroll_by(&mut self, width: u16, max_h: u16, delta: i32) {
        self.ensure_rows(text_width(width));
        let rows = self.wrap.rows;
        let max_scroll = rows.saturating_sub(Self::visible(rows, max_h)) as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max_scroll) as usize;
        self.follow = false;
    }

    fn point_at(&mut self, width: u16, max_h: u16, cell: u16, row: u16) -> Point {
        self.ensure_rows(text_width(width));
        let total = self.wrap.rows;
        let visible = Self::visible(total, max_h);
        let scroll = self.scroll.min(total.saturating_sub(visible));
        let Some(target) = self.rows_from((scroll + row as usize).min(total.saturating_sub(1))).next()
        else {
            return (0, 0);
        };
        let text = &self.lines[target.line];
        let cell = (cell as usize).saturating_sub(GUTTER);
        let (mut col, mut used) = (target.start, 0usize);
        let slice = &text[char_to_byte(text, target.start)..char_to_byte(text, target.end)];
        for grapheme in slice.graphemes(true) {
            let cells = text::width(grapheme);
            if used + cells > cell {
                break;
            }
            used += cells;
            col += grapheme.chars().count();
        }
        let end = if target.last {
            target.end
        } else {
            previous_grapheme_boundary(text, target.end).max(target.start)
        };
        (target.line, col.min(end))
    }

    pub fn has_selection(&self) -> bool {
        self.selection_bounds().is_some()
    }

    pub fn clear_selection(&mut self) -> bool {
        self.dragging = false;
        self.selection.take().is_some()
    }

    pub(crate) fn selection_bounds(&self) -> Option<(Point, Point)> {
        self.selection?.bounds()
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selection_bounds()?;
        if lo.0 >= self.lines.len() {
            return None;
        }
        let mut out = String::new();
        for (i, line) in self
            .lines
            .iter()
            .enumerate()
            .take(hi.0.min(self.lines.len() - 1) + 1)
            .skip(lo.0)
        {
            let chars = line.chars().count();
            let from = if i == lo.0 { lo.1.min(chars) } else { 0 };
            // Inclusive of the release grapheme cluster.
            let to = if i == hi.0 {
                next_grapheme_boundary(line, hi.1).min(chars)
            } else {
                chars
            };
            if i > lo.0 {
                out.push('\n');
            }
            out.push_str(&line[char_to_byte(line, from)..char_to_byte(line, to)]);
        }
        Some(out)
    }
}

fn text_width(width: u16) -> usize {
    (width as usize).saturating_sub(GUTTER).max(1)
}

#[cfg(test)]
fn wrap_cols(line: &str, width: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    wrap_cols_into(line, width, &mut out);
    out
}

fn wrap_cols_into(line: &str, width: usize, out: &mut Vec<(usize, usize)>) {
    let width = width.max(1);
    let mut marks: Vec<(usize, usize, bool)> = Vec::new();
    let mut chars = 0usize;
    for g in line.graphemes(true) {
        marks.push((chars, text::width(g), g.chars().all(char::is_whitespace)));
        chars += g.chars().count();
    }
    if marks.is_empty() {
        out.push((0, 0));
        return;
    }
    let mut i = 0usize;
    while i < marks.len() {
        let (mut used, mut j, mut last_break) = (0usize, i, None);
        while j < marks.len() && used + marks[j].1 <= width {
            used += marks[j].1;
            j += 1;
            if marks[j - 1].2 {
                last_break = Some(j);
            }
        }
        let cut = if j == marks.len() {
            j
        } else {
            last_break
                .filter(|&b| b > i)
                .unwrap_or_else(|| j.max(i + 1))
        };
        out.push((marks[i].0, marks.get(cut).map_or(chars, |m| m.0)));
        i = cut;
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map_or(s.len(), |(b, _)| b)
}

#[cfg(test)]
fn grapheme_boundaries(s: &str) -> Vec<usize> {
    boundary_iter(s).collect()
}

fn boundary_iter(s: &str) -> impl Iterator<Item = usize> + '_ {
    std::iter::once(0).chain(s.graphemes(true).scan(0usize, |chars, g| {
        *chars += g.chars().count();
        Some(*chars)
    }))
}

fn previous_grapheme_boundary(s: &str, col: usize) -> usize {
    boundary_iter(s)
        .take_while(|&b| b < col)
        .last()
        .unwrap_or(0)
}

fn next_grapheme_boundary(s: &str, col: usize) -> usize {
    boundary_iter(s)
        .find(|&b| b > col)
        .unwrap_or_else(|| s.chars().count())
}

fn floor_grapheme_boundary(s: &str, col: usize) -> usize {
    boundary_iter(s)
        .take_while(|&b| b <= col)
        .last()
        .unwrap_or(0)
}

fn ceil_grapheme_boundary(s: &str, col: usize) -> usize {
    boundary_iter(s)
        .find(|&b| b >= col)
        .unwrap_or_else(|| s.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(l: &Line<'static>) -> String { l.spans.iter().map(|s| s.content.as_ref()).collect() }
    fn press(c: &mut Composer, code: KeyCode) { c.handle_key(KeyEvent::new(code, KeyModifiers::NONE)); }
    fn ctrl(c: &mut Composer, ch: char) { c.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)); }

    #[test]
    fn paste_collapse_markers_expansion_and_segment_splice() {
        let b12: String = (1..=12).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let mut c = Composer::blank();
        c.insert_str("before ");
        c.insert_paste(&b12);
        assert_eq!(c.lines, ["before [pasted #1: 12 lines]"]);
        assert_eq!(c.take(), format!("before {b12}"));
        assert!(c.pastes.is_empty());

        c.insert_paste(&b12);
        (c.row, c.col) = (0, 0);
        c.insert_str("[pasted #1: 12 lines] ");
        c.col = 23;
        assert!(c.expand_paste_at_cursor() && c.text().matches("line 12").count() == 1);

        let mut c = Composer::blank();
        let mut first: Vec<_> = (1..=11).map(|i| format!("a {i}")).collect();
        first.push("[pasted #2: 12 lines]".into());
        c.insert_paste(&first.join("\n"));
        c.insert_str(" + ");
        c.insert_paste(&b12);
        assert!(c.text().contains("[pasted #2: 12 lines] + line 1") && c.text().ends_with("line 12"));

        let mut c = Composer::blank();
        c.insert_paste(&b12);
        c.append_block("q");
        c.lines[0].insert(1, '!');
        (c.row, c.col) = (0, 2);
        assert!(!c.expand_paste_at_cursor());

        let mut c = Composer::blank();
        c.insert_paste(&"x".repeat(2000));
        assert_eq!(c.lines[0], "[pasted #1: 2000 chars]");
        let mut c = Composer::blank();
        c.insert_str(&"x".repeat(10_000));
        assert_eq!(c.char_inserts, 0);
        press(&mut c, KeyCode::Char('y'));
        assert_eq!(c.char_inserts, 1);

        let mut c = Composer::blank();
        c.insert_str("a\r\nb\rc\r\n");
        assert_eq!((c.text().as_str(), c.row, c.col), ("a\nb\nc\n", 3, 0));
        c.clear();
        c.insert_str("head tail");
        for _ in 0..4 { press(&mut c, KeyCode::Left); }
        c.insert_str("mid\nnext ");
        assert_eq!((c.text().as_str(), c.row, c.col), ("head mid\nnext tail", 1, 5));
    }

    #[test]
    fn utf8_graphemes_wrapping_selection_chords_and_history() {
        let mut c = Composer::blank();
        let (ls, cx, cy) = c.render(40, 3);
        assert_eq!((plain(&ls[0]).as_str(), cx, cy), ("❯ Describe a task", 2, 0));

        c.insert_str("e\u{301}👩‍💻");
        press(&mut c, KeyCode::Left);
        assert_eq!(c.col, 2);
        press(&mut c, KeyCode::Delete);
        press(&mut c, KeyCode::Backspace);
        assert_eq!((c.text().as_str(), c.col), ("", 0));
        c.insert_str("漢e\u{301}👩‍💻");
        assert_eq!(c.render(40, 3).1, 7);

        for s in ["", "abc", "e\u{301}👩‍💻x", "漢字 e\u{301}"] {
            let tab = grapheme_boundaries(s);
            let n = s.chars().count();
            for col in 0..=n + 1 {
                assert_eq!(previous_grapheme_boundary(s, col), tab.iter().copied().rfind(|b| *b < col).unwrap_or(0));
                assert_eq!(next_grapheme_boundary(s, col), tab.iter().copied().find(|b| *b > col).unwrap_or(n));
                assert_eq!(floor_grapheme_boundary(s, col), tab.iter().copied().rfind(|b| *b <= col).unwrap_or(0));
            }
        }
        assert_eq!(wrap_cols("hello world foo", 10), [(0, 6), (6, 15)]);
        assert_eq!(wrap_cols("漢字漢字", 4), [(0, 2), (2, 4)]);

        let mut c = Composer::blank();
        c.insert_str(&"word ".repeat(200));
        c.render(40, 6);
        let base = c.wraps;
        for k in [KeyCode::Left, KeyCode::Right, KeyCode::Up, KeyCode::Down, KeyCode::Home, KeyCode::End] {
            press(&mut c, k);
            c.render(40, 6);
        }
        assert_eq!(c.wraps, base);
        c.render(30, 6);
        assert_eq!(c.wraps, base + 1);

        let mut c = Composer::blank();
        for i in 0..20 { c.insert_str(&format!("line {i:02}\n")); }
        assert_eq!(plain(&c.render(20, 6).0[0]), "… line 15");
        c.scroll_by(20, 6, -50);
        assert_eq!(plain(&c.render(20, 6).0[0]), "❯ line 00");

        let mut c = Composer::blank();
        c.insert_str("漢字ab");
        c.click_at(40, 6, GUTTER as u16 + 1, 0);
        assert_eq!(c.col, 0);
        c.click_at(40, 6, GUTTER as u16 + 2, 0);
        c.finish_selection();
        assert_eq!((c.col, c.has_selection()), (1, false));

        let mut c = Composer::blank();
        c.insert_str("alpha\nbeta");
        c.click_at(40, 6, GUTTER as u16 + 2, 0);
        c.drag_to(40, 6, GUTTER as u16 + 2, 1);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("pha\nbet"));
        let hl = |l: &Line<'static>| l.spans.iter().filter(|s| s.style.bg == Some(theme::SELECT)).map(|s| s.content.as_ref()).collect::<String>();
        let (ls, _, _) = c.render(40, 6);
        assert_eq!((hl(&ls[0]).as_str(), hl(&ls[1]).as_str()), ("pha", "bet"));

        let mut c = Composer::blank();
        c.insert_str("see crates/tui/src/app.rs:42\n\nalpha beta gamma");
        c.select_word_at(60, 6, (GUTTER + 10) as u16, 0);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("crates/tui/src/app.rs:42"));
        assert!(!c.select_word_at(60, 6, GUTTER as u16, 1));
        c.select_line_at(60, 6, GUTTER as u16, 2);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("alpha beta gamma"));
        c.select_word_at(60, 6, (GUTTER + 7) as u16, 2);
        c.drag_to(60, 6, (GUTTER + 2) as u16, 2);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("pha beta"));

        let mut c = Composer::blank();
        c.insert_str("first\nsecond\nthird");
        ctrl(&mut c, 'u');
        press(&mut c, KeyCode::Up);
        ctrl(&mut c, 'u');
        assert_eq!(c.text(), "second");
        c.clear();
        c.insert_str("one two  ");
        ctrl(&mut c, 'w');
        assert_eq!(c.text(), "one ");
        c.insert_str("@src/ma");
        c.replace_token(4, 7, "@src/main.rs ");
        assert_eq!(c.text(), "one @src/main.rs ");

        let dir = crate::test_temp_dir("openmax-composer-history");
        std::fs::create_dir_all(dir.join("history")).unwrap();
        let file = dir.join("history").join(format!("{}.json", open_max_core::text::project_key(&dir)));
        let older: Vec<_> = (0..300).map(|i| format!("old {i}")).collect();
        std::fs::write(&file, serde_json::to_string(&older).unwrap()).unwrap();
        let mut c = Composer::new(&dir, &dir);
        c.insert_str("  newest  ");
        assert_eq!(c.take(), "newest");
        assert_eq!(c.history_entries().len(), MAX_HISTORY);
        assert_eq!(c.history_entries()[0], "old 101");
        c.insert_str("draft");
        press(&mut c, KeyCode::Up);
        assert_eq!(c.text(), "newest");
        press(&mut c, KeyCode::Down);
        assert_eq!(c.text(), "draft");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_rewraps_only_the_lines_it_touches() {
        let draft: Vec<String> = (0..2000).map(|i| format!("line {i} of a draft long enough to wrap twice at forty columns")).collect();
        let mut c = Composer::blank();
        c.load(&draft.join("\n"));
        assert_eq!((c.height(40), c.wraps), (6, 2000));
        (c.row, c.col) = (1000, 9);
        let check = |c: &mut Composer, lines: usize| {
            let (before, scroll) = (c.wraps, c.scroll);
            let (height, rendered) = (c.height(40), c.render(40, 6));
            assert_eq!(c.wraps - before, lines, "lines wrapped at row {} col {}", c.row, c.col);
            let mut fresh = Composer::blank();
            fresh.load(&c.text());
            (fresh.row, fresh.col, fresh.scroll, fresh.follow) = (c.row, c.col, scroll, c.follow);
            assert_eq!((fresh.height(40), fresh.render(40, 6), fresh.scroll), (height, rendered, c.scroll));
            fresh.scroll = scroll;
            assert_eq!((old_render(&mut fresh, 40, 6), fresh.scroll), (c.render(40, 6), c.scroll));
        };
        check(&mut c, 0);
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        for (key, lines) in [(KeyCode::Char('x'), 1), (KeyCode::Backspace, 1), (KeyCode::Left, 0), (KeyCode::Delete, 1)] {
            press(&mut c, key);
            check(&mut c, lines);
        }
        c.handle_key(shift_enter);
        check(&mut c, 2);
        assert_eq!((c.lines.len(), c.row, c.col), (2001, 1001, 0));
        press(&mut c, KeyCode::Backspace);
        check(&mut c, 1);
        press(&mut c, KeyCode::End);
        check(&mut c, 0);
        press(&mut c, KeyCode::Delete);
        check(&mut c, 1);
        assert_eq!(c.lines.len(), 1999);
        ctrl(&mut c, 'u');
        check(&mut c, 0);
        assert_eq!(c.lines.len(), 1998);
        c.insert_str("a\nb\nc");
        check(&mut c, 3);
        c.replace_token(0, 1, "@src/main.rs ");
        check(&mut c, 1);
        c.render(30, 6);
        assert_eq!(c.wraps, 2000 + 11 + 2000);
    }

    #[test]
    fn a_cursor_move_walks_the_line_row_counts_once_per_frame() {
        let draft: Vec<String> = (0..5000).map(|i| format!("line {i} of a draft long enough to wrap twice at forty columns")).collect();
        let mut c = Composer::blank();
        c.load(&draft.join("\n"));
        (c.row, c.col) = (2500, 9);
        c.render(40, 6);
        let mut steps = Vec::new();
        for key in [KeyCode::Left, KeyCode::Right, KeyCode::Up, KeyCode::Down, KeyCode::Down, KeyCode::PageUp] {
            match key {
                KeyCode::PageUp => c.scroll_by(40, 6, -1000),
                _ => press(&mut c, key),
            }
            let scroll = c.scroll;
            c.steps.set(0);
            let frame = c.render(40, 6);
            steps.push(c.steps.get());
            let fresh = &mut Composer::blank();
            fresh.load(&c.text());
            (fresh.row, fresh.col, fresh.scroll, fresh.follow) = (c.row, c.col, scroll, c.follow);
            assert_eq!((old_render(fresh, 40, 6), fresh.scroll), (frame, c.scroll));
        }
        println!("MEASURE a_cursor_move_walks_the_line_row_counts_once_per_frame line steps per frame {steps:?}");
        assert_eq!(steps, [2503, 2503, 2501, 2503, 2502, 3002]);
    }

    // The composer before per-line wrapping: every lookup walks rows wrapped from scratch.
    fn old_render(c: &mut Composer, width: u16, max_h: u16) -> (Vec<Line<'static>>, u16, u16) {
        let rows = c.wrap_from_scratch(text_width(width));
        let total = rows.len();
        let visible = Composer::visible(total, max_h);
        let cursor_row = c.scan_cursor_row(&rows);
        if c.follow {
            if cursor_row < c.scroll {
                c.scroll = cursor_row;
            } else if cursor_row >= c.scroll + visible {
                c.scroll = cursor_row + 1 - visible;
            }
        }
        c.scroll = c.scroll.min(total.saturating_sub(visible));
        let selection = c.selection_bounds();
        let mut out = Vec::with_capacity(visible);
        for (seen, row) in rows.iter().skip(c.scroll).take(visible).enumerate() {
            let prefix = if row.line == 0 && row.start == 0 {
                Span::styled("❯ ", theme::ACCENT_BOLD)
            } else if seen == 0 {
                Span::styled("… ", Style::default().fg(theme::DIM))
            } else {
                Span::raw("  ")
            };
            if c.is_empty() {
                out.push(Line::from(vec![prefix, Span::styled("Describe a task", theme::DIM_ITALIC)]));
                continue;
            }
            let mut spans = vec![prefix];
            let text = &c.lines[row.line];
            let (sel_start, sel_end) = selection
                .and_then(|(lo, hi)| {
                    let start = lo.max((row.line, row.start));
                    let hi_end = if hi.0 == row.line {
                        next_grapheme_boundary(text, hi.1)
                    } else {
                        hi.1
                    };
                    let end = (hi.0, hi_end).min((row.line, row.end));
                    (start < end).then_some((start.1, end.1))
                })
                .unwrap_or((row.start, row.start));
            for (from, to, style) in [
                (row.start, sel_start, Style::default()),
                (sel_start, sel_end, Style::default().bg(theme::SELECT)),
                (sel_end, row.end, Style::default()),
            ] {
                if from < to {
                    spans.push(Span::styled(text[char_to_byte(text, from)..char_to_byte(text, to)].to_string(), style));
                }
            }
            out.push(Line::from(spans));
        }
        let cursor_y = cursor_row.saturating_sub(c.scroll).min(visible - 1) as u16;
        let line = &c.lines[c.row];
        let anchor = rows.get(cursor_row).map_or(0, |r| r.start);
        let to = char_to_byte(line, c.col);
        let from = char_to_byte(line, anchor).min(to);
        let cursor_x = (GUTTER + text::width(&line[from..to])) as u16;
        (out, cursor_x.min(width.saturating_sub(1)), cursor_y)
    }

    fn old_point_at(c: &Composer, width: u16, max_h: u16, cell: u16, row: u16) -> Point {
        let rows = c.wrap_from_scratch(text_width(width));
        let visible = Composer::visible(rows.len(), max_h);
        let scroll = c.scroll.min(rows.len().saturating_sub(visible));
        let Some(target) = rows.get((scroll + row as usize).min(rows.len().saturating_sub(1))) else {
            return (0, 0);
        };
        let text = &c.lines[target.line];
        let cell = (cell as usize).saturating_sub(GUTTER);
        let (mut col, mut used) = (target.start, 0usize);
        let slice = &text[char_to_byte(text, target.start)..char_to_byte(text, target.end)];
        for grapheme in slice.graphemes(true) {
            let cells = text::width(grapheme);
            if used + cells > cell {
                break;
            }
            used += cells;
            col += grapheme.chars().count();
        }
        let end = if target.last { target.end } else { previous_grapheme_boundary(text, target.end).max(target.start) };
        (target.line, col.min(end))
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
        fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T { &items[self.below(items.len())] }
    }

    fn state(c: &Composer) -> String {
        format!("{:?}", (&c.lines, (c.row, c.col), c.scroll, c.follow, c.selection, c.dragging, c.hist_idx, &c.pastes))
    }

    #[test]
    fn random_edits_render_like_a_wrap_from_scratch() {
        const CHARS: [char; 14] = ['a', 'b', ' ', ' ', '\t', '漢', 'é', 'e', '\u{301}', '👩', '\u{200d}', '💻', '/', '-'];
        const SNIPPETS: [&str; 8] = ["e\u{301}👩\u{200d}💻", "word ", "漢字 abc", "a\r\nb", "one\ntwo\nthree\n", "\t\t", "", "\n"];
        const WIDTHS: [u16; 9] = [0, 1, 2, 3, 4, 7, 12, 20, 40];
        let big: String = (0..12).map(|i| format!("pasted {i} 漢字 e\u{301}")).collect::<Vec<_>>().join("\n");
        let history = ["recalled\nfrom history with a long line that wraps several times over", "short"];
        let (mut ops, mut frames, mut expanded) = (0, 0, 0);
        // Sparse seeds let edits pile up between frames; dense ones check every operation.
        for (seed, dense) in [(0x9e37_79b9_7f4a_7c15u64, false), (7, false), (0xdead_beef, false), (12345, false), (99, true), (2026, true)] {
            let mut rng = Rng(seed);
            let (mut c, mut r) = (Composer::blank(), Composer::blank());
            for z in [&mut c, &mut r] {
                z.history = history.iter().map(|s| s.to_string()).collect();
            }
            let (mut w, mut h) = (40, 6);
            for n in 0..800 {
                // A terminal keeps its size between most keys, so most frames reuse the wrap cache.
                if rng.below(12) == 0 {
                    (w, h) = (*rng.pick(&WIDTHS), rng.below(9) as u16);
                }
                let (cell, y) = (rng.below(45) as u16, rng.below(8) as u16);
                let op = rng.below(41);
                let at = format!("seed {seed:#x} op {n} kind {op}");
                if op < 30 {
                    let key = match op {
                        0..=11 => KeyEvent::new(KeyCode::Char(*rng.pick(&CHARS)), KeyModifiers::NONE),
                        12 => KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                        13 | 14 => KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                        15 | 16 => KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
                        17 => KeyEvent::new(KeyCode::Char(*rng.pick(&['u', 'w', 'k', 'a', 'e'])), KeyModifiers::CONTROL),
                        18..=24 => KeyEvent::new(*rng.pick(&[KeyCode::Left, KeyCode::Right, KeyCode::Up, KeyCode::Down, KeyCode::Home, KeyCode::End]), KeyModifiers::NONE),
                        25 if rng.below(8) == 0 => KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        _ => KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                    };
                    c.handle_key(key);
                    r.handle_key(key);
                } else {
                    match op {
                        30 => {
                            let s = *rng.pick(&SNIPPETS);
                            c.insert_str(s);
                            r.insert_str(s);
                        }
                        31 => {
                            let s = if rng.below(2) == 0 { big.clone() } else { "x".repeat(1000 + rng.below(50)) };
                            let s = if rng.below(3) == 0 { "small\npaste".to_string() } else { s };
                            c.insert_paste(&s);
                            r.insert_paste(&s);
                            if rng.below(2) == 0 {
                                assert_eq!(c.render(w, h), old_render(&mut r, w, h), "{at}");
                                let done = c.expand_paste_at_cursor();
                                assert_eq!(done, r.expand_paste_at_cursor(), "{at}");
                                expanded += usize::from(done);
                            }
                        }
                        32 => {
                            let done = c.expand_paste_at_cursor();
                            assert_eq!(done, r.expand_paste_at_cursor(), "{at}");
                            expanded += usize::from(done);
                        }
                        33 | 40 => match rng.below(4) {
                            0 => {
                                c.append_block("block\nof two");
                                r.append_block("block\nof two");
                            }
                            1 => {
                                let (start, len) = (rng.below(c.col + 3), rng.below(4));
                                c.replace_token(start, len, "@src/main.rs ");
                                r.replace_token(start, len, "@src/main.rs ");
                            }
                            2 => {
                                let s: String = (0..rng.below(30)).map(|i| format!("{}{}", rng.pick(&SNIPPETS), ["\n", ""][(i % 3).min(1)])).collect();
                                c.load(&s);
                                r.load(&s);
                            }
                            _ => {
                                c.clear();
                                r.clear();
                            }
                        },
                        34 | 35 => {
                            assert_eq!(c.point_at(w, h, cell, y), old_point_at(&r, w, h, cell, y), "{at}");
                            match rng.below(4) {
                                0 => {
                                    c.click_at(w, h, cell, y);
                                    r.click_at(w, h, cell, y);
                                }
                                1 => {
                                    c.drag_to(w, h, cell, y);
                                    r.drag_to(w, h, cell, y);
                                }
                                2 => assert_eq!(c.select_word_at(w, h, cell, y), r.select_word_at(w, h, cell, y), "{at}"),
                                _ => assert_eq!(c.select_line_at(w, h, cell, y), r.select_line_at(w, h, cell, y), "{at}"),
                            }
                        }
                        36 => {
                            c.finish_selection();
                            r.finish_selection();
                            assert_eq!(c.selected_text(), r.selected_text(), "{at}");
                        }
                        37 => {
                            let delta = rng.below(21) as i32 - 10;
                            c.scroll_by(w, h, delta);
                            let rows = r.wrap_from_scratch(text_width(w)).len();
                            let max_scroll = rows.saturating_sub(Composer::visible(rows, h)) as i32;
                            (r.scroll, r.follow) = ((r.scroll as i32 + delta).clamp(0, max_scroll) as usize, false);
                        }
                        38 => assert_eq!(c.height(w), r.wrap_from_scratch(text_width(w)).len().clamp(1, MAX_VISIBLE_ROWS) as u16, "{at}"),
                        _ => {
                            let other = *rng.pick(&WIDTHS);
                            assert_eq!(c.height(other), r.wrap_from_scratch(text_width(other)).len().clamp(1, MAX_VISIBLE_ROWS) as u16, "{at}");
                        }
                    }
                }
                assert_eq!(state(&c), state(&r), "{at}");
                if dense || matches!(op, 33 | 40) || rng.below(3) == 0 {
                    frames += 1;
                    let height = r.wrap_from_scratch(text_width(w)).len().clamp(1, MAX_VISIBLE_ROWS) as u16;
                    assert_eq!(c.height(w), height, "{at}");
                    assert_eq!(c.render(w, h), old_render(&mut r, w, h), "{at}");
                    assert_eq!((c.scroll, c.text(), c.selected_text()), (r.scroll, r.text(), r.selected_text()), "{at}");
                    let rows = c.wrap_from_scratch(text_width(w));
                    let line = rng.below(c.lines.len());
                    let near = [c.cursor_row().2, (line, rows.iter().position(|r| r.line == line).unwrap_or(rows.len()))];
                    // Every start row of a short draft; of a long one both ends and a few rows between.
                    let ends = rows.len() + 2;
                    let picked: Vec<usize> = if ends <= 24 { (0..ends).collect() } else { vec![0, 1, ends - 3, ends - 2, ends - 1, rng.below(ends), rng.below(ends), rng.below(ends)] };
                    for k in picked {
                        let tail = || rows[k.min(rows.len())..].iter().copied();
                        assert!(c.rows_from(k).eq(tail()), "{at} rows from {k}");
                        assert!(near.iter().all(|&n| c.rows_near(k, n).eq(tail())), "{at} rows from {k} near {near:?}");
                    }
                }
                ops += 1;
            }
        }
        println!("MEASURE random_edits_render_like_a_wrap_from_scratch {ops} operations, {frames} compared frames, {expanded} paste expansions");
        assert!(ops == 4800 && frames > 2400 && expanded > 20, "{ops} ops, {frames} frames, {expanded} expansions");
    }

    #[test]
    fn grapheme_safe_point_at_selection_set_text_replace_token_and_repeated_paste_markers() {
        // CE-INPUT-1a: clicking past the end of a non-last wrapped row ending in a multi-scalar grapheme snaps to its grapheme boundary.
        let mut c = Composer::blank();
        c.insert_str("aaaae\u{0301}bbbb");
        // width = GUTTER(2) + 5 = 7 wraps row 0 as "aaaae\u{0301}" (chars 0..6), row 1 as "bbbb" (6..10).
        let pt = c.point_at(7, 6, 30, 0);
        assert_eq!(pt, (0, 4), "must snap to start of e\\u{{0301}}, never mid-grapheme col 5");
        assert!(grapheme_boundaries(&c.lines[0]).contains(&pt.1));

        let mut c = Composer::blank();
        c.insert_str("aaa👩‍💻bbb");
        // width = GUTTER(2) + 5 = 7 wraps row 0 as "aaa👩‍💻" (chars 0..6), row 1 as "bbb".
        let pt = c.point_at(7, 6, 30, 0);
        assert_eq!(pt, (0, 3), "must snap to start of ZWJ emoji, never mid-grapheme col 5");
        assert!(grapheme_boundaries(&c.lines[0]).contains(&pt.1));

        // CE-INPUT-1b: selection upper bound includes the full grapheme cluster in selected_text() and rendered highlight spans.
        let hl = |l: &Line<'static>| {
            l.spans
                .iter()
                .filter(|s| s.style.bg == Some(theme::SELECT))
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let mut c = Composer::blank();
        c.insert_str("ae\u{0301}👩‍💻z");
        // Drag from 'a' (cell 0) to 'e\u{0301}' (cell 1) -> must include the combining mark.
        c.click_at(40, 6, GUTTER as u16, 0);
        c.drag_to(40, 6, GUTTER as u16 + 1, 0);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("ae\u{0301}"));
        assert_eq!(hl(&c.render(40, 6).0[0]), "ae\u{0301}");

        // Drag from 'a' (cell 0) to '👩‍💻' (cell 2) -> must include the entire ZWJ emoji.
        c.click_at(40, 6, GUTTER as u16, 0);
        c.drag_to(40, 6, GUTTER as u16 + 2, 0);
        c.finish_selection();
        assert_eq!(c.selected_text().as_deref(), Some("ae\u{0301}👩‍💻"));
        assert_eq!(hl(&c.render(40, 6).0[0]), "ae\u{0301}👩‍💻");

        // Double/triple click word & line selection must never split combining marks or ZWJ emoji.
        let mut c = Composer::blank();
        c.insert_str("cafe\u{0301} 👩‍💻");
        assert!(c.select_word_at(40, 6, GUTTER as u16, 0));
        assert_eq!(c.selected_text().as_deref(), Some("cafe\u{0301}"));
        assert_eq!(hl(&c.render(40, 6).0[0]), "cafe\u{0301}");
        assert!(c.select_word_at(40, 6, GUTTER as u16 + 5, 0));
        assert_eq!(c.selected_text().as_deref(), Some("👩‍💻"));
        assert_eq!(hl(&c.render(40, 6).0[0]), "👩‍💻");
        assert!(c.select_line_at(40, 6, GUTTER as u16, 0));
        assert_eq!(c.selected_text().as_deref(), Some("cafe\u{0301} 👩‍💻"));
        assert_eq!(hl(&c.render(40, 6).0[0]), "cafe\u{0301} 👩‍💻");

        // CE-INPUT-2: replace_token splits embedded newlines cleanly across logical lines.
        let mut c = Composer::blank();
        c.insert_str("before @tok after");
        c.replace_token(7, 4, "first\nsecond\r\nthird");
        assert_eq!(c.lines, ["before first", "second", "third after"]);
        assert!(c.lines.iter().all(|l| !l.contains('\n') && !l.contains('\r')));
        assert_eq!((c.row, c.col), (2, 5));
        assert_eq!(c.text(), "before first\nsecond\nthird after");

        // CE-INPUT-3a: set_text (used by load and step_history) clears stale pastes.
        let b12: String = (1..=12).map(|i| format!("secret {i}")).collect::<Vec<_>>().join("\n");
        let mut c = Composer::blank();
        c.history.push("literal [pasted #1: 12 lines]".into());
        c.insert_paste(&b12);
        press(&mut c, KeyCode::Up);
        assert!(c.pastes.is_empty());
        assert_eq!(c.text(), "literal [pasted #1: 12 lines]");
        press(&mut c, KeyCode::Down);
        assert_eq!(c.text(), b12);

        let mut c = Composer::blank();
        c.insert_paste(&b12);
        c.load("literal [pasted #1: 12 lines]");
        assert!(c.pastes.is_empty());
        assert_eq!(c.text(), "literal [pasted #1: 12 lines]");

        // CE-INPUT-3b: pre-existing literal markers stay literal on insert_paste, and repeated active markers expand cleanly.
        let mut c = Composer::blank();
        c.insert_str("about [pasted #1: 12 lines]: ");
        c.insert_paste(&b12);
        assert_eq!(c.text(), format!("about [pasted #1: 12 lines]: {b12}"));

        let mut c = Composer::blank();
        c.insert_paste(&b12);
        c.insert_str(" + [pasted #1: 12 lines]");
        assert_eq!(c.text(), format!("{b12} + {b12}"));
    }
}
