use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;
use crate::ui::text::{
    ascii_wrap_cut, indent_cells, indent_span, is_printable_ascii, push_indent_spans, rail_of, Rail,
};
use crate::ui::transcript::{hanging_indent, wrap_lines};

pub const FENCE_LABEL: Style = Style::new().fg(theme::DIM);
const RULE_LINE: &str = "────────────────────────";
pub(crate) const KEEP_ROWS: usize = 1_024;

#[derive(Default)]
pub struct LineState {
    in_fence: bool,
    /// The cells of the line before, when it is drawn last and could be the head of a table.
    head: Option<Vec<String>>,
    table: Option<Table>,
}

#[derive(Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

/// A table being drawn: its rows as written, and the width each column needs.
struct Table {
    /// Where its head is among the lines drawn.
    first: usize,
    align: Vec<Align>,
    rows: Vec<Vec<String>>,
    widths: Vec<usize>,
}

/// The cells of a table's row: `raw` split at each `|` no backslash escapes, without the row's own edges.
fn cells(raw: &str) -> Option<Vec<String>> {
    let t = raw.trim();
    if !t.contains('|') {
        return None;
    }
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = match t.strip_suffix('|') {
        Some(rest) if !rest.ends_with('\\') => rest,
        _ => t,
    };
    let (mut out, mut cs) = (vec![String::new()], t.chars().peekable());
    while let Some(c) = cs.next() {
        match c {
            '\\' if cs.peek() == Some(&'|') => {
                cs.next();
                out.last_mut()?.push('|');
            }
            '|' => out.push(String::new()),
            c => out.last_mut()?.push(c),
        }
    }
    Some(out.iter().map(|c| c.trim().to_owned()).collect())
}

/// How each column is set, when `row` is the row that rules off a table's head.
fn ruled(row: &[String]) -> Option<Vec<Align>> {
    row.iter()
        .map(|c| {
            let (left, right) = (c.starts_with(':'), c.len() > 1 && c.ends_with(':'));
            let dashes = &c[usize::from(left)..c.len() - usize::from(right)];
            (!dashes.is_empty() && dashes.bytes().all(|b| b == b'-')).then_some(
                match (left, right) {
                    (true, true) => Align::Center,
                    (false, true) => Align::Right,
                    _ => Align::Left,
                },
            )
        })
        .collect()
}

/// The most columns a table is set in, the widest a column is made for its cells, the longest a
/// row can be, and how many rows are kept to be lined up again. Past them text is drawn as it is
/// written or runs over its column, so what a table holds in memory and costs to draw is bounded
/// by what the reply wrote.
const MAX_COLUMNS: usize = 32;
const MAX_COLUMN_WIDTH: usize = 64;
const MAX_ROW_BYTES: usize = 4_096;
const ALIGNED_ROWS: usize = 256;

/// The cells of `raw` when it can be a row of a table: it has a `|` in it, and it is not the
/// start of another kind of block. A line that begins with `|` is a row whatever follows.
fn row_cells(raw: &str) -> Option<Vec<String>> {
    let t = raw.trim_start();
    let hashes = t.bytes().take_while(|&b| b == b'#').count();
    let heading = (1..=6).contains(&hashes) && t.as_bytes().get(hashes) == Some(&b' ');
    let block = heading || ["```", "> ", "- ", "* "].iter().any(|p| t.starts_with(p));
    if raw.len() > MAX_ROW_BYTES || (block && !t.starts_with('|')) {
        return None;
    }
    cells(raw).filter(|row| row.len() <= MAX_COLUMNS)
}

fn cell_width(cell: &str) -> usize {
    inline(cell, Style::new())
        .iter()
        .map(|s| crate::ui::text::width(&s.content))
        .sum()
}

impl Table {
    /// The width of each column once `row` is in the table.
    fn widths_with(&self, row: &[String]) -> Vec<usize> {
        let mut widths = self.widths.clone();
        widths.resize(widths.len().max(row.len()), 0);
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell_width(cell).min(MAX_COLUMN_WIDTH));
        }
        widths
    }

    /// Takes a row in, and says whether the rows before it must be drawn again to line up with it.
    /// A row past the ones kept is set in the columns there are and widens none.
    fn add(&mut self, row: &[String]) -> bool {
        if self.rows.len() >= ALIGNED_ROWS {
            return false;
        }
        let widths = self.widths_with(row);
        let widened = widths != self.widths;
        self.align.resize(widths.len(), Align::Left);
        self.widths = widths;
        self.rows.push(row.to_vec());
        widened
    }

    fn row(&self, row: &[String], widths: &[usize], head: bool) -> Line<'static> {
        let base = if head { theme::ACCENT_BOLD } else { Style::new() };
        // A row has the head's columns, and any more only where it has a cell for them.
        let columns = self.rows.first().map_or(0, Vec::len).max(row.len());
        let mut spans = Vec::with_capacity(3 * columns);
        for (i, &w) in widths.iter().enumerate().take(columns) {
            if i > 0 {
                spans.push(Span::styled(" │ ", Style::new().fg(theme::DIM)));
            }
            let cell = row.get(i).map_or("", String::as_str);
            let pad = w.saturating_sub(cell_width(cell));
            let left = match self.align.get(i) {
                Some(Align::Right) => pad,
                Some(Align::Center) => pad / 2,
                _ => 0,
            };
            if left > 0 {
                spans.push(Span::raw(" ".repeat(left)));
            }
            spans.extend(inline(cell, base));
            if pad > left && i + 1 < columns {
                spans.push(Span::raw(" ".repeat(pad - left)));
            }
        }
        // A row ends with its last mark: it carries no spaces after it.
        while let Some(last) = spans.last_mut() {
            let kept = last.content.trim_end_matches(' ').len();
            if kept > 0 && kept == last.content.len() {
                break;
            }
            if kept == 0 {
                spans.pop();
            } else {
                last.content.to_mut().truncate(kept);
            }
        }
        Line::from(spans)
    }

    fn rule(&self) -> Line<'static> {
        let bars: Vec<String> = self.widths.iter().map(|&w| "─".repeat(w.max(1))).collect();
        Line::from(Span::styled(bars.join("─┼─"), Style::new().fg(theme::DIM)))
    }

    /// Draws every row again over the lines the table has in `out`.
    fn redraw(&self, out: &mut [Line<'static>]) {
        for (i, row) in self.rows.iter().enumerate() {
            out[self.first + i + usize::from(i > 0)] = self.row(row, &self.widths, i == 0);
        }
        out[self.first + 1] = self.rule();
    }
}

impl LineState {
    /// The line `raw` draws as while it is still being written, and whether it is a table's row.
    /// Nothing drawn before it changes: a row wider than its columns lines up once it ends.
    pub fn preview(&self, raw: &str) -> (Option<Line<'static>>, bool) {
        if let (false, Some(table), Some(row)) = (self.in_fence, &self.table, row_cells(raw)) {
            return (Some(table.row(&row, &table.widths_with(&row), false)), true);
        }
        let mut alone = LineState {
            in_fence: self.in_fence,
            ..Self::default()
        };
        (render_line(raw, &mut alone), false)
    }
}

/// Draws `raw` after the lines in `out`, and gives the first line it wrote. That is the new line,
/// or an earlier one: a row that widens a column of its table has the table's rows drawn again.
pub fn push_line(raw: &str, st: &mut LineState, out: &mut Vec<Line<'static>>) -> usize {
    let at = out.len();
    let row = if st.in_fence { None } else { row_cells(raw) };
    match (&mut st.table, row) {
        (Some(table), Some(row)) => {
            out.push(Line::default());
            if table.add(&row) {
                table.redraw(out);
                return table.first;
            }
            out[at] = table.row(&row, &table.widths_with(&row), false);
            return at;
        }
        (None, Some(row)) => {
            let head = st.head.take().filter(|h| h.len() == row.len() && at > 0);
            if let (Some(head), Some(align)) = (head, ruled(&row)) {
                let mut table = Table {
                    first: at - 1,
                    align,
                    rows: Vec::new(),
                    widths: Vec::new(),
                };
                table.add(&head);
                out.push(Line::default());
                table.redraw(out);
                st.table = Some(table);
                return at - 1;
            }
        }
        _ => {}
    }
    (st.table, st.head) = (None, None);
    let fenced = st.in_fence;
    if let Some(line) = render_line(raw, st) {
        st.head = (!fenced && !st.in_fence).then(|| row_cells(raw)).flatten();
        out.push(line);
    }
    at
}

pub fn render_line(raw: &str, st: &mut LineState) -> Option<Line<'static>> {
    let (trimmed, dim) = (raw.trim_start(), Style::new().fg(theme::DIM));
    let rail = |s: String, style| {
        Some(Line::from(vec![
            Span::styled("│ ", dim),
            Span::styled(s, style),
        ]))
    };
    if let Some(info) = trimmed.strip_prefix("```") {
        st.in_fence = !st.in_fence;
        return rail(
            info.split_whitespace()
                .next()
                .filter(|_| st.in_fence)?
                .to_owned(),
            FENCE_LABEL,
        );
    }
    if st.in_fence {
        return rail(raw.to_owned(), Style::new().fg(theme::CODE));
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        return Some(Line::from(Span::styled(
            trimmed[hashes + 1..].to_owned(),
            theme::ACCENT_BOLD,
        )));
    }
    if matches!(trimmed, "---" | "***") {
        return Some(Line::from(Span::styled(RULE_LINE, dim)));
    }
    if let Some(rest) = trimmed.strip_prefix("> ") {
        let mut spans = vec![Span::styled("▎", dim)];
        spans.extend(inline(rest, theme::DIM_ITALIC));
        return Some(Line::from(spans));
    }
    let indent = indent_cells(&raw[..raw.len() - trimmed.len()]);
    let (bullet, body) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .map_or((false, trimmed), |r| (true, r));
    if !bullet && indent == 0 {
        return Some(Line::from(inline(body, Style::new())));
    }
    let mut spans = Vec::with_capacity(2 + usize::from(bullet));
    spans.push(indent_span(indent));
    if bullet {
        spans.push(Span::styled("• ", Style::new().fg(theme::ACCENT)));
    }
    spans.extend(inline(body, Style::new()));
    Some(Line::from(spans))
}

pub fn render(text: &str) -> Vec<Line<'static>> {
    let (mut st, mut out) = (LineState::default(), Vec::new());
    for raw in text.lines() {
        push_line(raw, &mut st, &mut out);
    }
    out
}

#[derive(Default)]
pub struct StreamingMarkdown {
    width: u16,
    text_len: usize,
    committed_bytes: usize,
    committed_hash: u64,
    partial_hash: u64,
    state: LineState,
    complete_md: Vec<Line<'static>>,
    ends: Vec<usize>,
    kept: usize,
    complete_wrapped: Vec<Line<'static>>,
    view_from: usize,
    view: Vec<Line<'static>>,
    partial_wrapped: Vec<Line<'static>>,
    grow: Option<Grow>,
}

#[inline]
fn hash_bytes(b: &[u8]) -> u64 {
    let mix = |h: u64, v: u64| (h ^ v).rotate_left(27).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut h = (b.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
    let (chunks, rem) = b.as_chunks::<8>();
    for c in chunks {
        h = mix(h, u64::from_le_bytes(*c));
    }
    if !rem.is_empty() {
        h = mix(h, rem.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)));
    }
    h ^ (h >> 31)
}

#[inline]
fn partial_hash(b: &[u8]) -> u64 {
    if b.len() <= 4_096 {
        return hash_bytes(b);
    }
    let mut h = (hash_bytes(&b[..64]) ^ b.len() as u64)
        .rotate_left(27)
        .wrapping_mul(0xbf58_476d_1ce4_e5b9);
    for i in (64..=b.len() - 72).step_by((b.len() / 16).max(8)) {
        let w = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        h = (h ^ w).rotate_left(27).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    }
    (h ^ hash_bytes(&b[b.len() - 64..])) ^ (h >> 31)
}

#[cfg(test)]
thread_local! {
    pub(crate) static KEEP_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub(crate) static GROWN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy)]
struct Grow(usize, Style, usize, Option<Rail>, bool);

impl Grow {
    fn of(
        partial: &str,
        line: &Line<'static>,
        rows: usize,
        width: u16,
        fence: bool,
    ) -> Option<Self> {
        if rows < 2 || !partial.ends_with(|c: char| c.is_ascii()) {
            return None;
        }
        let t = partial.trim_start();
        let settled = if fence {
            t.bytes().take(3).any(|b| b != b'`')
        } else {
            !partial.contains(['`', '*'])
                && !t.bytes().all(|b| b == b'#')
                && !matches!(t, "-" | "--" | "---" | ">")
        };
        let (content, head) = line.spans.split_last()?;
        let at = partial.len().checked_sub(content.content.len())?;
        if !settled || partial.get(at..)? != content.content {
            return None;
        }
        let mut probe: String = head.iter().map(|s| s.content.as_ref()).collect();
        probe.push_str(content.content.get(..64).unwrap_or(&content.content));
        let rest = probe.trim_start_matches([' ', '\t']);
        let mut cs = rest.chars();
        let ok = match (cs.next(), cs.next()) {
            (Some('│'), Some(' ')) => cs.as_str().bytes().any(|b| !matches!(b, b' ' | b'\t')),
            (Some(d), Some(_)) if d.is_ascii_digit() => {
                rest.len() >= rest.bytes().take_while(u8::is_ascii_digit).count() + 2
            }
            (_, second) => second.is_some(),
        };
        let rail = rail_of(line);
        ok.then(|| {
            Self(
                at,
                content.style,
                hanging_indent(&probe, width.max(8) as usize),
                rail,
                fence,
            )
        })
    }
}

impl StreamingMarkdown {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn text_len(&self) -> usize {
        self.text_len
    }
    fn row_of(&self, line: usize) -> usize {
        line.checked_sub(1).map_or(0, |i| self.ends[i])
    }
    pub fn rows(&self) -> (usize, &[Line<'static>]) {
        (self.row_of(self.ends.len()), &self.partial_wrapped)
    }
    #[cfg(test)]
    pub fn held_rows(&self) -> usize {
        self.complete_wrapped.len() + self.view.len()
    }

    pub fn rows_in(&mut self, from: usize, to: usize) -> impl Iterator<Item = &Line<'static>> {
        let (complete, partial) = (self.rows().0, self.partial_wrapped.len());
        let (lo, hi) = (from.min(complete), to.max(from).min(complete));
        let (kept_at, view_at) = (self.row_of(self.kept), self.row_of(self.view_from));
        let need_to = hi.min(kept_at);
        if lo < need_to && !(lo >= view_at && need_to <= view_at + self.view.len()) {
            let m = need_to - lo;
            let first = self.ends.partition_point(|&e| e <= lo.saturating_sub(m));
            let last = (self.ends.partition_point(|&e| e < need_to + m) + 1).min(self.kept);
            self.view = wrap_lines(&self.complete_md[first..last.max(first)], self.width);
            self.view_from = first;
        }
        let vat = self.row_of(self.view_from);
        let in_view = self
            .view
            .get(lo.saturating_sub(vat)..need_to.min(vat + self.view.len()).saturating_sub(vat))
            .unwrap_or_default();
        let held = lo.max(kept_at) - kept_at..hi.max(kept_at) - kept_at;
        let at = |r: usize| r.saturating_sub(complete).min(partial);
        in_view
            .iter()
            .chain(self.complete_wrapped.get(held).unwrap_or_default())
            .chain(&self.partial_wrapped[at(from)..at(to).max(at(from))])
    }

    /// Takes in the lines of `text` that have ended. Gives whether the width changed, how much was
    /// taken in before, and the first line drawn before that this call drew again.
    fn sync_committed(&mut self, text: &str, width: Option<u16>) -> (bool, usize, usize) {
        let (cb, tl, b) = (self.committed_bytes, self.text_len, text.as_bytes());
        let same = text.len() >= tl
            && text.is_char_boundary(cb)
            && text.is_char_boundary(tl)
            && (cb == 0 || (b[cb - 1] == b'\n' && hash_bytes(&b[..cb]) == self.committed_hash))
            && (tl == cb || partial_hash(&b[cb..tl]) == self.partial_hash);
        if !same {
            self.clear();
        }
        let width_changed = width.is_some_and(|w| w != self.width);
        if let Some(w) = width {
            self.width = w;
        }
        let (committed, scanned) = (
            self.committed_bytes,
            self.text_len.max(self.committed_bytes),
        );
        let mut redrawn = usize::MAX;
        if let Some(nl) = text[scanned..].rfind('\n') {
            let end = scanned + nl + 1;
            for raw in text[committed..end].split_inclusive('\n') {
                let line = raw
                    .strip_suffix('\n')
                    .map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
                redrawn = redrawn.min(push_line(line, &mut self.state, &mut self.complete_md));
            }
            self.committed_bytes = end;
        }
        (width_changed, committed, redrawn)
    }

    pub fn update(&mut self, text: &str, width: u16) {
        let (width_changed, committed, redrawn) = self.sync_committed(text, Some(width));
        // A table's rows drawn again are wrapped again; the rows held before them stay.
        let held_from = redrawn >= self.kept && redrawn < self.ends.len();
        if held_from {
            let rows = self.row_of(redrawn) - self.row_of(self.kept);
            self.complete_wrapped.truncate(rows);
            self.ends.truncate(redrawn);
        }
        if width_changed || (redrawn < self.ends.len() && !held_from) {
            (self.kept, self.view_from) = (0, 0);
            self.complete_wrapped.clear();
            self.view.clear();
            self.ends.clear();
        }
        let keep = KEEP_ROWS;
        #[cfg(test)]
        let keep = KEEP_OVERRIDE.with(std::cell::Cell::get).unwrap_or(keep);
        while let Some(line) = self.complete_md.get(self.ends.len()) {
            let rows = wrap_lines(std::slice::from_ref(line), width);
            self.ends.push(self.row_of(self.ends.len()) + rows.len());
            self.complete_wrapped.extend(rows);
            if self.complete_wrapped.len() > 2 * keep {
                let (first, held) = (self.row_of(self.kept), self.complete_wrapped.len());
                self.kept += self.ends[self.kept..].partition_point(|&e| e - first <= held - keep);
                self.complete_wrapped
                    .drain(..self.row_of(self.kept) - first);
            }
        }
        if width_changed || committed != self.committed_bytes || !self.grow_partial(text) {
            self.partial_wrapped.clear();
            self.grow = None;
            let partial = &text[self.committed_bytes..];
            if !partial.is_empty() {
                if let (Some(line), row) = self.state.preview(partial) {
                    self.partial_wrapped = wrap_lines(std::slice::from_ref(&line), width);
                    // A table's row is set in columns: it does not grow at its end.
                    self.grow = Grow::of(
                        partial,
                        &line,
                        self.partial_wrapped.len(),
                        width,
                        self.state.in_fence,
                    )
                    .filter(|_| !row);
                }
            }
        }
        let (b, cb) = (text.as_bytes(), self.committed_bytes);
        if cb != committed {
            self.committed_hash = if cb == 0 { 0 } else { hash_bytes(&b[..cb]) };
        }
        self.text_len = text.len();
        self.partial_hash = if self.text_len > cb {
            partial_hash(&b[cb..self.text_len])
        } else {
            0
        };
    }

    fn grow_partial(&mut self, text: &str) -> bool {
        let Some(Grow(at, style, indent, rail, fence)) = self.grow else {
            return false;
        };
        let (partial, old_end) = (
            &text[self.committed_bytes..],
            self.text_len - self.committed_bytes,
        );
        let added = &partial.as_bytes()[old_end..];
        if !is_printable_ascii(added) || (!fence && memchr::memchr2(b'`', b'*', added).is_some()) {
            return false;
        }
        if !fence && link_may_have_ended(partial.as_bytes(), added.len()) {
            return false;
        }
        let railed = rail.is_some_and(|(mark, _)| indent >= mark.chars().count());
        let ins = usize::from(indent > 0) + usize::from(railed);
        let Some(last) = self.partial_wrapped.last() else {
            return false;
        };
        let [row] = &last.spans[ins.min(last.spans.len())..] else {
            return false;
        };
        let Some(start) = old_end.checked_sub(row.content.len()).filter(|&s| s >= at) else {
            return false;
        };
        let region = &partial.as_bytes()[start..old_end];
        if row.style != style || region != row.content.as_bytes() || !is_printable_ascii(region) {
            return false;
        }
        self.partial_wrapped.pop();
        let (bytes, avail, mut from) = (
            partial.as_bytes(),
            self.width.max(8) as usize - indent,
            start,
        );
        while from < bytes.len() {
            let cut = ascii_wrap_cut(bytes, from, avail);
            let mut spans = Vec::with_capacity(ins + 1);
            push_indent_spans(&mut spans, indent, rail);
            spans.push(Span::styled(partial[from..cut].to_owned(), style));
            self.partial_wrapped.push(Line::from(spans));
            from = cut;
        }
        #[cfg(test)]
        GROWN.with(|n| n.set(n.get() + 1));
        true
    }

    pub fn finish(&mut self, text: &str) -> Vec<Line<'static>> {
        self.sync_committed(text, None);
        let partial = &text[self.committed_bytes..];
        if !partial.is_empty() {
            push_line(partial, &mut self.state, &mut self.complete_md);
        }
        let finished = std::mem::take(&mut self.complete_md);
        self.clear();
        finished
    }

    #[cfg(test)]
    pub fn copy_into(&mut self, out: &mut Vec<Line<'static>>) {
        out.clear();
        out.extend(self.rows_in(0, usize::MAX).cloned());
    }
}

/// The most bytes a link runs from its `[` to its `)`. A bracket further back than this from the
/// end of a line that is still arriving can no longer start a link.
const MAX_LINK: usize = 2_048;

/// What a backtick or an asterisk at the start of `rest` begins.
enum Mark {
    /// A run of them that is left as written, and how long it is.
    Run(usize),
    /// A span that runs to its closing mark: how many bytes of mark each end has that are not
    /// drawn, and how long the whole span is.
    Span(usize, usize),
    /// Nothing: no mark closes it.
    Open,
}

fn mark_at(rest: &str) -> Mark {
    let bytes = rest.as_bytes();
    if bytes.starts_with(b"``") || bytes.starts_with(b"****") {
        return Mark::Run(bytes.iter().take_while(|&&b| b == bytes[0]).count());
    }
    let (delim, strip) = match (bytes[0], bytes.get(1)) {
        (b'`', _) => ("`", 0),
        (_, Some(b'*')) => ("**", 2),
        _ => ("*", 1),
    };
    let d = delim.len();
    let close = rest[d..].find(delim).filter(|&e| e > 0);
    close.map_or(Mark::Open, |e| Mark::Span(strip, 2 * d + e))
}

/// The links written `[label](target)` in `text`: where the `[`, the `]` and the `)` of each
/// are, in the order they start. Brackets pair as they nest, and so do the parentheses of a
/// target, so a label and an address can each hold a pair of their own. A span of code or of
/// emphasis is passed over by the rule it is drawn with, and a target is one unbroken word.
/// One pass, whatever the text holds.
fn links(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let (mut open, mut parens, mut found) = (Vec::new(), Vec::new(), Vec::new());
    // Each label's `]` and `[`, in the order the `]` are met.
    let mut labels = Vec::<(usize, usize)>::new();
    // Whether an address is being read: the outermost open parenthesis follows a label.
    let mut address = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // An address is read as it is written: a mark inside one is part of it.
            b'`' | b'*' if !address => match mark_at(&text[i..]) {
                Mark::Run(len) => {
                    i += len;
                    continue;
                }
                Mark::Span(_, len) => {
                    parens.clear();
                    i += len;
                    continue;
                }
                Mark::Open => {}
            },
            b'[' => open.push(i),
            b']' => labels.extend(open.pop().map(|start| (i, start))),
            b'(' => {
                address |= parens.is_empty() && i > 0 && labels.last().is_some_and(|l| l.0 == i - 1);
                parens.push(i);
            }
            b')' => {
                let label = parens.pop().filter(|&p| p > 0 && i > p + 1).and_then(|p| {
                    let k = labels.binary_search_by_key(&(p - 1), |l| l.0).ok()?;
                    Some((labels[k].1, p - 1))
                });
                found.extend(label.filter(|l| i - l.0 <= MAX_LINK).map(|(start, close)| (start, close, i)));
                address &= !parens.is_empty();
            }
            // A space ends every address that is still open: one that is not ASCII too.
            b if b.is_ascii_whitespace() => (parens.clear(), address = false).0,
            0xc2.. if text[i..].starts_with(char::is_whitespace) => (parens.clear(), address = false).0,
            _ => {}
        }
        i += 1;
    }
    found.sort_unstable();
    found
}

/// Whether the bytes just added to the end of `line` could have finished a link. A link ends at
/// a `)` that follows its `](` by no more than a link can run, and until one ends, every bracket
/// in the line is drawn as text; so a line that is still arriving is drawn again in full only
/// when this says so, and otherwise grows by its last row.
fn link_may_have_ended(line: &[u8], added: usize) -> bool {
    let (new, from) = (line.len() - added, line.len().saturating_sub(added + MAX_LINK));
    memchr::memchr(b')', &line[new..]).is_some() && memchr::memmem::find(&line[from..], b"](").is_some()
}

/// A link as it is read: its label underlined, then where it leads, in full, so that what is
/// underlined never hides the address it goes to. A link that is its own label is shown once.
fn push_link(spans: &mut Vec<Span<'static>>, label: &str, target: &str, base: Style) {
    let under = base.add_modifier(Modifier::UNDERLINED);
    if label.is_empty() || label == target {
        spans.push(Span::styled(target.to_owned(), under));
    } else {
        spans.extend(inline(label, under));
        spans.push(Span::styled(format!(" ({target})"), base.fg(theme::DIM)));
    }
}

fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let bytes = text.as_bytes();
    // A line with no `](` in it holds no link, and its brackets are text like any other.
    let found = if text.contains("](") { links(text) } else { Vec::new() };
    let mark = |from: usize| {
        let rest = &text[from..];
        let at = if found.is_empty() { rest.find(['`', '*']) } else { rest.find(['`', '*', '[']) };
        at.map(|at| from + at)
    };
    let Some(mut i) = mark(0) else {
        return vec![Span::styled(text.to_owned(), base)];
    };
    let (mut spans, mut plain_start) = (Vec::new(), 0);
    loop {
        if bytes[i] == b'[' {
            if let Ok(k) = found.binary_search_by_key(&i, |link| link.0) {
                let (_, close, end) = found[k];
                // An image is a link with a `!` before it.
                let lead = i - usize::from(i > plain_start && bytes[i - 1] == b'!');
                if plain_start < lead {
                    spans.push(Span::styled(text[plain_start..lead].to_owned(), base));
                }
                push_link(&mut spans, &text[i + 1..close], &text[close + 2..end], base);
                (i, plain_start) = (end + 1, end + 1);
            } else {
                i += 1;
            }
        } else {
            match mark_at(&text[i..]) {
                Mark::Run(len) => i += len,
                Mark::Span(strip, len) => {
                    let style = match (bytes[i], strip) {
                        (b'`', _) => base.fg(theme::CODE),
                        (_, 2) => base.add_modifier(Modifier::BOLD),
                        _ => base.add_modifier(Modifier::ITALIC),
                    };
                    if plain_start < i {
                        spans.push(Span::styled(text[plain_start..i].to_owned(), base));
                    }
                    let next = i + len;
                    let inner = &text[i + strip..next - strip];
                    if strip > 0 && inner.contains("](") {
                        // A link in bold or in italics is still a link.
                        spans.extend(inline(inner, style));
                    } else {
                        spans.push(Span::styled(inner.to_owned(), style));
                    }
                    (i, plain_start) = (next, next);
                }
                Mark::Open => i += 1,
            }
        }
        let Some(next) = mark(i) else {
            break;
        };
        i = next;
    }
    if plain_start < text.len() {
        spans.push(Span::styled(text[plain_start..].to_owned(), base));
    }
    spans
}

#[cfg(test)]
pub(crate) mod stream_reference;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::text::TAB_WIDTH;

    fn plain(ls: &[Line]) -> Vec<String> { ls.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect() }
    fn sig(ls: &[Line]) -> Vec<Vec<(String, Style)>> { ls.iter().map(|l| l.spans.iter().map(|s| (s.content.to_string(), s.style)).collect()).collect() }

    #[test]
    fn markdown_blocks_streaming_chunks_resize_and_finish() {
        assert_eq!(
            plain(&render("# Title\n###### Six\n####### Seven\n- item\n---\n```rust ignore\nfn a() {}\n```\n```\nplain\n```\ndone")),
            ["Title", "Six", "####### Seven", "• item", &"─".repeat(24), "│ rust", "│ fn a() {}", "│ plain", "done"]
        );
        let tab = " ".repeat(TAB_WIDTH);
        assert_eq!(plain(&render("\tpara\n\t- item\n \tmixed")), [format!("{tab}para"), format!("{tab}• item"), format!(" {tab}mixed")]);
        let spans = inline("*a* and **bold** then 2 ** 3 and `code`", Style::default());
        assert_eq!(spans.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["a", " and ", "bold", " then 2 ** 3 and ", "`code`"]);
        assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC) && spans[2].style.add_modifier.contains(Modifier::BOLD));

        for text in [
            "> a quote long enough to run over two rows and then a third one\nafter\n",
            "See [the spec](https://example.com/spec) and [`a.rs`](src/a.rs), **[bold](b)** then [not one] (x).\n> quoted [link](https://example.com/a/long/path) that wraps\n",
            "a\r\nb\r\n",
            "# T\n\n- a\n- b\n\n**bold** `code` *it* 漢字 🦀\n",
            "intro\n```rust\nfn main() {\n    let v = f(x, y);\n}\n```\ntail wraps here\n",
            "```\nplain\n```\n\tTab `c`\n> quote wraps\n",
            "before\n| a | b |\n|---|--:|\n| 1 | 2 |\n| a much wider cell | **3** |\n| x |\nafter | not a row of it\n",
        ] {
            let batch = wrap_lines(&render(text), 30);
            for ch in [1usize, 5, text.len()] {
                let (mut sm, mut end, mut out) = (StreamingMarkdown::default(), 0, Vec::new());
                while end < text.len() {
                    let mut next = (end + ch.max(1)).min(text.len());
                    while !text.is_char_boundary(next) { next += 1; }
                    sm.update(&text[..next], 30);
                    end = next;
                }
                sm.copy_into(&mut out);
                assert_eq!(sig(&out), sig(&batch));
            }
        }
        let mut sm = StreamingMarkdown::default();
        let mut out = Vec::new();
        sm.update("first\npart", 40);
        sm.update("first\npart2\nnext", 40);
        assert_eq!((sm.rows().0, sm.rows().1.len()), (2, 1));
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("first\npart2\nnext"), 40)));
        let complete = "intro\n```rust\nfn main() {\n    x();\n}\n```\nend";
        let mut sm2 = StreamingMarkdown::default();
        sm2.update(&complete[..complete.find("x()").unwrap()], 80);
        sm2.update(&complete[..complete.find("x()").unwrap()], 24);
        assert_eq!(sig(&sm2.finish(complete)), sig(&render(complete)));
        assert_eq!(sm2.text_len(), 0);
        sm2.update("longer text\nwith two lines\n", 40);
        assert_eq!(plain(&sm2.finish("short")), ["short"]);
        sm2.clear();
        assert_eq!(sm2.text_len(), 0);
    }

    /// A table is set in columns as wide as their widest cell, in whatever pieces it arrives.
    #[test]
    fn a_table_is_set_in_columns_and_lines_up_as_its_rows_arrive() {
        let text = "Results:\n\n| Case | Before | After |\n| --- | :---: | ---: |\n| empty buffer | panic | `None` |\n| one \\| two | **ok** | 1 | extra |\n|short|\n\ndone\n";
        assert_eq!(
            plain(&render(text)),
            [
                "Results:",
                "",
                "Case         │ Before │  After",
                "─────────────┼────────┼────────┼──────",
                "empty buffer │ panic  │ `None`",
                "one | two    │   ok   │      1 │ extra",
                "short        │        │",
                "",
                "done",
            ]
        );
        let head = &render(text)[2];
        assert!(head.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(head.spans.iter().any(|s| s.content == " │ " && s.style.fg == Some(theme::DIM)));
        // Rows of cells are a table only under a row that rules off its head with as many cells.
        assert_eq!(plain(&render("a | b\nc | d\n")), ["a | b", "c | d"]);
        assert_eq!(plain(&render("a | b\n---\n")), ["a | b", &"─".repeat(24)]);
        assert_eq!(plain(&render("a | b\n|---|\n")), ["a | b", "|---|"]);
        assert_eq!(plain(&render("- a | b\n|---|---|\n")), ["• a | b", "|---|---|"]);
        // A head whose first cell is bold, italic or code is a head, with or without the outer pipes.
        assert_eq!(plain(&render("**Case** | `b`\n--- | ---\n*x* | 1\n")), ["Case │ `b`", "─────┼────", "x    │ 1"]);
        // A table ends where another block starts, even one with a pipe in it.
        assert_eq!(
            plain(&render("| a | b |\n|---|---|\n| 1 | 2 |\n# Compare a | b\n```sh | x\necho 1 | wc\n```\nafter\n")),
            ["a │ b", "──┼──", "1 │ 2", "Compare a | b", "│ sh", "│ echo 1 | wc", "after"]
        );
        // What a table costs is bounded by what was written: a huge cell pads no other row past a
        // column's most, a row with too many cells or too long is not set in columns, and rows
        // past the ones kept widen nothing.
        let huge = format!("| h | t |\n|---|---|\n| {} | 1 |\n| s | 2 |\n", "w".repeat(300));
        let drawn = plain(&render(&huge));
        assert_eq!(drawn[2..], [format!("{} │ 1", "w".repeat(300)), format!("s{} │ 2", " ".repeat(MAX_COLUMN_WIDTH - 1))]);
        let long = format!("| h | t |\n|---|---|\n| {} | 1 |\n| s | 2 |\n", "w".repeat(MAX_ROW_BYTES));
        assert_eq!(plain(&render(&long))[3..], ["| s | 2 |"]);
        let wide = format!("| a | b |\n|---|---|\n{}\n| 1 | 2 |\n", "| x ".repeat(MAX_COLUMNS + 1));
        assert_eq!(plain(&render(&wide))[2..], ["| x ".repeat(MAX_COLUMNS + 1), "| 1 | 2 |".to_owned()]);
        let many: String = std::iter::once("| a | b |\n|---|---|\n".to_owned()).chain((0..ALIGNED_ROWS + 3).map(|n| format!("| {} | y |\n", "x".repeat(1 + n / ALIGNED_ROWS * 9)))).collect();
        let drawn = plain(&render(&many));
        assert_eq!((drawn[2].as_str(), drawn[ALIGNED_ROWS + 3].as_str()), ("x │ y", "xxxxxxxxxx │ y"));
        assert_eq!(plain(&render("```\n| a |\n|---|\n```\n")), ["│ | a |", "│ |---|"]);
        // The row being written is set in the columns there are; it widens them when it ends.
        let mut sm = StreamingMarkdown::default();
        let mut out = Vec::new();
        sm.update("| a | b |\n|---|---|\n| 1 | 2 |\n| wider th", 40);
        sm.copy_into(&mut out);
        assert_eq!(plain(&out), ["a │ b", "──┼──", "1 │ 2", "wider th │"]);
        sm.update("| a | b |\n|---|---|\n| 1 | 2 |\n| wider than | 3 |\n", 40);
        sm.copy_into(&mut out);
        assert_eq!(plain(&out), ["a          │ b", "───────────┼──", "1          │ 2", "wider than │ 3"]);
        // Rows that are no longer held are wrapped again when a later row widens the table.
        KEEP_OVERRIDE.with(|k| k.set(Some(2)));
        let long: String = std::iter::once("| n | v |\n|---|---|\n".to_owned()).chain((0..40).map(|n| format!("| {n} | {} |\n", "x".repeat(n % 7)))).chain(["| the widest row of all | y |\n".to_owned()]).collect();
        let streams = |text: &str, chunks: &[usize]| {
            for &ch in chunks {
                let (mut sm, mut old, mut end) = (StreamingMarkdown::default(), stream_reference::OldStreamingMarkdown::default(), 0);
                while end < text.len() {
                    end = (end + ch).min(text.len());
                    sm.update(&text[..end], 30);
                    old.update(&text[..end], 30);
                    let (mut got, mut want) = (Vec::new(), Vec::new());
                    sm.copy_into(&mut got);
                    old.sync_into(&mut want, 0);
                    assert_eq!(sig(&got), sig(&want), "{ch} at {end}");
                }
                let mut out = Vec::new();
                sm.copy_into(&mut out);
                assert_eq!(sig(&out), sig(&wrap_lines(&render(text), 30)));
                assert_eq!(sig(&sm.finish(text)), sig(&render(text)));
            }
        };
        streams(&long, &[1, 7, 64, long.len()]);
        // The same holds, piece by piece, at each bound and where a table ends at another block:
        // a row with more cells than the head while it is still arriving, a heading and a code
        // block with a pipe right under a table, a row that grows past the longest a row can be,
        // and a row past the ones kept that has more cells than any before it.
        let more = "| a | b |\n|---|---|\n| 1 | 2 | 3 | 4 |\n| 5 |\n\nafter | this\n";
        let blocks = "| a | b |\n|---|---|\n| 1 | 2 |\n# Compare a | b\n| c | d |\n|---|---|\n| 3 | 4 |\n```sh | x\necho 1 | wc\n```\n| e | f |\n";
        let grown = format!("| a | b |\n|---|---|\n| 1 | 2 |\n| {} | 3 |\n| 4 | 5 |\n", "w ".repeat(MAX_ROW_BYTES / 2));
        let past: String = std::iter::once("| a | b |\n|---|---|\n".to_owned()).chain((0..ALIGNED_ROWS + 2).map(|n| format!("| {n} | y |\n"))).chain(["| a much wider cell | y | and | more | cells |\n".to_owned(), "| z | y |\n".to_owned()]).collect();
        for keep in [Some(2), None] {
            KEEP_OVERRIDE.with(|k| k.set(keep));
            streams(more, &[1, 5]);
            streams(blocks, &[1, 5]);
            streams(&grown, &[11, 997]);
            streams(&past, &[13, 509]);
        }
        KEEP_OVERRIDE.with(|k| k.set(None));
    }

    #[test]
    fn a_link_shows_where_it_leads_and_a_quote_keeps_its_bar_on_every_row() {
        let shown = |text: &str| inline(text, Style::new()).iter().map(|s| s.content.to_string()).collect::<Vec<_>>();
        let under = |s: &Span| s.style.add_modifier.contains(Modifier::UNDERLINED);
        // The label is underlined and the address follows it whole: what is underlined never hides where it goes.
        let spans = inline("See [the spec](https://example.com/spec) now", Style::new());
        assert_eq!(shown("See [the spec](https://example.com/spec) now"), ["See ", "the spec", " (https://example.com/spec)", " now"]);
        assert!(under(&spans[1]) && !under(&spans[0]) && !under(&spans[2]) && spans[2].style.fg == Some(theme::DIM));
        // A link that is its own label, or has none, is shown once. An image is a link.
        assert_eq!(shown("[src/a.rs](src/a.rs) and [](b.rs)"), ["src/a.rs", " and ", "b.rs"]);
        assert_eq!(shown("![a chart](chart.png)"), ["a chart", " (chart.png)"]);
        // Marks inside the label, and a link inside bold, are still drawn.
        assert_eq!(shown("[`a.rs` *x*](p)"), ["`a.rs`", " ", "x", " (p)"]);
        let bold = inline("**[t](u)** end", Style::new());
        assert_eq!(bold.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["t", " (u)", " end"]);
        assert!(under(&bold[0]) && bold[0].style.add_modifier.contains(Modifier::BOLD));
        // What is not a link is left as written: no address, an address with a space in it, text
        // in brackets, a link inside code, and one that has not finished arriving.
        for text in ["[a]()", "[a](b c)", "[a] (b)", "a[0](x", "[a](b", "[[a]", "]( )", "](a)", "[a](b\u{a0}c)"] {
            assert_eq!(shown(text), [text]);
        }
        assert_eq!(shown("`[a](b)`"), ["`[a](b)`"]);
        assert_eq!(shown("[a `b](c)` d"), ["[a ", "`b](c)`", " d"]);
        assert_eq!(shown("[a [b](c)"), ["[a ", "b", " (c)"]);
        // Brackets and parentheses pair as they nest: an address can hold a pair of its own, and
        // so can a label, in code or out of it.
        assert_eq!(shown("[src/foo(bar).rs](src/foo(bar).rs)"), ["src/foo(bar).rs"]);
        assert_eq!(shown("see [the page](https://example.com/a_(b)) (and more)"), ["see ", "the page", " (https://example.com/a_(b))", " (and more)"]);
        assert_eq!(shown("[read `a[0]`](guide.md)"), ["read ", "`a[0]`", " (guide.md)"]);
        assert_eq!(shown("[see [1]](notes.md)"), ["see [1]", " (notes.md)"]);
        // A link runs at most so far: past it, the text is left as written, and a line of very
        // many brackets costs one pass.
        let long = |n: usize| format!("[{}](u)", "x".repeat(n));
        assert_eq!(shown(&long(MAX_LINK - 4)).len(), 2);
        assert_eq!(shown(&long(MAX_LINK - 3)), [long(MAX_LINK - 3)]);
        // Where a mark before a link is left as written, the link after it is still one; where a
        // span holds what looks like a link's end, it is not.
        assert_eq!(shown("x ``` [a](b) `c`"), ["x ``` ", "a", " (b)", " ", "`c`"]);
        assert_eq!(shown("2 ** 3 [a](b)"), ["2 ** 3 ", "a", " (b)"]);
        assert_eq!(shown("[a *b](c)* d"), ["[a ", "b](c)", " d"]);
        assert_eq!(shown("[**bold** text](u)"), ["bold", " text", " (u)"]);
        // An address is read as it is written: its stars and backticks are part of it.
        assert_eq!(shown("[glob](src/*/test*.rs) *then*"), ["glob", " (src/*/test*.rs)", " ", "then"]);
        assert_eq!(shown("[a](b`c`d) and [e](f*g) *h*"), ["a", " (b`c`d)", " and ", "e", " (f*g)", " ", "h"]);
        assert_eq!(shown("[a](b *c* d) [e](f"), ["[a](b ", "c", " d) [e](f"]);
        // Addresses nested very deep, and far more brackets than could pair, cost one pass: a
        // pass for each of them would not end while this test is waited for.
        let nested = "[a](".repeat(100_000) + "x" + &")".repeat(100_000);
        let many = "[(".repeat(200_000) + "](u";
        let started = std::time::Instant::now();
        assert!(shown(&nested).concat().len() < nested.len());
        assert_eq!(shown(&many).concat().len(), many.len());
        println!("MEASURE a_link_shows_where_it_leads 800 KB of nested and unpaired marks drawn in {:?}", started.elapsed());
        // A line that is still arriving is drawn again in full only when a link may just have ended.
        for (line, added, ended) in [("a [b](c)", 1, true), ("a [b](c) d)", 3, true), ("a [b](c", 2, false), ("a (b) [c]", 9, false), ("a [b](c) and d", 5, false)] {
            assert_eq!(link_may_have_ended(line.as_bytes(), added), ended, "{line}");
        }
        assert!(!link_may_have_ended(format!("]({})", "x".repeat(MAX_LINK)).as_bytes(), 1));
        // Fed in pieces, a line with brackets in it is drawn at every step as it is when whole:
        // a label too long to be one, a long line of arrays, and links that do and do not end.
        let cited = format!("[{}](u) tail words here", "x y ".repeat(600));
        let arrays: String = (0..150).map(|i| format!("{{\"id\":{i},\"tags\":[\"QUJD\",\"RUZH\"]}},")).collect();
        let mixed = "start [a](b) then [c] (d) and [e](f)g h [i](https://example.com/a_(b)) j [k";
        for (text, pieces) in [(cited.as_str(), [1usize, 12, 97]), (arrays.as_str(), [5, 12, 97]), (mixed, [1, 2, 7])] {
            for ch in pieces {
                let (mut sm, mut old, mut end) = (StreamingMarkdown::default(), stream_reference::OldStreamingMarkdown::default(), 0);
                while end < text.len() {
                    end = (end + ch).min(text.len());
                    sm.update(&text[..end], 40);
                    old.update(&text[..end], 40);
                    let (mut got, mut want) = (Vec::new(), Vec::new());
                    sm.copy_into(&mut got);
                    old.sync_into(&mut want, 0);
                    assert_eq!(sig(&got), sig(&want), "{ch} at {end}");
                }
            }
        }
        // A quote's bar is on every row its line wraps onto, and the text lines up under itself.
        let rows = wrap_lines(&render("> one two three four five six seven eight nine ten\nplain text that also wraps onto another row here"), 20);
        let text = plain(&rows);
        let quote: Vec<&String> = text.iter().take_while(|row| row.starts_with('▎')).collect();
        assert_eq!(quote, ["▎one two three four ", "▎five six seven ", "▎eight nine ten"]);
        assert!(text[quote.len()..].iter().all(|row| !row.contains('▎')) && text.len() > quote.len() + 1);
        assert!(rows[..3].iter().all(|row| row.spans[0].content == "▎" && row.spans[0].style == rows[0].spans[0].style));
        assert!(text.iter().all(|row| crate::ui::text::width(row) <= 20));
    }

    #[test]
    fn a_growing_partial_line_rewraps_only_its_last_row_and_matches_the_full_wrap() {
        use stream_reference::OldStreamingMarkdown;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n.max(1) as u64) as usize
        };
        const HEADS: &[&str] = &[
            "", "", "- ", "  - ", "* ", "1. ", "123) ", "12", "> ", "# ", "### ", "####### ", "#", "-", "--", "---", ">", "    ", "\t",
            "\t- ", "        ", "│ ", "• ", "  12. ", " ", "``", "`", "x",
        ];
        const BODY: &[&str] = &["ab", "cdefgh", " ", "  ", "{\"k\":1,", "QUJD", "9", ".", ")", "|", "x y", "-", "#", "[1]", "]", "("];
        const RARE: &[&str] = &["`", "*", "**", "[", "](u)", "[a](b)", "漢字", "e\u{301}", "\u{301}", "🦀", "\u{200d}💻", "\r", "é", "\u{fe0f}", "\x0c", "\t"];
        let (mut steps, grown_before) = (0, GROWN.with(|n| n.get()));
        let mut fallbacks = 0;
        for round in 0..200 {
            let fence = round % 3 == 0;
            let mut text = String::from(if fence { "intro\n```rust\n" } else { "intro\n" });
            text.push_str(HEADS[below(HEADS.len())]);
            let mut width = [8u16, 9, 10, 12, 17, 24, 40, 79, 120, 200, 3][below(11)];
            let mut sm = StreamingMarkdown::default();
            for _ in 0..below(250) + 1 {
                let piece_count = below(4) + 1;
                for _ in 0..piece_count {
                    let piece = if below(25) == 0 { RARE[below(RARE.len())] } else { BODY[below(BODY.len())] };
                    text.push_str(piece);
                }
                if below(30) == 0 {
                    width = (below(200) + 1) as u16;
                }
                if below(80) == 0 {
                    text.push('\n');
                }
                let before = GROWN.with(|n| n.get());
                sm.update(&text, width);
                let (mut whole, mut want, mut got) = (OldStreamingMarkdown::default(), Vec::new(), Vec::new());
                whole.update(&text, width);
                whole.sync_into(&mut want, 0);
                sm.copy_into(&mut got);
                assert_eq!(got, want, "round {round} width {width} text {text:?}");
                fallbacks += usize::from(GROWN.with(|n| n.get()) == before);
                steps += 1;
            }
        }
        let grown = GROWN.with(|n| n.get()) - grown_before;
        println!("MEASURE a_growing_partial_line_rewraps_only_its_last_row steps={steps} grown={grown} full={fallbacks}");
        assert!(grown > steps / 5 && fallbacks > steps / 10, "{grown} of {steps} updates grew the last row");
    }

    #[test]
    fn a_150_kb_unbroken_line_streams_at_a_few_allocations_a_token() {
        use stream_reference::OldStreamingMarkdown;
        const BYTES: usize = 150_000;
        const TOKEN: usize = 12;
        let json: String = (0..).map(|i| format!("{{\"id\":{i},\"tag\":\"QUJDREVGR0g\"}},")).take_while({
            let mut n = 0;
            move |s: &String| { n += s.len(); n <= BYTES }
        }).collect();
        // The same line with arrays in it: its brackets are text until a link ends, so it grows the same way.
        let arrays: String = (0..).map(|i| format!("{{\"id\":{i},\"tags\":[\"QUJD\",\"RUZH\"]}},")).take_while({
            let mut n = 0;
            move |s: &String| { n += s.len(); n <= BYTES }
        }).collect();
        for (head, fence, json) in [("", false, &json), ("- ", false, &json), ("    ", true, &json), ("", false, &arrays)] {
            let reply = format!("{}{head}{json}", if fence { "```json\n" } else { "" });
            let (mut sm, mut old) = (StreamingMarkdown::default(), OldStreamingMarkdown::default());
            let (mut most, mut grown, mut updates) = (0, GROWN.with(|n| n.get()), 0);
            let (mut new_time, mut old_time) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
            for end in (TOKEN..reply.len()).step_by(TOKEN) {
                let allocations = crate::allocations();
                let started = std::time::Instant::now();
                sm.update(&reply[..end], 118);
                new_time += started.elapsed();
                if end > reply.len() / 2 {
                    most = most.max(crate::allocations() - allocations);
                    updates += 1;
                }
                if end % (TOKEN * 400) == 0 || end + TOKEN >= reply.len() {
                    let started = std::time::Instant::now();
                    old.update(&reply[..end], 118);
                    old_time += started.elapsed() * 400;
                    let (mut want, mut got) = (Vec::new(), Vec::new());
                    old.sync_into(&mut want, 0);
                    sm.copy_into(&mut got);
                    assert_eq!(got, want, "{head:?} at {end} bytes");
                }
            }
            grown = GROWN.with(|n| n.get()) - grown;
            let tokens = reply.len() / TOKEN;
            println!(
                "MEASURE a_150_kb_unbroken_line_streams_at_a_few_allocations_a_token head={head:?} fence={fence} tokens={tokens} grown={grown} \
                 most allocations an update={most} whole update ~{:.1} us, grown update {:.1} us",
                old_time.as_secs_f64() * 1e6 / tokens as f64,
                new_time.as_secs_f64() * 1e6 / tokens as f64
            );
            assert!(grown + 20 >= tokens, "{grown} of {tokens} updates grew the last row");
            assert!(updates > 0 && most <= 8, "an update of the line's second half allocated {most} times");
        }
    }

    #[test]
    fn non_monotonic_updates_and_empty_inline_spans_never_panic_or_emit_zero_length_spans() {
        // CE-MD-1a: non-monotonic updates landing mid-UTF-8-char or mutating committed/partial prefixes reset cleanly.
        let mut sm = StreamingMarkdown::default();
        let mut out = Vec::new();
        sm.update("abcd\n", 40);
        // Byte 5 is mid-char inside the second '漢' (bytes 3..6), and len 9 >= 5.
        sm.update("漢漢字", 40);
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("漢漢字"), 40)));

        // Non-monotonic finish with mid-char boundary.
        sm.update("a\nb", 40);
        assert_eq!(sig(&sm.finish("漢b")), sig(&render("漢b")));

        // Same-or-larger length with valid char boundaries but mutated committed prefix.
        sm.update("first\npart", 40);
        sm.update("OTHER\npart2", 40);
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("OTHER\npart2"), 40)));
        assert_eq!(sig(&sm.finish("DIFF!\npart2")), sig(&render("DIFF!\npart2")));

        // Mutated partial line with committed_bytes == 0 (both newline injection and Grow active).
        sm.update("aaaa", 40);
        sm.update("a\nbbcc", 40);
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("a\nbbcc"), 40)));

        sm.clear();
        sm.update("1111111111 2222222222 333333", 12);
        sm.update("9999999999 2222222222 3333334", 12);
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("9999999999 2222222222 3333334"), 12)));

        // CE-MD-1b: empty inline spans (`` and ****) never emit zero-length styled spans and preserve sibling spans.
        for sample in ["``", "****", "a `` b", "a **** b", "******", "a ``` b", "a `` b `code`", "a **** b **bold**", "**a****b**", "`a``b`"] {
            let spans = inline(sample, Style::default());
            assert!(
                spans.iter().all(|s| !s.content.is_empty()),
                "zero-length span emitted for {sample:?}: {spans:?}"
            );
        }
        let code_case = inline("a `` b `code`", Style::default());
        assert_eq!(code_case.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["a `` b ", "`code`"]);
        assert_eq!(code_case[0].style, Style::default());
        assert_eq!(code_case[1].style, Style::default().fg(theme::CODE));

        let bold_case = inline("a **** b **bold**", Style::default());
        assert_eq!(bold_case.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["a **** b ", "bold"]);
        assert_eq!(bold_case[0].style, Style::default());
        assert_eq!(bold_case[1].style, Style::default().add_modifier(Modifier::BOLD));

        let bare_empty = inline("****", Style::default());
        assert_eq!(bare_empty, vec![Span::styled("****", Style::default())]);
        let bare_ticks = inline("``", Style::default());
        assert_eq!(bare_ticks, vec![Span::styled("``", Style::default())]);
    }
}
