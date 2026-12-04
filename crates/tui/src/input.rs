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

type Point = (usize, usize);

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

pub struct Composer {
    lines: Vec<String>,
    row: usize,
    col: usize,
    scroll: usize,
    follow: bool,
    selection: Option<Selection<Point>>,
    dragging: bool,
    generation: u64,
    wrap_cache: Option<(usize, u64, Vec<Row>)>,
    #[cfg(test)]
    wraps: usize,
    #[cfg(test)]
    char_inserts: usize,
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
            generation: 0,
            wrap_cache: None,
            #[cfg(test)]
            wraps: 0,
            #[cfg(test)]
            char_inserts: 0,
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
    }

    pub fn replace_token(&mut self, start: usize, len: usize, replacement: &str) {
        self.on_input(true);
        let line = &mut self.lines[self.row];
        let (from, to) = (char_to_byte(line, start), char_to_byte(line, start + len));
        line.replace_range(from..to, replacement);
        self.col = start + replacement.chars().count();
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
        self.cached_rows().len().clamp(1, MAX_VISIBLE_ROWS) as u16
    }

    pub fn insert_str(&mut self, s: &str) {
        self.on_input(true);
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
        let marker = paste_marker(self.pastes.len() + 1, &text);
        self.pastes.push(Some(text));
        self.insert_str(&marker);
    }

    fn expand_pastes(&self, text: &str) -> String {
        // Locate all markers in the original draft first so expanded bytes are never rescanned.
        let mut sites: Vec<(usize, usize, &str)> = self
            .pastes
            .iter()
            .enumerate()
            .filter_map(|(i, paste)| {
                let paste = paste.as_deref()?;
                let marker = paste_marker(i + 1, paste);
                text.find(&marker).map(|pos| (pos, marker.len(), paste))
            })
            .collect();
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
        self.on_input(true);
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
        self.lines.splice(self.row..=self.row, rows);
        (self.row, self.col) = (last_row, last_col);
        true
    }

    fn on_input(&mut self, mutate: bool) {
        self.selection = None;
        self.dragging = false;
        self.follow = true;
        if mutate {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn newline(&mut self) {
        let line = &mut self.lines[self.row];
        let byte = char_to_byte(line, self.col);
        let rest = line.split_off(byte);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.col = 0;
    }

    pub fn clear(&mut self) {
        self.lines = vec![String::new()];
        (self.row, self.col, self.scroll) = (0, 0, 0);
        self.hist_idx = None;
        self.pastes.clear();
        self.on_input(true);
    }

    fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.cur_len();
        self.scroll = 0;
        self.on_input(true);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposerAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let cursor_only = matches!(
            key.code,
            KeyCode::Left
                | KeyCode::Right
                | KeyCode::Up
                | KeyCode::Down
                | KeyCode::Home
                | KeyCode::End
        ) || (ctrl && matches!(key.code, KeyCode::Char('a' | 'e')));
        self.on_input(!cursor_only);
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
                self.col = 0;
                if self.lines.len() > 1 {
                    self.lines.remove(self.row);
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
                self.col += 1;
            }
            (KeyCode::Backspace, _) => {
                if self.col > 0 {
                    let start = previous_grapheme_boundary(&self.lines[self.row], self.col);
                    self.delete_char_range(start, self.col);
                    self.col = start;
                } else if self.row > 0 {
                    let removed = self.lines.remove(self.row);
                    self.row -= 1;
                    self.col = self.cur_len();
                    self.lines[self.row].push_str(&removed);
                }
            }
            (KeyCode::Delete, _) => {
                if self.col < self.cur_len() {
                    let end = next_grapheme_boundary(&self.lines[self.row], self.col);
                    self.delete_char_range(self.col, end);
                } else if self.row + 1 < self.lines.len() {
                    let next = self.lines.remove(self.row + 1);
                    self.lines[self.row].push_str(&next);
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
        let fresh = self
            .wrap_cache
            .as_ref()
            .is_some_and(|(w, rev, _)| *w == text_width && *rev == self.generation);
        if !fresh {
            let rows = self.wrap(text_width);
            self.wrap_cache = Some((text_width, self.generation, rows));
            #[cfg(test)]
            {
                self.wraps += 1;
            }
        }
        #[cfg(all(test, debug_assertions))]
        assert_eq!(
            self.cached_rows(),
            self.wrap(text_width).as_slice(),
            "composer wrap cache went stale"
        );
    }

    fn cached_rows(&self) -> &[Row] {
        self.wrap_cache
            .as_ref()
            .map_or(&[], |(_, _, rows)| rows.as_slice())
    }

    fn wrap(&self, text_width: usize) -> Vec<Row> {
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

    fn cursor_row(&self, rows: &[Row]) -> usize {
        rows.iter()
            .position(|r| {
                r.line == self.row
                    && self.col >= r.start
                    && (self.col < r.end || (r.last && self.col <= r.end))
            })
            .unwrap_or_else(|| rows.len().saturating_sub(1))
    }

    fn visible(rows: usize, max_h: u16) -> usize {
        rows.min(max_h.max(1) as usize).clamp(1, MAX_VISIBLE_ROWS)
    }

    pub fn render(&mut self, width: u16, max_h: u16) -> (Vec<Line<'static>>, u16, u16) {
        self.ensure_rows(text_width(width));
        let total = self.cached_rows().len();
        let visible = Self::visible(total, max_h);
        let cursor_row = self.cursor_row(self.cached_rows());

        if self.follow {
            if cursor_row < self.scroll {
                self.scroll = cursor_row;
            } else if cursor_row >= self.scroll + visible {
                self.scroll = cursor_row + 1 - visible;
            }
        }
        self.scroll = self.scroll.min(total.saturating_sub(visible));

        let selection = self.selection_bounds();
        let rows = self.cached_rows();
        let mut out = Vec::with_capacity(visible);
        for (seen, row) in rows.iter().skip(self.scroll).take(visible).enumerate() {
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
                    let end = (hi.0, hi.1.saturating_add(1)).min((row.line, row.end));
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
        let anchor = rows.get(cursor_row).map_or(0, |r| r.start);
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
        let (start, end) = bounds(&self.lines[line], col);
        if start >= end {
            return false;
        }
        self.col = end;
        self.selection = Some(Selection::range((line, start), (line, end - 1)));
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
        let rows = self.cached_rows().len();
        let max_scroll = rows.saturating_sub(Self::visible(rows, max_h)) as i32;
        self.scroll = (self.scroll as i32 + delta).clamp(0, max_scroll) as usize;
        self.follow = false;
    }

    fn point_at(&mut self, width: u16, max_h: u16, cell: u16, row: u16) -> Point {
        self.ensure_rows(text_width(width));
        let rows = self.cached_rows();
        let visible = Self::visible(rows.len(), max_h);
        let scroll = self.scroll.min(rows.len().saturating_sub(visible));
        let Some(target) = rows.get((scroll + row as usize).min(rows.len().saturating_sub(1)))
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
            target.end.saturating_sub(1).max(target.start)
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

    fn selection_bounds(&self) -> Option<(Point, Point)> {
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
            // Inclusive of the release cell.
            let to = if i == hi.0 {
                hi.1.saturating_add(1).min(chars)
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

fn wrap_cols(line: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut marks: Vec<(usize, usize, bool)> = Vec::new();
    let mut chars = 0usize;
    for g in line.graphemes(true) {
        marks.push((chars, text::width(g), g.chars().all(char::is_whitespace)));
        chars += g.chars().count();
    }
    if marks.is_empty() {
        return vec![(0, 0)];
    }
    let (mut out, mut i) = (Vec::new(), 0usize);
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
    out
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
}
