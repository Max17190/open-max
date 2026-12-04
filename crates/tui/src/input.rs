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

    fn plain(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn large_paste_collapses_to_a_marker_and_reads_back_expanded() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        let blob = blob.trim_end().to_string();
        composer.insert_str("before ");
        composer.insert_paste(&blob);
        assert_eq!(composer.lines.len(), 1);
        assert_eq!(composer.lines[0], "before [pasted #1: 12 lines]");
        assert_eq!(composer.text(), format!("before {blob}"));
        let taken = composer.take();
        assert_eq!(taken, format!("before {blob}"));
        assert!(composer.pastes.is_empty(), "clear drains the paste store");
    }

    #[test]
    fn ctrl_o_expands_the_marker_under_the_cursor_not_the_first() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        let blob = blob.trim_end().to_string();
        composer.insert_paste(&blob);
        composer.row = 0;
        composer.col = 0;
        composer.insert_str("[pasted #1: 12 lines] ");
        composer.row = 0;
        composer.col = "[pasted #1: 12 lines] ".chars().count() + 1;
        assert!(
            composer.expand_paste_at_cursor(),
            "the genuine marker under the cursor expands"
        );
        assert!(
            composer.lines[0].starts_with("[pasted #1: 12 lines] line 1"),
            "{}",
            composer.lines[0]
        );
        let text = composer.text();
        assert_eq!(text.matches("line 12").count(), 1, "one delivery: {text}");
        assert!(
            text.starts_with("[pasted #1: 12 lines] "),
            "the duplicate is literal on the submit path too: {text}"
        );
    }

    #[test]
    fn an_embedded_marker_spelling_never_captures_a_later_paste() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let mut first: Vec<String> = (1..=11).map(|i| format!("alpha {i}")).collect();
        first.push("[pasted #2: 12 lines]".to_string());
        composer.insert_paste(&first.join("\n"));
        composer.insert_str(" and ");
        let second: String = (1..=12).map(|i| format!("beta {i}\n")).collect();
        composer.insert_paste(second.trim_end());
        let text = composer.text();
        assert!(text.contains("[pasted #2: 12 lines] and beta 1"), "{text}");
        assert!(text.ends_with("beta 12"), "{text}");
    }

    #[test]
    fn a_typed_marker_duplicate_stays_literal() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        composer.insert_paste(blob.trim_end());
        composer.insert_str(" [pasted #1: 12 lines]");
        let text = composer.text();
        assert_eq!(
            text.matches("line 12").count(),
            1,
            "the hidden bytes expand once: {text}"
        );
        assert!(
            text.ends_with(" [pasted #1: 12 lines]"),
            "the typed duplicate stays literal: {text}"
        );
    }

    #[test]
    fn append_block_lands_at_the_end_never_mid_line() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("hello world");
        composer.row = 0;
        composer.col = 5;
        composer.append_block("quoted");
        assert_eq!(composer.text(), "hello world\nquoted");
    }

    #[test]
    fn append_block_never_expands_a_collapsed_paste() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12).map(|i| format!("line {i}\n")).collect();
        composer.insert_paste(blob.trim_end());
        composer.append_block("quoted");
        assert_eq!(composer.lines[0], "[pasted #1: 12 lines]");
        assert_eq!(composer.lines[1], "quoted");
    }

    #[test]
    fn small_pastes_splice_literally() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_paste("just\nthree\nlines");
        assert_eq!(composer.lines.len(), 3);
        assert_eq!(composer.text(), "just\nthree\nlines");
        assert!(composer.pastes.is_empty());
    }

    #[test]
    fn a_single_line_blob_collapses_on_the_char_bound() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob = "x".repeat(2000);
        composer.insert_paste(&blob);
        assert_eq!(composer.lines[0], "[pasted #1: 2000 chars]");
        assert_eq!(composer.text(), blob);
    }

    #[test]
    fn expand_paste_at_cursor_splices_the_bytes_back_for_editing() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        composer.insert_str("head ");
        composer.insert_paste(&blob);
        composer.insert_str(" tail");
        assert!(!composer.expand_paste_at_cursor());
        for _ in 0..5 {
            composer.col -= 1;
        }
        assert!(composer.expand_paste_at_cursor());
        assert_eq!(composer.lines.len(), 12);
        assert_eq!(composer.lines[0], "head line 1");
        assert_eq!(composer.lines[11], "line 12 tail");
        assert_eq!(composer.text(), format!("head {blob} tail"));
        assert_eq!(
            (composer.row, composer.col),
            (11, "line 12".chars().count())
        );
        assert!(!composer.expand_paste_at_cursor());
    }

    #[test]
    fn an_edited_marker_never_expands() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob: String = (1..=12).map(|i| format!("l{i}\n")).collect();
        composer.insert_paste(blob.trim_end());
        composer.lines[0].insert(1, '!');
        composer.col += 1;
        assert!(!composer.expand_paste_at_cursor());
        assert_eq!(composer.text(), "[!pasted #1: 12 lines]");
    }

    #[test]
    fn empty_composer_uses_single_purposeful_placeholder() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let (lines, cursor_x, cursor_y) = composer.render(40, 3);
        assert_eq!(lines.len(), 1);
        assert_eq!(plain(&lines[0]), "❯ Describe a task");
        assert_eq!((cursor_x, cursor_y), (2, 0));
    }

    #[test]
    fn multiline_composer_indents_continuation_rows_with_blank_cells() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("first\nsecond");
        let (lines, cursor_x, cursor_y) = composer.render(40, 3);
        assert_eq!(plain(&lines[0]), "❯ first");
        assert_eq!(plain(&lines[1]), "  second");
        assert_eq!((cursor_x, cursor_y), (8, 1));
    }

    #[test]
    fn only_a_scrolled_top_row_marks_the_gutter() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        for i in 0..10 {
            composer.insert_str(&format!("line {i:02}\n"));
        }
        let rows: Vec<String> = composer.render(20, 4).0.iter().map(plain).collect();
        assert_eq!(rows[0], "… line 07");
        assert!(
            rows[1..].iter().all(|row| row.starts_with("  ")),
            "{rows:?}"
        );
    }

    #[test]
    fn composer_edits_complete_graphemes() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("e\u{301}👩‍💻");
        composer.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(composer.col, 2);
        composer.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(composer.text(), "e\u{301}");
        composer.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(composer.text(), "");
        assert_eq!(composer.col, 0);
    }

    #[test]
    fn a_paste_splices_segments_instead_of_inserting_per_char() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        let blob = "x".repeat(10_000);
        composer.insert_str(&blob);
        assert_eq!(
            composer.char_inserts, 0,
            "paste fell back to per-char insertion"
        );
        assert_eq!(composer.text(), blob);
        composer.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(composer.char_inserts, 1);
    }

    #[test]
    fn a_crlf_or_cr_paste_keeps_every_line_break() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("first\r\nsecond\rhalf\r\n");
        assert_eq!(composer.text(), "first\nsecond\nhalf\n");
        assert_eq!((composer.row, composer.col), (3, 0));
    }

    #[test]
    fn a_mid_line_paste_lands_at_the_cursor() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("head tail");
        for _ in 0..4 {
            composer.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        composer.insert_str("mid\nnext ");
        assert_eq!(composer.text(), "head mid\nnext tail");
        assert_eq!((composer.row, composer.col), (1, 5));
    }

    #[test]
    fn lazy_grapheme_boundaries_match_the_materialized_table() {
        for s in ["", "abc", "e\u{301}👩‍💻x", "漢字 mix e\u{301}", "👩‍💻👩‍💻"]
        {
            let table = grapheme_boundaries(s);
            let chars = s.chars().count();
            for col in 0..=chars + 1 {
                assert_eq!(
                    previous_grapheme_boundary(s, col),
                    table.iter().copied().rfind(|b| *b < col).unwrap_or(0),
                    "previous at {col} in {s:?}"
                );
                assert_eq!(
                    next_grapheme_boundary(s, col),
                    table.iter().copied().find(|b| *b > col).unwrap_or(chars),
                    "next at {col} in {s:?}"
                );
                assert_eq!(
                    floor_grapheme_boundary(s, col),
                    table.iter().copied().rfind(|b| *b <= col).unwrap_or(0),
                    "floor at {col} in {s:?}"
                );
            }
        }
    }

    #[test]
    fn composer_cursor_uses_terminal_cell_width() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("漢e\u{301}👩‍💻");
        let (_, cursor_x, cursor_y) = composer.render(40, 3);
        assert_eq!((cursor_x, cursor_y), (7, 0));
    }

    #[test]
    fn a_long_line_wraps_into_rows_instead_of_running_past_the_box() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str(&"word ".repeat(20));
        let width = 20;
        assert_eq!(composer.height(width), 6);
        let (lines, cursor_x, cursor_y) = composer.render(width, 6);
        assert_eq!(lines.len(), 6);
        for line in &lines {
            assert!(
                text::width(&plain(line)) <= width as usize,
                "row overflows the box: {:?}",
                plain(line)
            );
        }
        assert!(cursor_x < width, "cursor escaped to x={cursor_x}");
        assert_eq!(cursor_y, 5);
    }

    #[test]
    fn moving_the_cursor_does_not_re_wrap_the_draft() {
        let dir = crate::test_temp_dir("openmax-composer-wraps");
        let mut composer = Composer::new(&dir, &dir);
        composer.insert_str(&"word ".repeat(200));
        composer.render(40, 6);
        let base = composer.wraps;
        assert!(base > 0, "the first paint has to wrap once");

        for code in [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
        ] {
            composer.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            composer.render(40, 6);
        }
        for code in [KeyCode::Char('a'), KeyCode::Char('e')] {
            composer.handle_key(KeyEvent::new(code, KeyModifiers::CONTROL));
            composer.render(40, 6);
        }
        assert_eq!(composer.wraps, base, "cursor movement re-wrapped the draft");

        composer.render(30, 6);
        assert_eq!(composer.wraps, base + 1);
        composer.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        composer.render(30, 6);
        assert_eq!(composer.wraps, base + 2);
    }

    #[test]
    fn wrapping_breaks_on_words_and_hard_breaks_only_unbreakable_ones() {
        assert_eq!(wrap_cols("hello world foo", 10), vec![(0, 6), (6, 15)]);
        assert_eq!(wrap_cols("", 10), vec![(0, 0)]);
        assert_eq!(wrap_cols("abcdefgh", 4), vec![(0, 4), (4, 8)]);
        assert_eq!(wrap_cols("漢字漢字", 4), vec![(0, 2), (2, 4)]);
    }

    #[test]
    fn the_wheel_reaches_rows_above_the_window_and_typing_snaps_back() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        for i in 0..20 {
            composer.insert_str(&format!("line {i:02}\n"));
        }
        let (width, height) = (20, 6);
        let visible = |c: &mut Composer| {
            c.render(width, height)
                .0
                .iter()
                .map(plain)
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(&mut composer)[0], "… line 15");
        composer.scroll_by(width, height, -8);
        assert_eq!(visible(&mut composer)[0], "… line 07");
        composer.scroll_by(width, height, -50);
        assert_eq!(visible(&mut composer)[0], "❯ line 00");
        composer.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(visible(&mut composer)[0], "… line 15");
    }

    #[test]
    fn a_click_lands_the_cursor_on_the_row_and_column_pointed_at() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("hello world foo");
        let (width, height) = (12, 6);
        composer.click_at(width, height, GUTTER as u16 + 3, 1);
        assert_eq!((composer.row, composer.col), (0, 9));
        composer.click_at(width, height, 60, 0);
        assert_eq!((composer.row, composer.col), (0, 5));
        composer.click_at(width, height, 60, 40);
        assert_eq!((composer.row, composer.col), (0, 15));
    }

    #[test]
    fn a_click_respects_double_width_cells() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("漢字ab");
        composer.click_at(40, 6, GUTTER as u16 + 1, 0);
        assert_eq!(composer.col, 0);
        composer.click_at(40, 6, GUTTER as u16 + 2, 0);
        assert_eq!(composer.col, 1);
    }

    #[test]
    fn dragging_selects_the_source_text_under_the_pointer() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("hello world foo");
        let (width, height) = (12, 6);
        composer.click_at(width, height, GUTTER as u16, 0);
        composer.drag_to(width, height, GUTTER as u16 + 4, 1);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("hello world"));

        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("alpha\nbeta");
        composer.click_at(40, height, GUTTER as u16 + 2, 0);
        composer.drag_to(40, height, GUTTER as u16 + 2, 1);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("pha\nbet"));
    }

    #[test]
    fn double_click_selects_the_word_under_the_pointer() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("see crates/tui/src/app.rs:42 now");
        let (width, height) = (60, 6);
        let at = |c: &mut Composer, cell: usize| {
            c.select_word_at(width, height, (GUTTER + cell) as u16, 0);
            c.finish_selection();
            c.selected_text()
        };
        assert_eq!(at(&mut composer, 1).as_deref(), Some("see"));
        assert_eq!(
            at(&mut composer, 10).as_deref(),
            Some("crates/tui/src/app.rs:42")
        );

        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("let x = 1");
        assert_eq!(at(&mut composer, 4).as_deref(), Some("x"));
    }

    #[test]
    fn triple_click_selects_the_logical_line_even_where_it_wraps() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("alpha\nhello world foo bar\nomega");
        let (width, height) = (12, 6);
        for row in [0u16, 1] {
            let mut c = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
            c.insert_str("hello world foo bar");
            c.select_line_at(width, height, GUTTER as u16, row);
            c.finish_selection();
            assert_eq!(
                c.selected_text().as_deref(),
                Some("hello world foo bar"),
                "row {row}"
            );
        }
        composer.select_line_at(60, height, GUTTER as u16, 1);
        composer.finish_selection();
        assert_eq!(
            composer.selected_text().as_deref(),
            Some("hello world foo bar")
        );
    }

    #[test]
    fn a_gesture_on_an_empty_line_clears_the_previous_selection() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("alpha\n\nbeta");
        let (width, height) = (40, 6);
        composer.select_word_at(width, height, GUTTER as u16, 0);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("alpha"));
        assert!(!composer.select_word_at(width, height, GUTTER as u16, 1));
        assert_eq!(composer.selected_text(), None, "stale word selection");
        assert!(!composer.has_selection());

        composer.select_word_at(width, height, GUTTER as u16, 0);
        composer.finish_selection();
        assert!(composer.has_selection());
        assert!(!composer.select_line_at(width, height, GUTTER as u16, 1));
        assert_eq!(composer.selected_text(), None, "stale line selection");
    }

    #[test]
    fn a_composer_gesture_drag_never_shrinks_below_the_word() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("alpha beta gamma");
        let (width, height) = (40, 6);
        let cell = |col: usize| (GUTTER + col) as u16;

        composer.select_word_at(width, height, cell(7), 0);
        composer.drag_to(width, height, cell(8), 0);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("beta"));

        composer.select_word_at(width, height, cell(7), 0);
        composer.drag_to(width, height, cell(12), 0);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("beta ga"));

        composer.select_word_at(width, height, cell(7), 0);
        composer.drag_to(width, height, cell(2), 0);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("pha beta"));
    }

    #[test]
    fn the_release_cell_is_carried_not_dropped() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("fn main() {}");
        composer.click_at(40, 6, GUTTER as u16, 0);
        composer.drag_to(40, 6, GUTTER as u16 + 11, 0);
        composer.finish_selection();
        assert_eq!(composer.selected_text().as_deref(), Some("fn main() {}"));
    }

    #[test]
    fn a_click_without_a_drag_leaves_no_selection() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("hello");
        composer.click_at(40, 6, GUTTER as u16 + 2, 0);
        assert!(composer.is_dragging());
        composer.finish_selection();
        assert!(!composer.is_dragging());
        assert!(!composer.has_selection());
        assert_eq!(composer.selected_text(), None);
    }

    #[test]
    fn only_the_selected_cells_are_highlighted() {
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("alpha\nbeta");
        composer.click_at(40, 6, GUTTER as u16 + 2, 0);
        composer.drag_to(40, 6, GUTTER as u16 + 2, 1);
        composer.finish_selection();

        let highlighted = |line: &Line<'static>| -> String {
            line.spans
                .iter()
                .filter(|span| span.style.bg == Some(theme::SELECT))
                .map(|span| span.content.as_ref())
                .collect()
        };
        let (lines, _, _) = composer.render(40, 6);
        assert_eq!(plain(&lines[0]), "❯ alpha");
        assert_eq!(highlighted(&lines[0]), "pha");
        assert_eq!(highlighted(&lines[1]), "bet");
        assert_eq!(
            format!("{}\n{}", highlighted(&lines[0]), highlighted(&lines[1])),
            composer.selected_text().unwrap()
        );

        composer.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        let (lines, _, _) = composer.render(40, 6);
        assert!(lines.iter().all(|line| highlighted(line).is_empty()));
    }

    #[test]
    fn ctrl_u_clears_a_multi_line_draft_from_any_row() {
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("first\nsecond\nthird");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "first\nsecond");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "first");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "");

        let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
        composer.insert_str("first\nsecond\nthird");
        composer.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        composer.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(composer.row, 0);
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "second\nthird");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "third");
        composer.handle_key(ctrl_u);
        assert_eq!(composer.text(), "");
    }

    fn press(composer: &mut Composer, code: KeyCode) -> ComposerAction {
        composer.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl(composer: &mut Composer, c: char) {
        composer.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    #[test]
    fn backspace_and_delete_join_lines_only_at_their_edges() {
        let mut composer = Composer::blank();
        composer.insert_str("ab\ncd\nef");
        press(&mut composer, KeyCode::Home);
        assert_eq!((composer.row, composer.col), (2, 0));
        press(&mut composer, KeyCode::Backspace);
        assert_eq!(composer.text(), "ab\ncdef");
        assert_eq!((composer.row, composer.col), (1, 2));
        press(&mut composer, KeyCode::End);
        assert_eq!(composer.col, 4);
        press(&mut composer, KeyCode::Delete);
        assert_eq!(composer.text(), "ab\ncdef");
        press(&mut composer, KeyCode::Up);
        assert_eq!((composer.row, composer.col), (0, 2));
        press(&mut composer, KeyCode::Delete);
        assert_eq!(composer.text(), "abcdef");
        assert_eq!((composer.row, composer.col), (0, 2));
        press(&mut composer, KeyCode::Delete);
        assert_eq!(composer.text(), "abdef");
        press(&mut composer, KeyCode::Home);
        press(&mut composer, KeyCode::Backspace);
        assert_eq!(composer.text(), "abdef");
        assert_eq!((composer.row, composer.col), (0, 0));
    }

    #[test]
    fn arrow_keys_cross_line_breaks_and_stop_at_the_ends() {
        let mut composer = Composer::blank();
        composer.insert_str("ab\ncd");
        let at = |c: &Composer| (c.row, c.col);
        press(&mut composer, KeyCode::Right);
        assert_eq!(at(&composer), (1, 2));
        press(&mut composer, KeyCode::Home);
        press(&mut composer, KeyCode::Left);
        assert_eq!(at(&composer), (0, 2));
        press(&mut composer, KeyCode::Right);
        assert_eq!(at(&composer), (1, 0));
        press(&mut composer, KeyCode::Up);
        assert_eq!(at(&composer), (0, 0));
        press(&mut composer, KeyCode::Left);
        assert_eq!(at(&composer), (0, 0));
        press(&mut composer, KeyCode::Right);
        assert_eq!(at(&composer), (0, 1));
        press(&mut composer, KeyCode::Down);
        assert_eq!(at(&composer), (1, 1));
        assert_eq!(composer.text(), "ab\ncd");
    }

    #[test]
    fn control_chords_move_and_cut_and_an_unbound_one_types_nothing() {
        let mut composer = Composer::blank();
        composer.insert_str("hello world");
        ctrl(&mut composer, 'a');
        assert_eq!(composer.col, 0);
        ctrl(&mut composer, 'b');
        assert_eq!(composer.text(), "hello world");
        ctrl(&mut composer, 'e');
        assert_eq!(composer.col, 11);
        press(&mut composer, KeyCode::Home);
        for _ in 0..5 {
            press(&mut composer, KeyCode::Right);
        }
        ctrl(&mut composer, 'k');
        assert_eq!(composer.text(), "hello");
    }

    #[test]
    fn ctrl_w_deletes_the_word_before_the_cursor() {
        let mut composer = Composer::blank();
        composer.insert_str("one two  ");
        ctrl(&mut composer, 'w');
        assert_eq!((composer.text().as_str(), composer.col), ("one ", 4));
        ctrl(&mut composer, 'w');
        assert_eq!(composer.text(), "");
        ctrl(&mut composer, 'w');
        assert_eq!(composer.text(), "");

        composer.insert_str("alpha beta gamma");
        press(&mut composer, KeyCode::Home);
        for _ in 0.."alpha beta".len() {
            press(&mut composer, KeyCode::Right);
        }
        ctrl(&mut composer, 'w');
        assert_eq!(
            (composer.text().as_str(), composer.col),
            ("alpha  gamma", 6)
        );
    }

    #[test]
    fn history_walks_both_ways_and_gives_back_the_draft() {
        let dir = crate::test_temp_dir("openmax-composer-history");
        std::fs::create_dir_all(&dir).unwrap();
        let mut composer = Composer::new(&dir, &dir);
        for prompt in ["one", "two", "three", "three"] {
            composer.insert_str(prompt);
            let sent = press(&mut composer, KeyCode::Enter);
            assert!(matches!(sent, ComposerAction::Submit(text) if text == prompt));
        }
        assert_eq!(composer.history_entries(), ["one", "two", "three"]);

        composer.insert_str("draft");
        let mut walk = |code| {
            press(&mut composer, code);
            composer.text()
        };
        let walked: Vec<String> = [
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
            KeyCode::Down,
        ]
        .into_iter()
        .map(&mut walk)
        .collect();
        assert_eq!(
            walked,
            ["three", "two", "one", "one", "two", "three", "draft", "draft"]
        );
        assert_eq!(
            Composer::new(&dir, &dir).history_entries(),
            ["one", "two", "three"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn history_keeps_the_newest_two_hundred_prompts() {
        let dir = crate::test_temp_dir("openmax-composer-history-cap");
        std::fs::create_dir_all(dir.join("history")).unwrap();
        let file = dir
            .join("history")
            .join(format!("{}.json", open_max_core::text::project_key(&dir)));
        let older: Vec<String> = (0..300).map(|i| format!("old {i}")).collect();
        std::fs::write(&file, serde_json::to_string(&older).unwrap()).unwrap();
        let mut composer = Composer::new(&dir, &dir);
        assert_eq!(composer.history_entries().len(), 300);

        composer.insert_str("  newest  ");
        assert_eq!(composer.take(), "newest");
        assert!(composer.is_empty());
        let kept = composer.history_entries();
        assert_eq!(kept.len(), MAX_HISTORY);
        assert_eq!(
            (kept[0].as_str(), kept[MAX_HISTORY - 1].as_str()),
            ("old 101", "newest")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_replaced_token_leaves_the_cursor_after_the_replacement() {
        let mut composer = Composer::blank();
        composer.insert_str("see @src/ma");
        composer.replace_token(4, 7, "@src/main.rs ");
        assert_eq!(composer.text(), "see @src/main.rs ");
        assert_eq!(composer.cursor_context().1, "see @src/main.rs ".len());
    }

    #[test]
    fn typing_the_letter_of_a_cursor_chord_rewraps_the_draft() {
        let mut composer = Composer::blank();
        assert_eq!(composer.height(10), 1);
        for _ in 0..12 {
            press(&mut composer, KeyCode::Char('a'));
        }
        assert_eq!(composer.height(10), 2);
    }

    #[test]
    fn a_cursor_on_a_wrap_point_starts_the_next_row() {
        let mut composer = Composer::blank();
        composer.insert_str("abcde fgh");
        let cursor = |c: &mut Composer| {
            let (_, x, y) = c.render(7, 6);
            (x, y)
        };
        assert_eq!(cursor(&mut composer), (6, 1));
        press(&mut composer, KeyCode::Home);
        assert_eq!(cursor(&mut composer), (2, 0));
        press(&mut composer, KeyCode::Right);
        press(&mut composer, KeyCode::Right);
        assert_eq!(cursor(&mut composer), (4, 0));
        for _ in 0..3 {
            press(&mut composer, KeyCode::Right);
        }
        assert_eq!(cursor(&mut composer), (2, 1));
    }

    #[test]
    fn the_view_follows_the_cursor_through_a_tall_draft() {
        let mut composer = Composer::blank();
        let lines: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
        composer.insert_str(&lines.join("\n"));
        let (width, height) = (20, 6);
        let view = |c: &mut Composer| {
            let (lines, _, y) = c.render(width, height);
            (plain(&lines[0]), y)
        };
        assert_eq!(view(&mut composer), ("… line 4".to_string(), 5));
        for _ in 0..6 {
            press(&mut composer, KeyCode::Up);
        }
        assert_eq!(view(&mut composer), ("… line 3".to_string(), 0));
        for _ in 0..3 {
            press(&mut composer, KeyCode::Up);
        }
        assert_eq!(view(&mut composer), ("❯ line 0".to_string(), 0));
        for _ in 0..7 {
            press(&mut composer, KeyCode::Down);
        }
        assert_eq!(view(&mut composer), ("… line 2".to_string(), 5));
        for _ in 0..2 {
            press(&mut composer, KeyCode::Down);
        }
        assert_eq!(view(&mut composer), ("… line 4".to_string(), 5));
        composer.scroll_by(width, height, -10);
        assert_eq!(view(&mut composer), ("❯ line 0".to_string(), 5));
    }

    #[test]
    #[ignore]
    fn measure_paste_cost() {
        use std::time::Instant;
        for (label, text) in [
            ("single-line-10k", "x".repeat(10_000)),
            ("single-line-100k", "x".repeat(100_000)),
            (
                "multi-line-100k",
                "let value = compute(input);\n".repeat(3_600),
            ),
        ] {
            let t0 = Instant::now();
            let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
            composer.insert_str(&text);
            let paste_ms = t0.elapsed().as_secs_f64() * 1e3;
            std::hint::black_box(composer.text());
            println!("{label}: paste {paste_ms:.3} ms");
        }
    }

    #[test]
    #[ignore]
    fn measure_wrap_cost_per_frame() {
        use std::time::Instant;
        for (label, text) in [
            (
                "one-line-prompt",
                "explain the ledger reconciliation".to_string(),
            ),
            (
                "paste-10k",
                "let value = compute(input, &config).unwrap_or_default();\n".repeat(180),
            ),
            (
                "paste-100k",
                "let value = compute(input, &config).unwrap_or_default();\n".repeat(1800),
            ),
        ] {
            let mut composer = Composer::new(&std::env::temp_dir(), &std::env::temp_dir());
            composer.insert_str(&text);
            let frame = |c: &mut Composer| {
                std::hint::black_box(c.height(80));
                std::hint::black_box(c.render(80, 6));
            };
            frame(&mut composer);

            let t0 = Instant::now();
            for _ in 0..200 {
                frame(&mut composer);
            }
            let cached_us = t0.elapsed().as_secs_f64() * 1e6 / 200.0;

            let arrow = KeyEvent::new(KeyCode::Left, KeyModifiers::NONE);
            let t0 = Instant::now();
            for _ in 0..50 {
                composer.handle_key(arrow);
                frame(&mut composer);
            }
            let move_us = t0.elapsed().as_secs_f64() * 1e6 / 50.0;

            let key = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
            let t0 = Instant::now();
            for _ in 0..50 {
                composer.handle_key(key);
                frame(&mut composer);
            }
            let edit_us = t0.elapsed().as_secs_f64() * 1e6 / 50.0;

            eprintln!(
                "MEASURE {label} bytes={} cached_frame_us={cached_us:.1} frame_after_cursor_move_us={move_us:.1} frame_after_edit_us={edit_us:.1}",
                text.len(),
            );
        }
    }
}
