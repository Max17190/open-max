use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;
use crate::ui::text::{
    ascii_wrap_cut, cell_width, char_to_byte, col_to_pos, greedy_cut, indent_cells, indent_span,
    is_printable_ascii, paint_line, push_indent_spans, push_stripped, rail_of, str_chars, strip_escapes,
    Selection, SPACES_128, TAB_WIDTH,
};

pub type Term = Terminal<crate::ui::screen::ShadowBackend<crate::FrameWriter<std::io::Stdout>>>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockKind {
    User,
    Assistant,
    Tool,
    #[default]
    System,
}

#[derive(Default)]
struct Block {
    kind: BlockKind,
    id: u64,
    raw: Vec<Line<'static>>,
    compact: Option<Vec<Line<'static>>>,
    folded: bool,
    /// A tool row whose call failed.
    failed: bool,
    /// A tool row folded away under the line that counts its run: it takes no rows.
    hidden: bool,
    /// On the line that counts a run of tool rows, how many rows follow it as that run.
    run: usize,
    full_output: Option<String>,
    change: Option<FileChange>,
    raw_cells: LineCells,
    compact_cells: LineCells,
    height: usize,
    cache_width: u16,
    cache_folded: bool,
    cache: Vec<Line<'static>>,
    cache_maps: Vec<Option<CachedLineMap>>,
    selectable: Option<String>,
    selectable_chars: usize,
    chunks: Option<Box<[Chunk]>>,
}

/// The fewest tool rows in a row that fold under one line when their turn ends.
const RUN_MIN: usize = 3;
const CHUNK_LINES: usize = 128;
const CHUNK_BYTES: usize = 16 * 1024;
const PIECE_BYTES: usize = 16 * 1024;
const FIND_DEPTH: usize = 32;
const WRAP_BUDGET: usize = 10_000;
static SPACER: Line<'static> = Line {
    style: Style::new(),
    alignment: None,
    spans: Vec::new(),
};

#[cfg(test)]
thread_local! {
    static CHUNK_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static ROWS_WRAPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BLOCK_WRAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FIND_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PIECE_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn find_scans() -> usize {
    FIND_SCANS.with(std::cell::Cell::get)
}
#[cfg(test)]
pub(crate) fn set_piece_bytes(bytes: Option<usize>) {
    PIECE_OVERRIDE.with(|c| c.set(bytes));
}
#[cfg(test)]
pub(crate) fn set_chunk_lines(lines: Option<usize>) {
    CHUNK_OVERRIDE.with(|c| c.set(lines));
}
#[cfg(test)]
pub(crate) fn rows_wrapped() -> usize {
    ROWS_WRAPPED.with(std::cell::Cell::get)
}
#[cfg(test)]
pub(crate) fn block_wraps() -> usize {
    BLOCK_WRAPS.with(std::cell::Cell::get)
}

#[derive(Default)]
struct Chunk {
    line: usize,
    chars: usize,
    bytes: usize,
    first_row: usize,
    height: usize,
    width: u16,
    rows: Vec<Line<'static>>,
    maps: Vec<Option<CachedLineMap>>,
}

impl Chunk {
    fn is_wrapped_at(&self, w: u16) -> bool {
        self.width == w && !self.rows.is_empty()
    }
}

fn chunk(lines: &[Line<'static>]) -> Option<Box<[Chunk]>> {
    let size = CHUNK_LINES;
    #[cfg(test)]
    let size = CHUNK_OVERRIDE
        .with(std::cell::Cell::get)
        .map_or(size, |l| l.max(1));
    let (mut chunks, mut chars, mut bytes, mut held_lines, mut held_bytes) =
        (Vec::new(), 0, 0, size, CHUNK_BYTES);
    for (line, l) in lines.iter().enumerate() {
        if held_lines >= size || held_bytes >= CHUNK_BYTES {
            (held_lines, held_bytes) = (0, 0);
            chunks.push(Chunk {
                line,
                chars,
                bytes,
                ..Default::default()
            });
        }
        let before = bytes;
        for s in &l.spans {
            chars += str_chars(&s.content);
            bytes += s.content.len();
        }
        chars += 1;
        bytes += 1;
        held_lines += 1;
        held_bytes += bytes - before;
    }
    (chunks.len() > 1).then(|| chunks.into_boxed_slice())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedLineMap {
    start: usize,
    end: usize,
    byte_start: usize,
    byte_end: usize,
    x_offset: usize,
}

#[derive(Default)]
struct LineCells {
    cells: Box<[u32]>,
    widest: u32,
}

impl LineCells {
    fn measure(lines: &[Line<'static>]) -> Self {
        let cells: Box<[u32]> = lines
            .iter()
            .map(|l| u32::try_from(line_cells(l)).unwrap_or(u32::MAX))
            .collect();
        let widest = cells.iter().copied().max().unwrap_or(0);
        Self { cells, widest }
    }
    fn rows_in(&self, lines: std::ops::Range<usize>, width: usize) -> usize {
        if self.widest as usize <= width {
            return lines.len();
        }
        self.cells[lines]
            .iter()
            .map(|&c| (c as usize).div_ceil(width).max(1))
            .sum()
    }
}

fn line_cells(line: &Line<'_>) -> usize {
    if line.spans.iter().all(|s| s.content.is_ascii()) {
        return line
            .spans
            .iter()
            .map(|s| ascii_run_cells(s.content.as_bytes()))
            .sum();
    }
    let measure = |text: &str| {
        let mut cells = 0;
        for_each_grapheme(text, |_, g| {
            cells += match g {
                Ok(b) => ascii_run_cells(b),
                Err(c) => cell_width(c).min(TAB_WIDTH),
            };
        });
        cells
    };
    let mut last: Option<u8> = None;
    let separable = line
        .spans
        .iter()
        .map(|s| s.content.as_bytes())
        .filter(|t| !t.is_empty())
        .all(|t| {
            let joins =
                last.is_some_and(|b| !(b.is_ascii() && t[0].is_ascii()) || [b, t[0]] == *b"\r\n");
            last = t.last().copied();
            !joins
        });
    if separable {
        return line
            .spans
            .iter()
            .map(|s| match s.content.as_ref() {
                "│ " | "• " => 2,
                "▎" => 1,
                t if t.is_ascii() => ascii_run_cells(t.as_bytes()),
                t => measure(t),
            })
            .sum();
    }
    let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    measure(&joined)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub block: usize,
    pub offset: usize,
}

impl Block {
    fn new(kind: BlockKind, raw: Vec<Line<'static>>) -> Self {
        Self {
            kind,
            selectable_chars: plain_chars(&raw),
            chunks: chunk(&raw),
            raw_cells: LineCells::measure(&raw),
            raw,
            ..Default::default()
        }
    }

    fn tool(compact: Vec<Line<'static>>, full_output: String, ok: bool) -> Self {
        let mut block = Self {
            kind: BlockKind::Tool,
            selectable_chars: plain_chars(&compact),
            compact_cells: LineCells::measure(&compact),
            compact: Some(compact),
            folded: true,
            cache_folded: true,
            failed: !ok,
            full_output: Some(full_output),
            ..Default::default()
        };
        if !ok {
            block.set_folded(false);
        }
        block
    }

    /// Whether this is a tool row that folds into a run. A file change stays in sight.
    fn folds(&self) -> bool {
        self.kind == BlockKind::Tool && self.change.is_none() && self.run == 0
    }

    fn source_lines(&self) -> &[Line<'static>] {
        if self.folded {
            self.compact.as_deref().unwrap_or(&self.raw)
        } else {
            &self.raw
        }
    }
    fn is_wrapped_at(&self, w: u16) -> bool {
        match &self.chunks {
            Some(cs) => cs.iter().all(|c| c.is_wrapped_at(w)),
            None => {
                self.cache_width == w && self.cache_folded == self.folded && !self.cache.is_empty()
            }
        }
    }
    fn rows_held(&self) -> usize {
        self.chunks
            .as_ref()
            .map_or(self.cache.len(), |cs| cs.iter().map(|c| c.rows.len()).sum())
    }
    #[cfg(test)]
    fn wrapped_height(&self) -> usize {
        if self.hidden {
            return 0;
        }
        self.chunks.as_ref().map_or(self.cache.len(), |cs| {
            cs.iter().map(|c| c.height).sum::<usize>() + 1
        })
    }

    fn measure(&mut self, width: u16) -> usize {
        if width == 0 || self.hidden {
            return 0;
        }
        let content = usize::from(
            width
                .saturating_sub(2 * u16::from(self.kind == BlockKind::User))
                .max(8),
        );
        if let Some(chunks) = self.chunks.as_deref_mut() {
            let mut row = 0;
            for at in 0..chunks.len() {
                let end = chunks.get(at + 1).map_or(self.raw.len(), |n| n.line);
                let c = &mut chunks[at];
                c.height = if c.is_wrapped_at(width) {
                    c.rows.len()
                } else {
                    self.raw_cells.rows_in(c.line..end, content)
                };
                c.first_row = row;
                row += c.height;
            }
            return row + 1;
        }
        if self.is_wrapped_at(width) {
            return self.cache.len();
        }
        let cells = if self.folded && self.compact.is_some() {
            &self.compact_cells
        } else {
            &self.raw_cells
        };
        cells.rows_in(0..cells.cells.len(), content) + 1
    }

    fn set_folded(&mut self, folded: bool) {
        self.folded = folded;
        if let (Some(compact), Some(output)) = (&self.compact, &self.full_output) {
            self.raw = if folded {
                Vec::new()
            } else {
                open_view(compact, output)
            };
            self.raw_cells = LineCells::measure(&self.raw);
        }
        self.selectable = None;
        self.selectable_chars = plain_chars(self.source_lines());
    }

    fn search_text_into(&self, out: &mut String) {
        out.clear();
        let Some(output) = &self.full_output else {
            push_plain(out, &self.raw);
            return;
        };
        push_plain(out, self.compact.as_deref().unwrap_or_default());
        if !out.is_empty() {
            out.push('\n');
        }
        push_stripped(out, output);
    }

    fn search_pieces(
        &self,
        from: Resume,
        buf: &mut String,
        mut f: impl FnMut(&mut String, Resume, Option<&str>) -> bool,
    ) -> bool {
        let (lines, output) = match &self.full_output {
            Some(out) => (
                self.compact.as_deref().unwrap_or_default(),
                Some(out.as_str()),
            ),
            None => (&self.raw[..], None),
        };
        let header = output.is_none()
            || lines.len() > 1
            || lines
                .iter()
                .any(|l| l.spans.iter().any(|s| !s.content.is_empty()));
        let piece = PIECE_BYTES;
        #[cfg(test)]
        let piece = PIECE_OVERRIDE.with(std::cell::Cell::get).unwrap_or(piece);
        let mut start = None;
        buf.clear();
        for (at, line) in lines.iter().enumerate().skip(from.0).filter(|_| header) {
            if start.is_some() {
                buf.push('\n');
            }
            line.spans.iter().for_each(|s| buf.push_str(&s.content));
            let first = *start.get_or_insert((at, 0));
            if buf.len() >= piece {
                if f(buf, first, None) {
                    return true;
                }
                buf.clear();
                start = None;
            }
        }
        if start.is_some_and(|at| f(buf, at, None)) {
            return true;
        }
        let (Some(out), mut off) = (output, from.1) else {
            return false;
        };
        loop {
            let rest = &out[off..];
            let cut = rest
                .as_bytes()
                .get(piece..)
                .and_then(|t| memchr::memchr(b'\n', t));
            let end = cut.map_or(rest.len(), |c| piece + c);
            buf.clear();
            push_stripped(buf, &rest[..end]);
            if f(buf, (lines.len(), off), Some(&rest[..end])) {
                return true;
            }
            if cut.is_none() {
                return false;
            }
            off += end + 1;
        }
    }

    #[cfg(test)]
    fn ensure_cache(&mut self, width: u16) {
        for at in 0..self.chunks.as_ref().map_or(1, |c| c.len()) {
            self.wrap_unit(at, width);
        }
    }

    fn wrap_unit(&mut self, at: usize, width: u16) -> Option<(usize, usize, usize)> {
        if let Some(cs) = self.chunks.as_deref_mut() {
            let end = cs.get(at + 1).map_or(self.raw.len(), |n| n.line);
            let c = cs.get_mut(at)?;
            if c.is_wrapped_at(width) {
                return None;
            }
            let (before, replaced) = (c.height, c.rows.len());
            (c.rows, c.maps) = (Vec::new(), Vec::new());
            (c.rows, c.maps) = wrap_decorated(
                &self.raw[c.line..end],
                self.kind,
                width,
                (c.chars, c.bytes),
                c.line == 0,
                false,
            );
            let after = c.rows.len();
            (c.width, c.height) = (width, after);
            let grown = after as isize - before as isize;
            for n in &mut cs[at + 1..] {
                n.first_row = n.first_row.saturating_add_signed(grown);
            }
            return Some((before, after, replaced));
        }
        if at != 0 || self.is_wrapped_at(width) {
            return None;
        }
        let (before, replaced) = (self.height, self.cache.len());
        (self.cache, self.cache_maps) = (Vec::new(), Vec::new());
        (self.cache, self.cache_maps) =
            wrap_decorated(self.source_lines(), self.kind, width, (0, 0), true, true);
        (self.cache_width, self.cache_folded) = (width, self.folded);
        Some((before, self.cache.len(), replaced))
    }

    fn chunk_row(&self, row: usize) -> (usize, usize) {
        let Some(cs) = &self.chunks else {
            return (0, row);
        };
        if row + 1 >= self.height {
            return (cs.len(), 0);
        }
        let at = cs.partition_point(|c| c.first_row <= row) - 1;
        (at, row - cs[at].first_row)
    }

    fn chunk_rows(&self, at: usize) -> (usize, usize) {
        match self.chunks.as_ref().map(|c| c.get(at)) {
            None => (0, self.height),
            Some(Some(c)) => (c.first_row, c.first_row + c.height),
            Some(None) => (self.height.saturating_sub(1), self.height),
        }
    }

    fn wrapped_row(
        &self,
        at: usize,
        row: usize,
        w: u16,
    ) -> Option<(&Line<'static>, Option<CachedLineMap>)> {
        let (rows, maps) = match &self.chunks {
            None if at == 0 && self.is_wrapped_at(w) => (&self.cache, &self.cache_maps),
            Some(cs) => match cs.get(at) {
                Some(c) if c.is_wrapped_at(w) => (&c.rows, &c.maps),
                None if at == cs.len() && row == 0 => return Some((&SPACER, None)),
                _ => return None,
            },
            _ => return None,
        };
        Some((rows.get(row)?, *maps.get(row)?))
    }

    fn invalidate(&mut self) {
        (self.cache_width, self.cache, self.cache_maps) = (0, Vec::new(), Vec::new());
        for c in self.chunks.iter_mut().flat_map(|c| c.iter_mut()) {
            (c.width, c.rows, c.maps) = (0, Vec::new(), Vec::new());
        }
    }
}

fn wrap_decorated(
    lines: &[Line<'static>],
    kind: BlockKind,
    width: u16,
    start: (usize, usize),
    first_block_line: bool,
    spacer: bool,
) -> (Vec<Line<'static>>, Vec<Option<CachedLineMap>>) {
    #[cfg(test)]
    BLOCK_WRAPS.with(|n| n.set(n.get() + 1));
    let cap = lines.len() + usize::from(spacer);
    let (mut rows, mut maps) = (Vec::with_capacity(cap), Vec::with_capacity(cap));
    let cw = width
        .saturating_sub(2 * u16::from(kind == BlockKind::User))
        .max(8);
    wrap_lines_into(lines, cw, start, &mut rows, &mut maps);
    #[cfg(test)]
    ROWS_WRAPPED.with(|c| c.set(c.get() + rows.len()));
    if kind == BlockKind::User {
        let style = Style::new().fg(theme::USER).add_modifier(Modifier::BOLD);
        for (i, (line, map)) in rows.iter_mut().zip(&mut maps).enumerate() {
            line.spans.insert(
                0,
                Span::styled(
                    if first_block_line && i == 0 {
                        "❯ "
                    } else {
                        "  "
                    },
                    style,
                ),
            );
            if let Some(m) = map {
                m.x_offset += 2;
            }
        }
    }
    if spacer {
        rows.push(Line::default());
        maps.push(None);
    }
    rows.shrink_to_fit();
    maps.shrink_to_fit();
    (rows, maps)
}

#[derive(Clone, Copy, Debug)]
pub struct WrapAnchor(usize, usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRef(usize, u64, usize, usize);

#[derive(Default)]
struct RowIndex(Vec<usize>);

impl RowIndex {
    fn push(&mut self, height: usize) {
        let i = self.0.len() + 1;
        let (mut sum, mut j) = (height, i - 1);
        while j > i - (i & i.wrapping_neg()) {
            sum += self.0[j - 1];
            j -= j & j.wrapping_neg();
        }
        self.0.push(sum);
    }

    fn add(&mut self, bi: usize, delta: isize) {
        let mut i = bi + 1;
        while i <= self.0.len() {
            self.0[i - 1] = self.0[i - 1].wrapping_add_signed(delta);
            i += i & i.wrapping_neg();
        }
    }

    fn start(&self, bi: usize) -> usize {
        let (mut rows, mut i) = (0, bi);
        while i > 0 {
            rows += self.0[i - 1];
            i -= i & i.wrapping_neg();
        }
        rows
    }

    fn locate(&self, row: usize) -> (usize, usize) {
        let (mut bi, mut rest) = (0, row);
        for shift in (0..=self.0.len().checked_ilog2().unwrap_or(0)).rev() {
            let step = 1 << shift;
            if bi + step <= self.0.len() && self.0[bi + step - 1] <= rest {
                bi += step;
                rest -= self.0[bi - 1];
            }
        }
        (bi, rest)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub diff_kept: bool,
    pub upper_bound: bool,
}

#[derive(Default)]
pub struct Transcript {
    blocks: Vec<Block>,
    next_id: u64,
    index: RowIndex,
    users: Vec<usize>,
    wraps: VecDeque<u64>,
    wrapped_rows: usize,
    total: usize,
    width: u16,
    offset: usize,
    start_at_block: Option<usize>,
    unread: usize,
    selected: Option<usize>,
    text_selection: Option<Selection<TextPoint>>,
    selectable_built: Vec<u64>,
    view: (usize, usize),
    finds: Vec<FindSet>,
    /// Where `fold_runs` starts: the blocks before it have had their turn end.
    fold_from: usize,
    /// The id of the line whose run a find opened to show a match in it: the find closes that run
    /// again when it moves to a match somewhere else.
    found_in: Option<u64>,
    #[cfg(test)]
    pub(crate) rewraps: u64,
    #[cfg(test)]
    pub(crate) eager: bool,
    #[cfg(test)]
    pub(crate) wrap_budget: Option<usize>,
    #[cfg(test)]
    pub(crate) dropped_wraps: usize,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::System, lines);
    }
    pub fn push_user(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::User, lines);
    }
    pub fn push_assistant(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::Assistant, lines);
    }
    pub fn push_tool(&mut self, compact: Vec<Line<'static>>, full_output: String, ok: bool) {
        // The row that starts a run leaves the id before its own free, for the line the run may
        // fold under: blocks stay in the order of their ids.
        if !self.blocks.last().is_some_and(Block::folds) {
            self.next_id += 1;
        }
        self.push_block(Block::tool(compact, full_output, ok));
    }

    /// Folds each run of tool rows pushed since the last call, or since `keep_runs`, under one
    /// line that counts them, and hides the rows. A run is `RUN_MIN` or more tool rows with
    /// nothing between them; a file change is not one of them and stays in sight. The rows stay
    /// in the transcript, so they are found, copied and exported as before, and the line opens
    /// and closes them. A row that holds the selection is left as it is, and so are those after it.
    pub fn fold_runs(&mut self) {
        self.fold(0);
    }

    /// The same while a turn runs: the run at the end of the transcript, which may still grow,
    /// keeps its latest `keep` rows in sight, and a later call folds the rows that follow.
    pub fn fold_runs_behind(&mut self, keep: usize) {
        // Text someone has selected, or is selecting, stays as it is under them.
        if self.text_selection.is_none() {
            self.fold(keep);
        }
    }

    fn fold(&mut self, keep: usize) {
        let (from, len) = (self.fold_from.min(self.blocks.len()), self.blocks.len());
        // The runs to fold under a new line, the lines that take more rows under them, and where
        // the run at the end starts once the new lines are in.
        let (mut runs, mut grown, mut tail, mut at) = (Vec::new(), Vec::new(), None, from);
        while at < len {
            let head = (self.blocks[at].run > 0).then_some(at);
            let have = head.map_or(at, |h| h + 1 + self.blocks[h].run);
            let end = have + self.blocks[have..].iter().take_while(|b| b.folds()).count();
            if head.is_none() && end == at {
                at += 1;
                continue;
            }
            let last = end == len;
            let upto = if last { end.saturating_sub(keep).max(have) } else { end };
            let busy = |bi: &usize| self.selected == Some(*bi) || self.selection_touches(*bi);
            if last {
                tail = Some(at + runs.len());
            }
            if let Some(head) = head {
                let upto = (have..upto).find(busy).unwrap_or(upto);
                // A line with text selected on it keeps its words.
                if upto > have && !self.selection_touches(head) {
                    grown.push((head, upto));
                }
            } else {
                let floor = at.checked_sub(1).map_or(0, |b| self.blocks[b].id + 1);
                if upto - at >= RUN_MIN && self.blocks[at].id > floor && !(at..upto).any(|bi| busy(&bi)) {
                    let failed = self.blocks[at..upto].iter().filter(|b| b.failed).count();
                    runs.push((at, upto, failed));
                }
            }
            at = end;
        }
        self.fold_from = tail.filter(|_| keep > 0).unwrap_or(len + runs.len());
        let held = self.held_block().map(|(bi, _)| bi);
        let mut below = 0_isize;
        for &(head, upto) in &grown {
            let open = !self.blocks[head + 1].hidden;
            for bi in head + 1 + self.blocks[head].run..upto {
                if !open {
                    below -= self.blocks[bi].height as isize * isize::from(held.is_some_and(|h| bi >= h));
                    self.blocks[bi].hidden = true;
                    self.set_height(bi, 0);
                }
            }
            let failed = self.blocks[head + 1..upto].iter().filter(|b| b.failed).count();
            let b = &mut self.blocks[head];
            b.run = upto - head - 1;
            b.raw = vec![run_line(b.run, failed, open)];
            (b.selectable_chars, b.raw_cells) = (plain_chars(&b.raw), LineCells::measure(&b.raw));
            self.head_changed(head);
            let (before, height) = (self.blocks[head].height, self.blocks[head].measure(self.width));
            self.set_height(head, height);
            below += (height as isize - before as isize) * isize::from(held.is_some_and(|h| head >= h));
        }
        if let Some(&(first, ..)) = runs.first() {
            let moved = |bi: usize| bi + runs.partition_point(|r| r.0 <= bi);
            let (mut rows, mut next) = (0_isize, 0);
            let tail = self.blocks.split_off(first);
            for (bi, mut b) in (first..).zip(tail) {
                let after = held.is_some_and(|h| bi >= h);
                if runs.get(next).is_some_and(|r| r.0 == bi) {
                    let (_, end, failed) = runs[next];
                    let mut head = Block::new(BlockKind::System, vec![run_line(end - bi, failed, false)]);
                    (head.id, head.run) = (b.id - 1, end - bi);
                    head.height = head.measure(self.width);
                    rows += head.height as isize;
                    below += head.height as isize * isize::from(after);
                    self.blocks.push(head);
                }
                if runs.get(next).is_some_and(|r| (r.0..r.1).contains(&bi)) {
                    rows -= b.height as isize;
                    below -= b.height as isize * isize::from(after);
                    (b.hidden, b.height) = (true, 0);
                    next += usize::from(bi + 1 == runs[next].1);
                }
                self.blocks.push(b);
            }
            self.total = self.total.saturating_add_signed(rows);
            self.index.0.truncate(first);
            for b in &self.blocks[first..] {
                self.index.push(b.height);
            }
            self.users.iter_mut().for_each(|u| *u = moved(*u));
            self.selected = self.selected.map(moved);
            self.start_at_block = self.start_at_block.map(moved);
            self.text_selection = self.text_selection.map(|s| {
                s.map(|p| TextPoint {
                    block: moved(p.block),
                    ..p
                })
            });
        }
        // A line that counts a run has new words, and a new line shifts the blocks after it: what
        // a find kept of either is out of date.
        if !runs.is_empty() || !grown.is_empty() {
            self.finds.clear();
        }
        if self.offset > 0 {
            self.offset = self.offset.saturating_add_signed(below);
        }
    }

    /// Drops what was drawn of the line that counts a run, after its words changed.
    fn head_changed(&mut self, head: usize) {
        let b = &mut self.blocks[head];
        self.wrapped_rows -= b.rows_held();
        b.invalidate();
        b.selectable = None;
        let id = b.id;
        self.wraps.retain(|&w| w != id);
    }

    /// Leaves the tool rows pushed so far as they are: a later `fold_runs` starts after them.
    pub fn keep_runs(&mut self) {
        self.fold_from = self.blocks.len();
    }

    fn set_run_open(&mut self, head: usize, open: bool) {
        let run = self.blocks[head].run;
        if run == 0 || self.blocks[head + 1].hidden != open {
            return;
        }
        let mut rows = 0;
        for bi in head + 1..=head + run {
            let before = self.blocks[bi].height;
            self.blocks[bi].hidden = !open;
            let height = self.blocks[bi].measure(self.width);
            self.set_height(bi, height);
            rows += height as isize - before as isize;
        }
        if (head..=head + run).any(|bi| self.selection_touches(bi)) {
            self.clear_text_selection();
        }
        self.blocks[head].raw[0].spans[0].content = RUN_MARK[usize::from(open)].into();
        self.head_changed(head);
        // The line stays where it is on the screen and its rows open and close below it. Where
        // the rows it opens would run off the bottom, the view follows them down as far as it can
        // with the line still in it.
        self.offset = self.offset.saturating_add_signed(rows);
        let (view, tail) = self.view;
        if open && view > 0 {
            let end = self.total + tail;
            let (top, last) = (self.index.start(head), self.index.start(head + run + 1));
            let shows_all = end.saturating_sub(last);
            let keeps_line = end.saturating_sub(top + view);
            self.offset = self.offset.min(shows_all).max(keeps_line);
        }
    }

    /// Opens the run that hides this block, if one does.
    fn reveal(&mut self, bi: usize) {
        if self.blocks.get(bi).is_some_and(|b| b.hidden) {
            if let Some(head) = (0..bi).rev().find(|&h| self.blocks[h].run > 0) {
                self.set_run_open(head, true);
            }
        }
    }
    pub fn set_offset(&mut self, lines_from_bottom: usize) {
        self.offset = lines_from_bottom;
    }
    pub fn len(&self) -> usize {
        self.total
    }
    pub fn offset(&self) -> usize {
        self.offset
    }
    pub fn unread(&self) -> usize {
        if self.offset == 0 {
            0
        } else {
            self.unread
        }
    }
    pub fn selected(&self) -> Option<usize> {
        self.selected
    }
    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }
    pub fn clear_selection(&mut self) {
        self.selected = None;
    }
    pub fn select_last_follow(&mut self) {
        self.follow();
    }
    pub fn follow(&mut self) {
        (self.start_at_block, self.offset, self.unread, self.selected) = (None, 0, 0, None);
    }
    pub fn show_latest_from_start(&mut self) {
        self.follow();
        self.start_at_block = self.blocks.len().checked_sub(1);
    }
    pub fn toggle_fold_selected(&mut self) -> bool {
        let Some(i) = self.selected else { return false };
        if self.blocks.get(i).is_some_and(|b| b.run > 0) {
            self.found_in = self.found_in.filter(|&id| id != self.blocks[i].id);
            self.set_run_open(i, self.blocks[i + 1].hidden);
            return true;
        }
        let Some(b) = self.blocks.get(i).filter(|b| b.compact.is_some()) else {
            return false;
        };
        self.refold(i, !b.folded);
        true
    }
    pub fn has_text_selection(&self) -> bool {
        self.text_selection.is_some_and(|s| !s.is_empty())
    }
    pub fn clear_text_selection(&mut self) -> bool {
        self.drop_selectables();
        self.text_selection.take().is_some()
    }
    pub fn select_word_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::word_bounds)
    }
    pub fn select_line_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::line_bounds)
    }
    pub fn end_text_selection_at(&mut self, line_idx: usize, x: usize) {
        self.update_text_selection_at(line_idx, x);
        self.finish_text_selection();
    }
    pub fn has_sticky_user(&mut self, view_start_line: usize) -> bool {
        self.sticky_user_block_idx(view_start_line).is_some()
    }
    pub fn sticky_user_line(&mut self, view_start_line: usize) -> Option<&Line<'static>> {
        let bi = self.sticky_user_block_idx(view_start_line)?;
        self.blocks[bi].source_lines().first()
    }
    pub fn last_tool_output(&self) -> Option<&str> {
        self.blocks
            .iter()
            .rev()
            .find_map(|b| b.full_output.as_deref())
    }
    pub fn last_assistant_text(&self) -> Option<String> {
        self.blocks
            .iter()
            .rev()
            .find(|b| b.kind == BlockKind::Assistant)
            .map(|b| lines_to_plain(&b.raw))
    }
    pub fn scroll_up(&mut self, n: usize) {
        self.settle(n, 0);
        self.offset = self.offset.saturating_add(n);
    }
    pub fn scroll_down(&mut self, n: usize) {
        self.settle(0, n);
        self.clamp_offset(self.offset.saturating_sub(n));
    }
    pub fn clamp_offset(&mut self, max: usize) {
        self.offset = self.offset.min(max);
        if self.offset == 0 {
            self.unread = 0;
        }
    }
    pub fn compensate_tail_delta(&mut self, delta: isize) {
        if self.offset > 0 && delta != 0 {
            self.offset = self.offset.saturating_add_signed(delta);
        }
    }
    fn locate(&self, idx: usize) -> Option<(usize, usize)> {
        (idx < self.total).then(|| self.index.locate(idx))
    }

    pub fn push_kind(&mut self, kind: BlockKind, mut lines: Vec<Line<'static>>) {
        while lines
            .last()
            .is_some_and(|l| l.spans.iter().all(|s| s.content.trim().is_empty()))
        {
            lines.pop();
        }
        if !lines.is_empty() {
            self.push_block(Block::new(kind, lines));
        }
    }

    fn push_block(&mut self, mut block: Block) {
        (block.id, self.next_id) = (self.next_id, self.next_id + 1);
        let bi = self.blocks.len();
        let wrap_now = self.offset > 0 && self.offset < self.view.1;
        #[cfg(test)]
        let wrap_now = wrap_now || self.eager;
        self.blocks.push(block);
        if wrap_now {
            self.ensure_wrap(bi);
        }
        let height = self.blocks[bi].measure(self.width);
        self.blocks[bi].height = height;
        self.total += height;
        self.index.push(height);
        if self.blocks[bi].kind == BlockKind::User {
            self.users.push(bi);
        }
        if self.width > 0 && self.offset > 0 {
            (self.offset, self.unread) = (self.offset.saturating_add(height), self.unread + 1);
        }
    }

    pub fn pop_last_user(&mut self) -> bool {
        let Some(&i) = self.users.last() else {
            return false;
        };
        let held = self.held_block();
        self.wrap_rows_held(i, 0, usize::MAX, held);
        if held.is_some_and(|(h, _)| i >= h) {
            self.settle(self.blocks[i].height, 0);
        }
        let removed = self.blocks.remove(i);
        self.fold_from -= usize::from(self.fold_from > i);
        self.users.pop();
        self.total -= removed.height;
        self.wraps.retain(|&id| id != removed.id);
        self.wrapped_rows -= removed.rows_held();
        self.index.0.truncate(i);
        for b in &self.blocks[i..] {
            self.index.push(b.height);
        }
        self.selected = self
            .selected
            .and_then(|s| (s != i).then_some(s - usize::from(s > i)));
        if self.selection_touches(i) {
            self.clear_text_selection();
        } else if let Some(s) = self.text_selection {
            self.text_selection = Some(s.map(|p| TextPoint {
                block: p.block - usize::from(p.block > i),
                ..p
            }));
        }
        true
    }

    pub fn push_file_change(
        &mut self,
        compact: Vec<Line<'static>>,
        full_output: String,
        change: FileChange,
    ) {
        let mut block = Block::tool(compact, full_output, true);
        block.change = Some(change);
        self.push_block(block);
    }

    pub fn file_changes(&self) -> impl Iterator<Item = (&FileChange, Option<&str>)> {
        self.blocks.iter().filter_map(|b| {
            let c = b.change.as_ref()?;
            Some((c, b.full_output.as_deref().filter(|_| c.diff_kept)))
        })
    }

    pub fn set_width(&mut self, width: u16) {
        if width == self.width {
            return;
        }
        #[cfg(test)]
        {
            self.rewraps += 1;
        }
        self.width = width;
        #[cfg(test)]
        if self.eager {
            for bi in 0..self.blocks.len() {
                self.ensure_wrap(bi);
            }
        }
        self.total = 0;
        self.index.0.clear();
        for block in &mut self.blocks {
            block.height = block.measure(width);
            self.total += block.height;
            self.index.push(block.height);
        }
    }

    pub fn anchor_at(&mut self, lines_from_bottom: usize) -> Option<WrapAnchor> {
        if lines_from_bottom == 0 || self.total == 0 {
            return None;
        }
        let (block, row) = self.locate(
            self.total
                .saturating_sub(lines_from_bottom)
                .min(self.total - 1),
        )?;
        let (chunk, into) = self.blocks[block].chunk_row(row);
        Some(WrapAnchor(block, chunk, into))
    }

    pub fn resolve_anchor(&mut self, WrapAnchor(block, chunk, into): WrapAnchor) -> usize {
        if block >= self.blocks.len() {
            return 0;
        }
        self.wrap_unit(block, chunk, None);
        let start = self.index.start(block);
        let (from, to) = self.blocks[block].chunk_rows(chunk);
        self.total - (start + from + into).min((start + to).saturating_sub(1))
    }

    #[cfg(test)]
    fn wrap_block(&mut self, bi: usize) -> isize {
        if self.width == 0 || self.blocks[bi].hidden || self.blocks[bi].is_wrapped_at(self.width) {
            return 0;
        }
        self.ensure_wrap(bi);
        let (before, after) = (self.blocks[bi].height, self.blocks[bi].wrapped_height());
        self.set_height(bi, after);
        after as isize - before as isize
    }

    fn ensure_wrap(&mut self, bi: usize) {
        if self.width == 0 || self.blocks[bi].hidden {
            return;
        }
        let b = &mut self.blocks[bi];
        let replaced = b.rows_held();
        for at in 0..b.chunks.as_ref().map_or(1, |c| c.len()) {
            b.wrap_unit(at, self.width);
        }
        let now = b.rows_held();
        if replaced == 0 && now > 0 {
            self.wraps.push_back(b.id);
        }
        self.wrapped_rows = self.wrapped_rows + now - replaced;
    }

    fn wrap_unit(&mut self, bi: usize, at: usize, held: Option<(usize, usize)>) -> isize {
        if self.width == 0 || self.blocks[bi].hidden {
            return 0;
        }
        let b = &mut self.blocks[bi];
        let holding = b.rows_held() > 0;
        let Some((before, after, replaced)) = b.wrap_unit(at, self.width) else {
            return 0;
        };
        if !holding {
            self.wraps.push_back(b.id);
        }
        self.wrapped_rows = self.wrapped_rows + after - replaced;
        let added = after as isize - before as isize;
        if added != 0 {
            let h = self.blocks[bi].height - before + after;
            self.set_height(bi, h);
            if held.is_some_and(|edge| (bi, at) >= edge) {
                self.offset = self.offset.saturating_add_signed(added);
            }
        }
        added
    }

    fn set_height(&mut self, bi: usize, height: usize) {
        let before = self.blocks[bi].height;
        self.total = self.total - before + height;
        self.index.add(bi, height as isize - before as isize);
        self.blocks[bi].height = height;
    }

    fn selection_touches(&self, bi: usize) -> bool {
        self.text_selection
            .is_some_and(|s| (s.ordered().0.block..=s.ordered().1.block).contains(&bi))
    }

    fn refold(&mut self, bi: usize, folded: bool) {
        let held = self.held_block();
        self.wrap_rows_held(bi, 0, usize::MAX, held);
        let before = self.blocks[bi].height;
        self.blocks[bi].set_folded(folded);
        if self.selection_touches(bi) {
            self.clear_text_selection();
        }
        self.ensure_wrap(bi);
        let height = self.blocks[bi].measure(self.width);
        let delta = height as isize - before as isize;
        if held.is_some_and(|(h, _)| bi >= h) {
            let rows = delta.unsigned_abs();
            if delta < 0 {
                self.settle(rows, 0);
            } else {
                self.settle(0, rows);
            }
        }
        self.set_height(bi, height);
    }

    pub fn settle_view(&mut self, rows: usize, tail_len: usize) {
        self.view = (rows, tail_len);
        if let Some(block) = self
            .start_at_block
            .take()
            .filter(|&b| b < self.blocks.len())
        {
            self.wrap_rows_held(block, 0, rows, None);
            self.offset = (self.total - self.index.start(block) + tail_len).saturating_sub(rows);
        }
        self.settle(0, 0);
        let view = self
            .window_rows(0, 0)
            .and_then(|(a, b)| Some((self.locate(a)?.0, self.locate(b - 1)?.0)));
        let budget = WRAP_BUDGET;
        #[cfg(test)]
        let budget = self.wrap_budget.unwrap_or(budget);
        for _ in 0..self.wraps.len() {
            if self.wrapped_rows <= budget {
                break;
            }
            let Some(id) = self.wraps.pop_front() else {
                break;
            };
            match self.blocks.binary_search_by_key(&id, |b| b.id) {
                Ok(bi) if view.is_some_and(|(lo, hi)| (lo..=hi).contains(&bi)) => {
                    self.wraps.push_back(id)
                }
                Ok(bi) => {
                    self.wrapped_rows -= self.blocks[bi].rows_held();
                    self.blocks[bi].invalidate();
                    #[cfg(test)]
                    {
                        self.dropped_wraps += 1;
                    }
                }
                Err(_) => {}
            }
        }
    }

    fn window_rows(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (rows, tail_len) = self.view;
        if self.width == 0 || rows == 0 {
            return None;
        }
        let total = self.total + tail_len;
        let end = total - self.offset.min(total.saturating_sub(rows));
        let from = end.saturating_sub(rows).saturating_sub(above);
        let to = end.saturating_add(below).min(self.total);
        (from < to).then_some((from, to))
    }

    fn settle(&mut self, above: usize, below: usize) {
        while let Some((from, to)) = self.window_rows(above, below) {
            let (held, (first, _), (last, _)) = (
                self.held_block(),
                self.index.locate(from),
                self.index.locate(to - 1),
            );
            let (mut start, mut grew) = (self.index.start(first), false);
            for bi in first..=last {
                let h = self.blocks[bi].height;
                grew |= self.wrap_rows_held(bi, from.saturating_sub(start), to - start, held);
                start += h;
            }
            if !grew {
                return;
            }
        }
    }

    fn held_block(&mut self) -> Option<(usize, usize)> {
        if self.offset == 0 {
            return None;
        }
        let edge = (self.total + self.view.1).saturating_sub(self.offset);
        self.locate(edge)
            .map(|(bi, row)| (bi, self.blocks[bi].chunk_row(row).0))
    }

    fn wrap_rows_held(
        &mut self,
        bi: usize,
        from: usize,
        to: usize,
        held: Option<(usize, usize)>,
    ) -> bool {
        let Some(count) = self.blocks[bi].chunks.as_ref().map(|c| c.len()) else {
            return self.wrap_unit(bi, 0, held) != 0;
        };
        let (mut grew, mut row) = (false, from);
        while row < to {
            let (at, _) = self.blocks[bi].chunk_row(row);
            if at >= count {
                break;
            }
            grew |= self.wrap_unit(bi, at, held) != 0;
            row = self.blocks[bi].chunk_rows(at).1;
        }
        grew
    }

    pub fn len_exact_up_to(&mut self, limit: usize) -> usize {
        if self.total > limit {
            return self.total;
        }
        let (held, mut bi) = (self.held_block(), self.blocks.len());
        while self.total <= limit && bi > 0 {
            bi -= 1;
            self.wrap_rows_held(bi, 0, usize::MAX, held);
        }
        self.total
    }

    #[cfg(test)]
    fn window(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (a, b) = self.window_rows(above, below)?;
        Some((self.locate(a)?.0, self.locate(b - 1)?.0))
    }
    #[cfg(test)]
    fn toggle_fold_at(&mut self, i: usize) -> bool {
        let Some(b) = self.blocks.get(i).filter(|b| b.compact.is_some()) else {
            return false;
        };
        self.refold(i, !b.folded);
        true
    }
    #[cfg(test)]
    fn row_text(&mut self, block: usize, map: CachedLineMap) -> Option<&str> {
        self.selectable(block)?.get(map.byte_start..map.byte_end)
    }
    #[cfg(test)]
    pub(crate) fn block_id_at(&self, idx: usize) -> Option<u64> {
        Some(self.blocks[self.locate(idx)?.0].id)
    }
    #[cfg(test)]
    pub fn wrap_all(&mut self) {
        for bi in 0..self.blocks.len() {
            self.wrap_block(bi);
        }
    }
    #[cfg(test)]
    pub fn lines(&mut self) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        self.wrap_all();
        let total = self.total;
        self.fill_viewport(&mut out, 0, total, None);
        out
    }
    #[cfg(test)]
    pub fn line_at(&mut self, idx: usize) -> Option<&Line<'static>> {
        let (bi, li) = self.locate(idx)?;
        self.wrap_block(bi);
        let (at, row) = self.blocks[bi].chunk_row(li);
        Some(self.blocks[bi].wrapped_row(at, row, self.width)?.0)
    }
    #[cfg(test)]
    pub fn fill_viewport(
        &mut self,
        out: &mut Vec<Line<'static>>,
        start: usize,
        end: usize,
        selected_bi: Option<usize>,
    ) {
        self.wrap_all();
        debug_assert!(self.total == self.blocks.iter().map(Block::wrapped_height).sum::<usize>());
        let mut row = 0;
        for (bi, block) in self.blocks.iter().enumerate() {
            debug_assert_eq!(self.index.start(bi), row);
            row += block.height;
        }
        debug_assert!(self
            .users
            .iter()
            .copied()
            .eq((0..self.blocks.len()).filter(|&bi| self.blocks[bi].kind == BlockKind::User)));
        let end = end.min(self.total);
        let start = start.min(end);
        out.reserve(end - start);
        let Some((mut bi, mut li)) = self.locate(start) else {
            return;
        };
        for _ in start..end {
            while li >= self.blocks[bi].height {
                (bi, li) = (bi + 1, 0);
            }
            let (at, row) = self.blocks[bi].chunk_row(li);
            let mut line = self.blocks[bi]
                .wrapped_row(at, row, self.width)
                .expect("wrapped")
                .0
                .clone();
            if selected_bi == Some(bi) {
                line = surface_line(line, self.width, theme::BORDER);
            }
            out.push(line);
            li += 1;
        }
    }

    pub fn paint_rows(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        start: usize,
        end: usize,
        selected_bi: Option<usize>,
        painted: &mut Vec<Option<RowRef>>,
    ) {
        let end = end
            .min(self.total)
            .min(start.saturating_add(usize::from(area.height)));
        let Some((mut bi, mut li)) = self.locate(start) else {
            return;
        };
        for (y, _) in (area.y..).zip(start..end) {
            while li >= self.blocks[bi].height {
                (bi, li) = (bi + 1, 0);
            }
            let block = &self.blocks[bi];
            let (at, into) = block.chunk_row(li);
            let line = block.wrapped_row(at, into, self.width).map(|(l, _)| l);
            debug_assert!(line.is_some(), "painted an unwrapped row");
            if let Some(line) = line {
                let row = Rect {
                    y,
                    height: 1,
                    ..area
                };
                let hi = (selected_bi == Some(bi))
                    .then(|| surface_line(line.clone(), self.width, theme::BORDER));
                paint_line(buf, row, None, hi.as_ref().unwrap_or(line));
            }
            painted.push(line.map(|_| RowRef(bi, block.id, at, into)));
            li += 1;
        }
    }

    pub fn line_of(&mut self, RowRef(block, id, chunk, row): RowRef) -> Option<usize> {
        let bi = match self.blocks.get(block) {
            Some(b) if b.id == id => block,
            _ => self.blocks.binary_search_by_key(&id, |b| b.id).ok()?,
        };
        let b = &self.blocks[bi];
        b.wrapped_row(chunk, row, self.width)?;
        Some(self.index.start(bi) + b.chunk_rows(chunk).0 + row)
    }

    pub fn export_text(&self) -> String {
        let mut out = String::from("# openmax transcript\n");
        let prefixed = |out: &mut String, pre: &str, text: &str| {
            for l in text.lines() {
                out.push_str(pre);
                out.push_str(l);
                out.push('\n');
            }
        };
        for b in self.blocks.iter().filter(|b| b.run == 0) {
            out.push('\n');
            match b.kind {
                BlockKind::User | BlockKind::Assistant => {
                    out.push_str(if b.kind == BlockKind::User {
                        "## user\n\n"
                    } else {
                        "## assistant\n\n"
                    });
                    push_plain(&mut out, &b.raw);
                    out.push('\n');
                }
                BlockKind::Tool => {
                    let h = b
                        .compact
                        .as_deref()
                        .and_then(<[_]>::first)
                        .map(|l| lines_to_plain(std::slice::from_ref(l)));
                    out.push_str(h.as_deref().unwrap_or("tool").trim_end());
                    out.push('\n');
                    if let Some(full) = &b.full_output {
                        prefixed(&mut out, "    ", full);
                    }
                }
                BlockKind::System => prefixed(&mut out, "> ", &lines_to_plain(&b.raw)),
            }
        }
        out
    }

    fn focus_block(&mut self, bi: usize) {
        self.reveal(bi);
        self.selected = Some(bi);
        let Some(b) = self.blocks.get(bi) else { return };
        let mut covered = 1;
        for at in (0..b.chunks.as_ref().map_or(1, |c| c.len())).rev() {
            if self.blocks[bi].chunks.is_some() && covered >= self.view.0 {
                break;
            }
            self.wrap_unit(bi, at, None);
            let (from, to) = self.blocks[bi].chunk_rows(at);
            covered += to - from;
        }
        self.wrap_rows_from(bi + 1, self.view.1);
        self.offset = self
            .total
            .saturating_sub(self.index.start(bi) + self.blocks[bi].height);
    }

    pub fn select_next(&mut self) {
        let shown = |b: &Block| !b.hidden;
        let to = match self.selected {
            Some(i) => self.blocks.iter().skip(i + 1).position(shown).map_or(i, |n| i + 1 + n),
            None => self.blocks.iter().rposition(shown).unwrap_or(0),
        };
        if to < self.blocks.len() {
            self.focus_block(to);
        }
    }
    pub fn select_prev(&mut self) {
        let shown = |b: &Block| !b.hidden;
        let to = match self.selected {
            Some(i) => self.blocks[..i.min(self.blocks.len())].iter().rposition(shown).unwrap_or(i),
            None => self.blocks.iter().rposition(shown).unwrap_or(0),
        };
        if to < self.blocks.len() {
            self.focus_block(to);
        }
    }
    pub fn select_next_user(&mut self) {
        let start = self.selected.map_or(0, |i| i + 1);
        if let Some(&i) = self.users.get(self.users.partition_point(|&u| u < start)) {
            self.focus_block(i);
        }
    }
    pub fn select_prev_user(&mut self) {
        let end = self
            .selected
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let upto = &self.users[..self.users.partition_point(|&u| u <= end)];
        if let Some(i) = upto
            .iter()
            .rev()
            .copied()
            .find(|&u| Some(u) != self.selected)
            .or(upto.last().copied())
        {
            self.focus_block(i);
        }
    }
    pub fn select_first(&mut self) {
        if !self.blocks.is_empty() {
            self.selected = Some(0);
            self.wrap_rows_from(0, self.view.1);
            self.offset = self.total;
        }
    }

    fn wrap_rows_from(&mut self, first: usize, rows: usize) {
        let mut covered = 0;
        for bi in first..self.blocks.len() {
            if covered >= rows {
                break;
            }
            self.wrap_rows_held(bi, 0, rows - covered, None);
            covered += self.blocks[bi].height;
        }
    }

    pub fn expand_last_tool(&mut self) -> bool {
        let Some(i) = self
            .blocks
            .iter()
            .rposition(|b| b.kind == BlockKind::Tool && b.compact.is_some())
        else {
            return false;
        };
        // A call inside a folded run is asked for its output, never to hide it: its run is opened,
        // its output too unless a failed call already shows it, and it is brought into view.
        if self.blocks[i].hidden {
            self.reveal(i);
            if self.blocks[i].folded {
                self.refold(i, false);
            }
            self.focus_block(i);
            return true;
        }
        self.selected = Some(i);
        self.toggle_fold_selected()
    }

    pub fn selected_copy_text(&self) -> Option<String> {
        let b = self.blocks.get(self.selected?)?;
        Some(
            b.full_output
                .clone()
                .unwrap_or_else(|| copy_text_without_chrome(&b.raw)),
        )
    }

    #[cfg(test)]
    pub fn filter_matches(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return (0..self.blocks.len()).collect();
        }
        self.scan_from(&mut Find::new(query), 0)
            .into_iter()
            .map(|(i, _)| i)
            .collect()
    }

    fn scan_from(&self, find: &mut Find, start: usize) -> Vec<(usize, Resume)> {
        (start..self.blocks.len())
            .filter_map(|i| Some((i, find.search(&self.blocks[i], (0, 0), false)?)))
            .collect()
    }

    pub fn find_matches(&mut self, query: &str) -> Vec<usize> {
        let mut find = Find::new(query);
        if find.needle.is_empty() {
            return (0..self.blocks.len()).collect();
        }
        while self
            .finds
            .last()
            .is_some_and(|s| !find.needle.contains(s.0.as_str()))
        {
            self.finds.pop();
        }
        let blocks = &self.blocks;
        let (hits, exact) = match self.finds.last() {
            None => (self.scan_from(&mut find, 0), false),
            Some(FindSet(prev, prev_hits, upto)) => {
                let exact = *prev == find.needle;
                let tail = blocks.partition_point(|b| b.id < *upto);
                let (mut hits, mut lo) = (Vec::new(), 0);
                for &(id, from) in prev_hits {
                    let Ok(at) = blocks[lo..tail].binary_search_by_key(&id, |b| b.id) else {
                        continue;
                    };
                    lo += at + 1;
                    let m = if exact {
                        Some(from)
                    } else {
                        find.search(&blocks[lo - 1], from, false)
                    };
                    if let Some(f) = m {
                        hits.push((lo - 1, f));
                    }
                }
                hits.extend(self.scan_from(&mut find, tail));
                (hits, exact)
            }
        };
        if exact || self.finds.len() == FIND_DEPTH {
            self.finds
                .remove(if exact { self.finds.len() - 1 } else { 0 });
        }
        let kept = hits.iter().map(|&(i, f)| (blocks[i].id, f)).collect();
        self.finds.push(FindSet(find.needle, kept, self.next_id));
        hits.into_iter().map(|(i, _)| i).collect()
    }

    #[cfg(test)]
    pub fn select_block(&mut self, bi: usize) {
        if bi < self.blocks.len() {
            self.focus_block(bi);
        }
    }

    pub fn select_find_match(&mut self, bi: usize) {
        let head = |t: &Self, bi: usize| (0..bi).rev().find(|&h| t.blocks[h].run > 0);
        let was = self.found_in.take().and_then(|id| self.blocks.binary_search_by_key(&id, |b| b.id).ok());
        let closed = self.blocks.get(bi).is_some_and(|b| b.hidden).then(|| head(self, bi)).flatten();
        if let Some(h) = was.filter(|&h| !(h..=h + self.blocks[h].run).contains(&bi)) {
            self.set_run_open(h, false);
        }
        self.found_in = closed.or(was.filter(|&h| (h..=h + self.blocks[h].run).contains(&bi))).map(|h| self.blocks[h].id);
        let Some(b) = self.blocks.get(bi) else { return };
        if b.kind == BlockKind::Tool && b.folded && b.compact.is_some() {
            self.refold(bi, false);
        }
        self.focus_block(bi);
    }

    pub fn block_preview(&self, i: usize, query: &str) -> Option<String> {
        let (b, q) = (self.blocks.get(i)?, query.trim());
        let mut find = Find::new(q);
        let clean = |l: &str| strip_escapes(l).replace('\t', " ").trim().to_owned();
        if !q.is_empty() {
            let at = self
                .finds
                .iter()
                .rev()
                .find(|s| s.0 == find.needle)
                .and_then(|s| {
                    s.1.binary_search_by_key(&b.id, |h| h.0)
                        .ok()
                        .map(|k| s.1[k].1)
                });
            if find.search(b, at.unwrap_or_default(), true).is_some() {
                if let Some(line) = find.line.take() {
                    return Some(clean(&line));
                }
            }
        }
        let mut first = None;
        b.search_pieces((0, 0), &mut find.text, |piece, _, raw| {
            let at = piece.split('\n').position(|l| !l.trim().is_empty());
            first = at.and_then(|at| raw.unwrap_or(piece).split('\n').nth(at).map(clean));
            first.is_some()
        });
        Some(first.unwrap_or_default())
    }

    fn drop_selectables(&mut self) {
        for id in std::mem::take(&mut self.selectable_built) {
            if let Ok(bi) = self.blocks.binary_search_by_key(&id, |b| b.id) {
                self.blocks[bi].selectable = None;
            }
        }
    }

    fn selectable(&mut self, bi: usize) -> Option<&str> {
        let b = self.blocks.get_mut(bi)?;
        if b.selectable.is_none() {
            self.selectable_built.push(b.id);
            b.selectable = Some(lines_to_plain(b.source_lines()));
        }
        b.selectable.as_deref()
    }

    pub fn begin_text_selection_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.drop_selectables();
        let Some(p) = self.hit_test(line_idx, x) else {
            return false;
        };
        self.text_selection = Some(Selection::press(p));
        true
    }

    fn select_range_at(
        &mut self,
        line_idx: usize,
        x: usize,
        bounds: fn(&str, usize) -> (usize, usize),
    ) -> bool {
        self.clear_text_selection();
        if !self.begin_text_selection_at(line_idx, x) {
            return false;
        }
        let p = self.text_selection.unwrap().anchor;
        let Some(text) = self.selectable(p.block) else {
            return false;
        };
        let (start, end) = bounds(text, p.offset);
        if start >= end {
            return false;
        }
        self.text_selection = Some(Selection::range(
            TextPoint { offset: start, ..p },
            TextPoint {
                offset: end - 1,
                ..p
            },
        ));
        true
    }

    pub fn update_text_selection_at(&mut self, line_idx: usize, x: usize) -> bool {
        let Some(p) = self.hit_test(line_idx, x) else {
            return false;
        };
        let Some(sel) = &mut self.text_selection else {
            return false;
        };
        sel.drag_to(p);
        true
    }

    pub fn finish_text_selection(&mut self) {
        self.text_selection = self.text_selection.filter(|s| !s.is_empty());
        if self.text_selection.is_none() {
            self.drop_selectables();
        }
    }

    fn row(&mut self, line_idx: usize) -> Option<(usize, CachedLineMap)> {
        let (block, li) = self.locate(line_idx)?;
        let (at, row) = self.blocks[block].chunk_row(li);
        if self.blocks[block]
            .wrapped_row(at, row, self.width)
            .is_none()
        {
            let held = self.held_block();
            self.wrap_rows_held(block, li, li + 1, held);
        }
        Some((
            block,
            self.blocks[block].wrapped_row(at, row, self.width)?.1?,
        ))
    }

    fn hit_test(&mut self, line_idx: usize, x: usize) -> Option<TextPoint> {
        let (block, map) = self.row(line_idx)?;
        let text = self.selectable(block)?.get(map.byte_start..map.byte_end)?;
        let offset = map.start + col_to_pos(text, x.saturating_sub(map.x_offset), cell_width).0;
        Some(TextPoint {
            block,
            offset: offset.min(map.end),
        })
    }

    pub fn selection_columns(&mut self, line_idx: usize) -> Option<(usize, usize)> {
        let (start, end) = self.text_selection?.bounds()?;
        let (block, map) = self.row(line_idx)?;
        if !(start.block..=end.block).contains(&block) {
            return None;
        }
        let (rs, re) = covered_chars(start, end, block, self.blocks.get(block)?.selectable_chars);
        let text = self.selectable(block)?.get(map.byte_start..map.byte_end)?;
        let (ls, le) = (rs.clamp(map.start, map.end), re.clamp(map.start, map.end));
        if ls >= le {
            return None;
        }
        let col = |off| {
            text[..char_to_byte(text, off)]
                .graphemes(true)
                .map(cell_width)
                .sum::<usize>()
        };
        let (sc, ec) = (
            map.x_offset + col(ls - map.start),
            map.x_offset + col(le - map.start),
        );
        Some((sc, ec.max(sc + 1)))
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.text_selection?.bounds()?;
        if start.block >= self.blocks.len() || end.block >= self.blocks.len() {
            return None;
        }
        let parts: Vec<String> = (start.block..=end.block)
            .filter(|&bi| !self.blocks[bi].hidden)
            .map(|bi| {
                let b = &self.blocks[bi];
                let (from, to) = covered_chars(start, end, bi, b.selectable_chars);
                let text = match &b.selectable {
                    Some(t) => std::borrow::Cow::Borrowed(t.as_str()),
                    None => std::borrow::Cow::Owned(lines_to_plain(b.source_lines())),
                };
                slice_block_chars(b, &text, from, to)
            })
            .collect();
        Some(parts.join("\n\n"))
    }

    fn sticky_user_block_idx(&mut self, view_start_line: usize) -> Option<usize> {
        let bi = self.locate(view_start_line).map_or(0, |(bi, _)| bi);
        let above = &self.users[..self.users.partition_point(|&u| u <= bi)];
        above
            .iter()
            .rev()
            .take(2)
            .copied()
            .find(|&u| self.index.start(u) < view_start_line)
    }

    #[cfg(test)]
    pub fn is_selected_block_for_line(&mut self, line_idx: usize) -> bool {
        self.selected
            .is_some_and(|sel| self.locate(line_idx).map(|(bi, _)| bi) == Some(sel))
    }
}

/// What the line that counts a run starts with: closed, then open.
const RUN_MARK: [&str; 2] = ["▸ ", "▾ "];

fn run_line(calls: usize, failed: usize, open: bool) -> Line<'static> {
    let dim = Style::new().fg(theme::DIM);
    let mut spans = vec![
        Span::styled(RUN_MARK[usize::from(open)], dim),
        Span::styled(format!("{calls} tool calls"), dim),
    ];
    if failed > 0 {
        spans.push(Span::styled(format!(" · {failed} failed"), Style::new().fg(theme::ERR)));
    }
    Line::from(spans)
}

fn open_view(compact: &[Line<'static>], output: &str) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::DIM);
    let mut lines = vec![compact
        .first()
        .cloned()
        .unwrap_or_else(|| Line::from("tool"))];
    lines.extend(
        output
            .lines()
            .take(80)
            .map(|l| Line::from(Span::styled(format!("  {}", strip_escapes(l)), dim))),
    );
    let total = output.lines().count();
    if total > 80 {
        lines.push(Line::from(Span::styled(
            format!("  … {} more lines", total - 80),
            dim.add_modifier(Modifier::ITALIC),
        )));
    }
    lines
}

fn is_rail_line(l: &Line<'static>) -> bool {
    l.spans.len() >= 2 && l.spans[0].content.as_ref() == "│ "
}
fn is_fence_label(l: &Line<'static>) -> bool {
    is_rail_line(l) && l.spans.len() == 2 && l.spans[1].style == crate::ui::markdown::FENCE_LABEL
}
fn lines_to_plain(lines: &[Line<'static>]) -> String {
    let mut out = String::new();
    push_plain(&mut out, lines);
    out
}
fn plain_chars(lines: &[Line<'static>]) -> usize {
    lines
        .iter()
        .flat_map(|l| &l.spans)
        .map(|s| str_chars(&s.content))
        .sum::<usize>()
        + lines.len().saturating_sub(1)
}
fn push_plain(out: &mut String, lines: &[Line<'static>]) {
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        line.spans.iter().for_each(|s| out.push_str(&s.content));
    }
}

fn slice_block_chars(block: &Block, text: &str, from: usize, to: usize) -> String {
    let source = block.source_lines();
    let is_label = |i: usize| source.get(i).is_some_and(is_fence_label);
    let (mut out, mut pos) = (String::new(), 0);
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            if (from..to).contains(&pos) && !is_label(i - 1) {
                out.push('\n');
            }
            pos += 1;
        }
        let skip = if is_label(i) {
            usize::MAX
        } else if source.get(i).is_some_and(is_rail_line) {
            2
        } else {
            0
        };
        for (j, ch) in line.chars().enumerate() {
            if j >= skip && (from..to).contains(&(pos + j)) {
                out.push(ch);
            }
        }
        pos += str_chars(line);
    }
    out
}

fn copy_text_without_chrome(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .filter(|l| !is_fence_label(l))
        .map(|l| {
            l.spans
                .iter()
                .skip(usize::from(is_rail_line(l)))
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

type Resume = (usize, usize);

struct FindSet(String, Vec<(u64, Resume)>, u64);

struct Find {
    needle: String,
    ascii: bool,
    probe: Option<(u8, usize)>,
    text: String,
    lowered: String,
    line: Option<String>,
}

fn pick_probe(needle: &[u8], ok: impl Fn(usize, u8) -> bool) -> Option<(u8, usize)> {
    needle
        .iter()
        .copied()
        .enumerate()
        .filter(|&(i, b)| ok(i, b))
        .max_by_key(|&(_, b)| {
            b"etaonsrhldcumfpgwybvxjqz"
                .iter()
                .position(|&r| r == b)
                .unwrap_or(24)
        })
        .map(|(i, b)| (b, i))
}

#[inline]
fn find_byte_ci(p: u8, hay: &[u8]) -> Option<usize> {
    let up = p.to_ascii_uppercase();
    if p == up {
        memchr::memchr(p, hay)
    } else {
        memchr::memchr2(p, up, hay)
    }
}

impl Find {
    fn new(query: &str) -> Self {
        let needle = query.to_lowercase();
        let probe = pick_probe(needle.as_bytes(), |_, b| {
            b.is_ascii() && !matches!(b, b'k' | b'i' | b' ' | b'\t' | b'\n')
        });
        Self {
            ascii: needle.is_ascii(),
            needle,
            probe,
            text: String::new(),
            lowered: String::new(),
            line: None,
        }
    }

    fn search(&mut self, b: &Block, from: Resume, keep: bool) -> Option<Resume> {
        #[cfg(test)]
        FIND_SCANS.with(|c| c.set(c.get() + 1));
        if memchr::memchr(b'\n', self.needle.as_bytes()).is_some() {
            b.search_text_into(&mut self.text);
            let at = match_line(
                &self.text,
                &mut self.lowered,
                &self.needle,
                self.ascii,
                None,
                keep,
            )?;
            if keep {
                self.line = match &b.full_output {
                    None => nth_line(&self.text, at).map(str::to_owned),
                    Some(out) => {
                        let h = b.compact.as_deref().map(lines_to_plain).unwrap_or_default();
                        let slots = usize::from(!h.is_empty())
                            * (memchr::memchr_iter(b'\n', h.as_bytes()).count() + 1);
                        let line = if at < slots {
                            nth_line(&h, at)
                        } else {
                            nth_line(out, at - slots)
                        };
                        line.map(str::to_owned)
                    }
                };
            }
            return Some((0, 0));
        }
        let mut found = None;
        b.search_pieces(from, &mut self.text, |piece, start, raw| {
            let Some(at) = match_line(
                piece,
                &mut self.lowered,
                &self.needle,
                self.ascii,
                self.probe,
                keep,
            ) else {
                return false;
            };
            if keep {
                self.line = nth_line(raw.unwrap_or(piece), at).map(str::to_owned);
            }
            found = Some(start);
            true
        });
        found
    }
}

fn nth_line(s: &str, n: usize) -> Option<&str> {
    let mut iter = memchr::memchr_iter(b'\n', s.as_bytes());
    let start = if n == 0 { 0 } else { iter.nth(n - 1)? + 1 };
    Some(&s[start..iter.next().unwrap_or(s.len())])
}

fn match_line(
    text: &str,
    lowered: &mut String,
    needle: &str,
    ascii: bool,
    probe: Option<(u8, usize)>,
    lines: bool,
) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let (hay, nb) = (text.as_bytes(), needle.as_bytes());
    let line_of = |b: &[u8], at| {
        if lines {
            memchr::memchr_iter(b'\n', &b[..at]).count()
        } else {
            0
        }
    };
    if ascii {
        let n = nb.len();
        if hay.len() < n {
            return None;
        }
        let special = || {
            memchr::memchr2(b'k', b'i', nb).is_some()
                && memchr::memchr2(0xB0, 0xAA, hay).is_some()
                && text.contains(lowers_into_ascii)
        };
        let (p, pos) = match probe {
            Some(pr) => pr,
            None if !special() => pick_probe(nb, |_, _| true).unwrap_or((nb[0], 0)),
            None => (0, usize::MAX),
        };
        if pos != usize::MAX {
            let limit = hay.len() - (n - 1 - pos);
            let mut at = find_byte_ci(p, &hay[pos..limit])?;
            if probe.is_none() || !special() {
                if n > 1 && !hay[at..at + n].eq_ignore_ascii_case(nb) {
                    let next_at = pos + at + 1;
                    let (p2, pos2) = pick_probe(nb, |i, _| i != pos).unwrap_or((nb[0], 0));
                    let (base, scan, up) = (
                        next_at - pos,
                        hay.get(next_at..limit)?,
                        p.to_ascii_uppercase(),
                    );
                    let ok = |r: usize| {
                        let s = base + r;
                        hay[s + pos2].to_ascii_lowercase() == p2
                            && hay[s..s + n].eq_ignore_ascii_case(nb)
                    };
                    at = base
                        + if p == up {
                            memchr::memchr_iter(p, scan).find(|&r| ok(r))?
                        } else {
                            memchr::memchr2_iter(p, up, scan).find(|&r| ok(r))?
                        };
                }
                return Some(line_of(hay, at));
            }
        }
    } else if let Some((p, _)) = probe {
        find_byte_ci(p, hay)?;
    }
    lowercase_into(text, lowered);
    if !lines {
        return lowered.contains(needle).then_some(0);
    }
    Some(line_of(lowered.as_bytes(), lowered.find(needle)?))
}

fn lowers_into_ascii(ch: char) -> bool {
    matches!(ch, '\u{212A}' | '\u{130}')
}

// SWAR ASCII lowercasing (8 bytes/word) for opt-level="z"/"s" release builds.
fn lowercase_ascii(text: &mut str) {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    // SAFETY: only ASCII 'A'..='Z' bytes are modified to 'a'..='z', preserving UTF-8.
    let bytes = unsafe { text.as_bytes_mut() };
    // SAFETY: every bit pattern is a valid u64.
    let (head, words, tail) = unsafe { bytes.align_to_mut::<u64>() };
    head.make_ascii_lowercase();
    for word in words {
        let low = *word & (ONES * 0x7F);
        let upper = !*word
            & (low + ONES * u64::from(0x80 - b'A'))
            & !(low + ONES * u64::from(0x7F - b'Z'))
            & (ONES * 0x80);
        *word |= upper >> 2;
    }
    tail.make_ascii_lowercase();
}

fn lowercase_into(text: &str, out: &mut String) {
    out.clear();
    if text.contains('Σ') {
        out.push_str(&text.to_lowercase());
        return;
    }
    out.reserve(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let (ascii, start) = (ascii_prefix(rest.as_bytes()), out.len());
        out.push_str(&rest[..ascii]);
        lowercase_ascii(&mut out[start..]);
        let mut chars = rest[ascii..].chars();
        if let Some(ch) = chars.next() {
            out.extend(ch.to_lowercase());
        }
        rest = chars.as_str();
    }
}

pub fn wrap_lines(lines: &[Line<'static>], width: u16) -> Vec<Line<'static>> {
    let (mut out, mut maps) = (Vec::new(), Vec::new());
    wrap_lines_into(lines, width, (0, 0), &mut out, &mut maps);
    out
}

#[cfg(test)]
fn wrap_lines_mapped(
    lines: &[Line<'static>],
    width: u16,
) -> (Vec<Line<'static>>, Vec<Option<CachedLineMap>>) {
    let (mut out, mut maps) = (Vec::new(), Vec::new());
    wrap_lines_into(lines, width, (0, 0), &mut out, &mut maps);
    (out, maps)
}

fn for_each_grapheme(text: &str, mut f: impl FnMut(usize, Result<&[u8], &str>)) {
    let bytes = text.as_bytes();
    let splits = |at: usize| {
        at == bytes.len()
            || (bytes[at - 1].is_ascii() && bytes[at].is_ascii() && bytes[at - 1..=at] != *b"\r\n")
    };
    let mut at = 0;
    while at < bytes.len() {
        let ascii = at + ascii_prefix(&bytes[at..]);
        let mut end = if ascii == bytes.len() {
            ascii
        } else {
            ascii.saturating_sub(1).max(at)
        };
        if let Some(cr) = memchr::memchr(b'\r', &bytes[at..end]).map(|p| at + p) {
            if let Some(crlf) = text[cr..end.min(bytes.len() - 1) + 1].find("\r\n") {
                end = cr + crlf;
            }
        }
        if end > at {
            f(at, Ok(&bytes[at..end]));
            at = end;
            continue;
        }
        end = at + 1;
        while !splits(end) {
            end += 1;
        }
        for (offset, g) in text[at..end].grapheme_indices(true) {
            f(at + offset, Err(g));
        }
        at = end;
    }
}

fn ascii_prefix(bytes: &[u8]) -> usize {
    let mut at = 0;
    for &w in bytes.as_chunks::<8>().0 {
        if u64::from_ne_bytes(w) & 0x8080_8080_8080_8080 != 0 {
            break;
        }
        at += 8;
    }
    at + bytes[at..].iter().take_while(|b| b.is_ascii()).count()
}

// SWAR cell-width sum over ASCII bytes (8 bytes/word).
fn ascii_run_cells(bytes: &[u8]) -> usize {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH: u64 = ONES << 7;
    let eq = |w: u64, b: u8| 8 - (((w ^ (ONES * u64::from(b))) + ONES * 0x7f) & HIGH).count_ones();
    let (words, rem) = bytes.as_chunks::<8>();
    let mut cells = 0u32;
    for &word in words {
        let w = u64::from_ne_bytes(word);
        cells +=
            ((w + ONES * 0x60) & HIGH).count_ones() - eq(w, 0x7f) + eq(w, b'\t') * TAB_WIDTH as u32;
    }
    (cells + rem.iter().map(|&b| ascii_cells(b) as u32).sum::<u32>()) as usize
}

fn ascii_cells(byte: u8) -> usize {
    match byte {
        b'\t' => TAB_WIDTH,
        0x20..=0x7e => 1,
        _ => 0,
    }
}

fn wrap_lines_into(
    lines: &[Line<'static>],
    width: u16,
    start: (usize, usize),
    out: &mut Vec<Line<'static>>,
    maps: &mut Vec<Option<CachedLineMap>>,
) {
    let width = width.max(8) as usize;
    out.reserve(lines.len());
    maps.reserve(lines.len());
    let (mut l_char, mut l_byte) = start;
    let (mut joined, mut units) = (String::new(), Vec::new());
    let plain_ok = |s: &str, lim: usize| {
        !s.is_empty()
            && s.len() <= lim
            && s.is_ascii()
            && memchr::memchr(b'\t', s.as_bytes()).is_none()
    };
    let mk_map = |lc, lb, fc, tc, fb, tb, x_offset| {
        Some(CachedLineMap {
            start: lc + fc,
            end: lc + tc,
            byte_start: lb + fb,
            byte_end: lb + tb,
            x_offset,
        })
    };
    for line in lines {
        let fast = match line.spans.as_slice() {
            [s] if plain_ok(&s.content, width) => {
                Some((vec![s.clone()], s.content.len(), s.content.len()))
            }
            [r, c]
                if r.content == "│ " && r.style != c.style && plain_ok(&c.content, width - 2) =>
            {
                Some((
                    vec![r.clone(), c.clone()],
                    2 + c.content.len(),
                    4 + c.content.len(),
                ))
            }
            _ => None,
        };
        if let Some((spans, chars, bytes)) = fast {
            out.push(Line::from(spans));
            maps.push(mk_map(l_char, l_byte, 0, chars, 0, bytes, 0));
            l_char += chars + 1;
            l_byte += bytes + 1;
            continue;
        }
        let plain: &str = match line.spans.as_slice() {
            [] => "",
            [s] => &s.content,
            spans => {
                joined.clear();
                spans.iter().for_each(|s| joined.push_str(&s.content));
                &joined
            }
        };
        if plain.is_empty() {
            out.push(Line::default());
            maps.push(mk_map(l_char, l_byte, 0, 0, 0, 0, 0));
            l_char += 1;
            l_byte += 1;
            continue;
        }
        let indent = hanging_indent(plain, width);
        let rail = rail_of(line);
        let mut cursor = (0usize, 0usize);
        let mut emit = |fc, tc, fb, tb, first: bool, single: Option<Style>| {
            let ri = if first { 0 } else { indent };
            let row = if let Some(style) = single {
                let body = Span::styled(plain[fb..tb].to_owned(), style);
                Line::from(if ri > 0 {
                    vec![indent_span(ri), body]
                } else {
                    vec![body]
                })
            } else {
                rebuild(&line.spans, fb, tb, &mut cursor, ri, rail)
            };
            out.push(row);
            maps.push(mk_map(l_char, l_byte, fc, tc, fb, tb, ri));
        };
        let bytes = plain.as_bytes();
        let line_chars;
        if plain.is_ascii() {
            line_chars = bytes.len();
            let printable = is_printable_ascii(bytes);
            let single = match line.spans.as_slice() {
                [s] if printable => Some(s.style),
                _ => None,
            };
            let (mut s, mut first) = (0, true);
            while s < bytes.len() {
                let avail = if first { width } else { width - indent };
                let cut = if printable {
                    ascii_wrap_cut(bytes, s, avail)
                } else {
                    greedy_cut(s, bytes.len(), avail, false, |i| {
                        (ascii_cells(bytes[i]), matches!(bytes[i], b' ' | b'\t'))
                    })
                };
                emit(s, cut, s, cut, first, single);
                (s, first) = (cut, false);
            }
        } else {
            units.clear();
            let mut chars = 0;
            for_each_grapheme(plain, |bs, g| match g {
                Ok(b) => {
                    units.extend(b.iter().enumerate().map(|(i, &c)| {
                        (
                            chars + i,
                            bs + i,
                            ascii_cells(c),
                            (c as char).is_whitespace(),
                        )
                    }));
                    chars += b.len();
                }
                Err(c) => {
                    units.push((chars, bs, cell_width(c), c.chars().all(char::is_whitespace)));
                    chars += str_chars(c);
                }
            });
            line_chars = chars;
            let (mut s, mut first) = (0, true);
            while s < units.len() {
                let avail = if first { width } else { width - indent };
                let cut = greedy_cut(s, units.len(), avail, false, |i| (units[i].2, units[i].3));
                let (tc, tb) = units.get(cut).map_or((chars, plain.len()), |u| (u.0, u.1));
                emit(units[s].0, tc, units[s].1, tb, first, None);
                (s, first) = (cut, false);
            }
        }
        l_char += line_chars + 1;
        l_byte += plain.len() + 1;
    }
}

pub(crate) fn hanging_indent(text: &str, width: usize) -> usize {
    let Some(&first) = text.as_bytes().first() else {
        return 0;
    };
    if first < 0x80 && !matches!(first, b' ' | b'\t' | b'-' | b'*' | b'0'..=b'9') {
        return 0;
    }
    let rest = text.trim_start_matches([' ', '\t']);
    let lead = indent_cells(&text[..text.len() - rest.len()]);
    let half = width / 2;
    let mut cs = rest.chars();
    let marker = match (cs.next(), cs.next()) {
        (Some('•' | '-' | '*'), Some(' ')) => 2,
        // A quote's bar: the rows its line wraps onto start under the text, behind a bar of their own.
        (Some('▎'), _) => 1,
        (Some('│'), Some(' ')) => {
            let s = cs.as_str();
            let code = indent_cells(&s[..s.len() - s.trim_start_matches([' ', '\t']).len()]);
            if lead + 2 + code < half {
                2 + code
            } else {
                2
            }
        }
        (Some(d), _) if d.is_ascii_digit() => {
            let n = rest.bytes().take_while(u8::is_ascii_digit).count();
            let sep = matches!(rest.as_bytes().get(n..n + 2), Some([b'.' | b')', b' ']));
            usize::from(sep) * (n + 2)
        }
        _ => 0,
    };
    if lead + marker < half {
        lead + marker
    } else {
        0
    }
}

fn surface_line(mut line: Line<'static>, width: u16, bg: ratatui::style::Color) -> Line<'static> {
    line.style = line.style.bg(bg);
    line.spans.iter_mut().for_each(|s| s.style = s.style.bg(bg));
    let used = line.width();
    if used < width as usize {
        line.spans
            .push(indent_span(width as usize - used).style(Style::new().bg(bg)));
    }
    line
}

fn covered_chars(s: TextPoint, e: TextPoint, bi: usize, len: usize) -> (usize, usize) {
    (
        if bi == s.block { s.offset.min(len) } else { 0 },
        if bi == e.block {
            e.offset.saturating_add(1).min(len)
        } else {
            len
        },
    )
}

fn rebuild(
    src: &[Span<'static>],
    from: usize,
    to: usize,
    cursor: &mut (usize, usize),
    indent: usize,
    rail: Option<super::text::Rail>,
) -> Line<'static> {
    while src
        .get(cursor.0)
        .is_some_and(|s| cursor.1 + s.content.len() <= from)
    {
        cursor.1 += src[cursor.0].content.len();
        cursor.0 += 1;
    }
    let cap = usize::from(indent > 0) * 2 + src.len().saturating_sub(cursor.0).clamp(1, 4);
    let mut spans = Vec::with_capacity(cap);
    push_indent_spans(&mut spans, indent, rail);
    let (mut buf, mut style, mut span_start) = (String::new(), None::<Style>, cursor.1);
    for span in &src[cursor.0.min(src.len())..] {
        if span_start >= to {
            break;
        }
        let span_end = span_start + span.content.len();
        let (lo, hi) = (from.max(span_start), to.min(span_end));
        if lo < hi {
            if let Some(cur) = style.filter(|&cur| cur != span.style) {
                spans.push(Span::styled(std::mem::take(&mut buf), cur));
            }
            style = Some(span.style);
            let text = &span.content[lo - span_start..hi - span_start];
            if buf.is_empty() {
                buf.reserve(hi - lo);
            }
            for (i, part) in text.split('\t').enumerate() {
                if i > 0 {
                    buf.push_str(&SPACES_128[..TAB_WIDTH]);
                }
                buf.push_str(part);
            }
        }
        span_start = span_end;
    }
    if let Some(cur) = style.filter(|_| !buf.is_empty()) {
        spans.push(Span::styled(buf, cur));
    }
    Line::from(spans)
}

#[cfg(test)]
mod wrap_reference;

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
    }

    const PIECES: &[&str] = &[
        "a", "word", "x1", " ", "\t", "- ", "* ", "• ", "│ ", "12. ", "3) ", ".", ")", "`", "漢",
        "かな", "e\u{301}", "\u{308}", "漢\u{301}", "\u{200d}", "🦀", "👩\u{200d}💻", "👍\u{1f3fd}",
        "❤\u{fe0f}", "🇺🇸", "🇫", "\u{1100}\u{1161}\u{11a8}", "\u{600}1", "\u{915}\u{94d}\u{937}",
        "\u{903}", "\r", "\n", "\r\n", "\u{1b}", "\u{0}", "\u{7f}", "\u{a0}", "\u{85}", "\u{3000}",
        "path/to/file.rs:214", "▎",
    ];

    fn rand_line(rng: &mut Rng) -> Line<'static> {
        let st = [Style::default(), Style::default().fg(theme::DIM), Style::default().fg(theme::CODE), Style::default().add_modifier(Modifier::BOLD)];
        let mut spans = Vec::new();
        // A line in a code block starts with its rail, and a quoted one with its bar.
        match rng.below(8) {
            0 => spans.push(Span::styled("│ ", st[1])),
            1 => spans.push(Span::styled("▎", st[1])),
            _ => {}
        }
        for _ in 0..rng.below(4) {
            let mut s = String::new();
            for _ in 0..rng.below(24) { s.push_str(PIECES[rng.below(PIECES.len())]); }
            spans.push(Span::styled(s, st[rng.below(st.len())]));
        }
        Line::from(spans)
    }

    fn text(ls: &[Line]) -> Vec<String> {
        ls.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }
    fn lv(s: &str) -> Vec<Line<'static>> { vec![Line::from(s.to_string())] }
    fn tr(w: u16) -> Transcript {
        let mut t = Transcript::new();
        t.set_width(w);
        t
    }
    fn painted(line: &Line<'static>, w: u16) -> String {
        let mut buf = Buffer::empty(Rect::new(0, 0, w, 1));
        buf.set_line(0, 0, line, w);
        (0..w).map(|x| buf[(x, 0)].symbol()).collect::<String>().trim_end().to_string()
    }

    fn awkward() -> Vec<Line<'static>> {
        let raw = [
            "plain prose that runs well past any narrow width you could pick",
            "short",
            "",
            "• a bullet whose continuation rows hang under the marker text",
            "12. a numbered item that also hangs once it wraps around",
            "\tindented\twith\ttabs between words that wrap",
            "漢字テキストと english mixed 漢字テキスト wraps on wide cells",
            "e\u{301}e\u{301} 👩\u{200d}💻👩\u{200d}💻 emoji 👩\u{200d}💻 and marks",
            "a_single_unbroken_token_far_longer_than_the_row_it_lands_in",
            "bell\u{7} and esc\u{1b} controls",
        ];
        let mut v: Vec<Line<'static>> = raw.into_iter().map(Line::from).collect();
        v.push(Line::from(vec![Span::raw("joined e"), Span::raw("\u{301} across spans é")]));
        v
    }

    fn chunked_tr(lines: usize, w: u16) -> Transcript {
        set_chunk_lines(Some(4));
        let mut t = tr(w);
        t.push_user(lv("summarize the ledger"));
        t.push_assistant((0..lines).map(|n| Line::from(format!("line {n:05} of reply long enough to wrap below eighty cols"))).collect());
        set_chunk_lines(None);
        t
    }

    #[test]
    fn the_wrapper_splits_every_line_as_the_segmenter_wraps_it() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..1_500 {
            let mut ls: Vec<Line<'static>> = (0..1 + rng.below(4)).map(|_| rand_line(&mut rng)).collect();
            ls.extend(ls.clone());
            let meas = LineCells::measure(&ls);
            for (l, &c) in ls.iter().zip(&meas.cells) {
                let want = wrap_reference::line_cells(l);
                assert_eq!((line_cells(l), c as usize), (want, want), "case {case}");
            }
            for w in [1, 8, 9, 13, 24, 40, 80, 120] {
                assert_eq!(wrap_lines_mapped(&ls, w), wrap_reference::wrap_lines_mapped(&ls, w), "c={case} w={w}");
            }
        }
    }

    #[test]
    fn chunked_wrapping_estimates_paint_oracle_and_row_refs() {
        use ratatui::widgets::{Paragraph, Widget};
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut ls = awkward();
        ls.extend((0..30).map(|_| rand_line(&mut rng)));
        let rows_maps = |b: &mut Block, w: u16| {
            b.ensure_cache(w);
            b.height = b.wrapped_height();
            (0..b.height).map(|r| {
                let (at, into) = b.chunk_row(r);
                let (l, m) = b.wrapped_row(at, into, w).unwrap();
                (l.clone(), m)
            }).collect::<Vec<_>>()
        };
        for kind in [BlockKind::User, BlockKind::Assistant] {
            set_chunk_lines(None);
            let mut whole = Block::new(kind, ls.clone());
            for sz in [1, 3, 7] {
                set_chunk_lines(Some(sz));
                for w in [9, 17, 40, 83] {
                    let mut ch = Block::new(kind, ls.clone());
                    let est = ch.measure(w);
                    let got = rows_maps(&mut ch, w);
                    assert!(est <= got.len() && got == rows_maps(&mut whole, w) && ch.measure(w) == got.len());
                }
            }
        }
        set_chunk_lines(None);

        let most = |w: u16| 20 + 2 * 4 * 80usize.div_ceil(usize::from(w));
        let mut t = chunked_tr(2_000, 80);
        let w0 = rows_wrapped();
        t.settle_view(20, 0);
        assert!(rows_wrapped() - w0 <= most(80));
        t.scroll_up(1_500);
        t.settle_view(20, 0);
        let src_at = |t: &mut Transcript, r: usize| -> Option<usize> {
            let (b, m) = t.row(r)?;
            let txt = t.row_text(b, m)?.to_string();
            let full = lines_to_plain(t.blocks[b].source_lines());
            (!txt.is_empty()).then(|| full[..m.byte_start].matches('\n').count())
        };
        let bot = t.len() - t.offset();
        let shown = src_at(&mut t, bot - 1).unwrap();
        for w in [40, 120, 33, 80] {
            let anc = t.anchor_at(t.offset()).unwrap();
            t.set_width(w);
            let off = t.resolve_anchor(anc);
            t.set_offset(off);
            let w0 = rows_wrapped();
            t.settle_view(20, 0);
            assert!(rows_wrapped() - w0 <= most(w));
            let b = t.len() - t.offset();
            assert!(src_at(&mut t, b - 1).unwrap().abs_diff(shown) < 4);
        }

        let mut t = chunked_tr(400, 50);
        t.scroll_up(300);
        t.settle_view(12, 0);
        let s = t.len() - t.offset() - 12;
        let area = Rect::new(0, 0, 50, 12);
        let mut refs = Vec::new();
        t.paint_rows(&mut Buffer::empty(area), area, s, s + 12, None, &mut refs);
        let row_txt = |t: &mut Transcript, at: Option<RowRef>| {
            let r = t.line_of(at?)?;
            let (b, m) = t.row(r)?;
            t.row_text(b, m).map(str::to_string)
        };
        let before: Vec<_> = refs.iter().map(|&a| row_txt(&mut t, a)).collect();
        t.scroll_up(40);
        assert_eq!(refs.iter().map(|&a| row_txt(&mut t, a)).collect::<Vec<_>>(), before);

        let mut t = tr(30);
        t.push_user(awkward());
        t.push_assistant(crate::ui::markdown::render("A reply.\n\n```rust\nfn a() {}\n```"));
        t.push_tool(lv("✗ bash"), "first\n\tsecond 漢字\n".into(), false);
        t.wrap_all();
        for b in &t.blocks {
            let sel = lines_to_plain(b.source_lines());
            assert_eq!(sel.chars().count(), b.selectable_chars);
            let cs: Vec<char> = sel.chars().collect();
            for m in b.cache_maps.iter().flatten() {
                assert_eq!(&sel[m.byte_start..m.byte_end], cs[m.start..m.end].iter().collect::<String>());
            }
        }
        let tot = t.lines().len();
        for sel in [None, Some(1)] {
            for (s, e) in [(0, tot), (3, 17)] {
                let area = Rect::new(1, 2, 30, (e - s) as u16);
                let mut exp = Buffer::empty(Rect::new(0, 0, 32, area.bottom() + 1));
                let (mut got, mut ls, mut rs) = (exp.clone(), Vec::new(), Vec::new());
                t.fill_viewport(&mut ls, s, e, sel);
                Paragraph::new(ls).render(area, &mut exp);
                t.paint_rows(&mut got, area, s, e, sel, &mut rs);
                assert_eq!(got, exp);
                assert_eq!(rs.iter().map(|a| a.and_then(|r| t.line_of(r))).collect::<Vec<_>>(), (s..e).map(Some).collect::<Vec<_>>());
            }
        }
        t.selected = Some(1);
        let b1 = t.index.start(1);
        assert!(t.is_selected_block_for_line(b1) && !t.is_selected_block_for_line(0));
        let prompt = t.index.start(0)..t.index.start(1);
        let mut all_refs = Vec::new();
        let full = Rect::new(0, 0, 30, tot as u16);
        t.paint_rows(&mut Buffer::empty(full), full, 0, tot, None, &mut all_refs);
        assert!(t.pop_last_user());
        assert!(all_refs[prompt].iter().all(|&r| r.and_then(|x| t.line_of(x)).is_none()));
    }

    #[test]
    fn wrap_budget_eviction_paging_and_accounting() {
        let mut unw = Transcript::new();
        unw.eager = true;
        unw.push_tool(lv("✓ bash"), "a\nb".into(), true);
        assert!(unw.toggle_fold_at(0) && unw.wrapped_rows == 0);

        let mut t = tr(40);
        t.wrap_budget = Some(10);
        for i in 0..20 { t.push_assistant(lv(&format!("reply {i}"))); }
        let show = |t: &mut Transcript, first: usize| {
            t.set_offset(40 - 2 * first - 4);
            t.settle_view(4, 0);
            (0..20).filter(|&i| t.blocks[i].is_wrapped_at(40)).collect::<Vec<_>>()
        };
        assert_eq!(show(&mut t, 0), [0, 1]);
        assert_eq!(show(&mut t, 3), [0, 1, 3, 4]);
        assert_eq!(show(&mut t, 4), [0, 1, 3, 4, 5]);
        assert_eq!(show(&mut t, 6), [3, 4, 5, 6, 7]);
        assert_eq!((t.dropped_wraps, t.wrapped_rows), (2, 10));

        let (mut t, mut eager) = (tr(40), tr(40));
        (t.wrap_budget, eager.eager) = (Some(120), true);
        for i in 0..300 {
            let s = format!("reply{i:<16} {} {}", "b".repeat(21), "c".repeat(21));
            t.push_assistant(lv(&s));
            eager.push_assistant(lv(&s));
            t.push_user(lv(&format!("p {i}")));
            eager.push_user(lv(&format!("p {i}")));
        }
        t.settle_view(30, 0);
        t.set_offset(t.len() - 30);
        loop {
            t.settle_view(30, 0);
            let (f, l) = t.window(0, 0).unwrap();
            assert!(t.blocks[f..=l].iter().all(|b| b.is_wrapped_at(40)));
            let in_view: usize = t.blocks[f..=l].iter().map(|b| b.height).sum();
            let held: usize = t.blocks.iter().map(|b| b.cache.len()).sum();
            assert!(held <= 120 + in_view);
            if t.offset() == 0 { break; }
            t.scroll_down(30);
        }
        assert!(t.wrapped_rows <= 120 && t.len() == eager.len());

        let exact = |t: &Transcript| {
            assert_eq!(t.wrapped_rows, t.blocks.iter().map(|b| b.cache.len()).sum::<usize>());
            assert_eq!(t.wraps.len(), t.blocks.iter().filter(|b| !b.cache.is_empty()).count());
        };
        let mut tr2 = tr(40);
        tr2.wrap_budget = Some(50);
        for i in 0..120 { tr2.push_assistant(lv(&format!("reply {i} wraps onto two rows at forty cols"))); }
        tr2.push_user(lv("prompt"));
        tr2.push_tool(lv("✓ bash"), (1..=30).map(|n| format!("l{n}\n")).collect(), true);
        tr2.settle_view(40, 0);
        let card = tr2.blocks.len() - 1;
        for k in 0..20 {
            tr2.set_width(if k % 2 == 0 { 41 } else { 40 });
            tr2.settle_view(40, 0);
            exact(&tr2);
            assert!(tr2.toggle_fold_at(card));
            tr2.settle_view(40, 0);
            exact(&tr2);
        }
        assert!(tr2.dropped_wraps > 0 && tr2.pop_last_user());
        exact(&tr2);
    }

    #[test]
    fn anchors_sticky_unread_rails_tabs_and_ansi_copy() {
        let mut t = tr(30);
        assert!(t.anchor_at(5).is_none());
        for i in 0..16 { t.push_user(lv(&format!("block {i:02} body long enough to wrap at thirty"))); }
        assert!(t.anchor_at(0).is_none());
        let anc = t.anchor_at(10).unwrap();
        let blk = t.locate(t.len() - 10).unwrap().0;
        for w in [120, 24] {
            t.set_width(w);
            let idx = t.len() - t.resolve_anchor(anc);
            assert_eq!(t.locate(idx).unwrap().0, blk);
        }

        let mut t = tr(40);
        for (i, &u) in [0, 1, 0, 0, 1, 0, 1, 1, 0].iter().enumerate() {
            let l = lv(&format!("block {i} wraps onto two rows at forty cols"));
            if u == 1 { t.push_user(l); } else { t.push_assistant(l); }
        }
        t.wrap_all();
        let starts: Vec<usize> = (0..t.blocks.len()).map(|i| t.blocks[..i].iter().map(|b| b.height).sum()).collect();
        let fwd: Vec<_> = (0..5).map(|_| { t.select_next_user(); t.selected().unwrap() }).collect();
        let back: Vec<_> = (0..5).map(|_| { t.select_prev_user(); t.selected().unwrap() }).collect();
        assert_eq!((fwd, back), (vec![1, 4, 6, 7, 7], vec![6, 4, 1, 1, 1]));
        let total = t.len();
        for top in 0..total + 2 {
            let b = if top < total { starts.iter().rposition(|&s| s <= top).unwrap() } else { 0 };
            let want = (0..=b).rev().find(|&i| t.blocks[i].kind == BlockKind::User && starts[i] < top).filter(|_| top > 0);
            assert_eq!(t.has_sticky_user(top), want.is_some());
            assert_eq!(t.sticky_user_line(top).map(|l| l.spans[0].content.to_string()), want.map(|i| t.blocks[i].raw[0].spans[0].content.to_string()));
        }
        t.follow();
        t.scroll_up(5);
        t.push(lv("a1"));
        t.push_tool(lv("⚙ t"), "out".into(), true);
        assert_eq!(t.unread(), 2);
        let off = t.offset();
        t.scroll_down(off);
        assert_eq!((t.offset(), t.unread()), (0, 0));

        assert_eq!(text(&wrap_lines(&lv("abcdefghijklmnopqrstuvwxyz"), 10)), ["abcdefghij", "klmnopqrst", "uvwxyz"]);
        assert_eq!(text(&wrap_lines(&lv("1234567👩‍💻x"), 9)), ["1234567👩‍💻", "x"]);
        assert_eq!(text(&wrap_lines(&lv("1234567e\u{301}x"), 8)), ["1234567e\u{301}", "x"]);
        assert!(text(&wrap_lines(&lv("• héllo wörld again now"), 14))[1].starts_with("  "));
        assert!(text(&wrap_lines(&lv("12. alpha beta gamma delta"), 16))[1].starts_with("    "));
        let tab = wrap_lines(&lv("\tlet v = first + second + third"), 24);
        let sp = wrap_lines(&lv("    let v = first + second + third"), 24);
        assert_eq!(tab.iter().map(|r| painted(r, 24)).collect::<Vec<_>>(), sp.iter().map(|r| painted(r, 24)).collect::<Vec<_>>());

        let mut t = tr(30);
        t.push_assistant(crate::ui::markdown::render("Intro.\n\n```rust\n    let v = compute(input, &cfg);\n\tfmt();\n```\n\nOutro."));
        assert!(text(&t.lines()).iter().filter(|r| r.contains("compute") || r.contains("&cfg")).all(|r| r.starts_with("│     ")));
        t.select_prev();
        assert_eq!(t.selected_copy_text().as_deref(), Some("Intro.\n\n    let v = compute(input, &cfg);\n\tfmt();\n\nOutro."));

        let mut t = tr(60);
        let colored = "\u{1b}[1m\u{1b}[31merror\u{1b}[0m: bad\nsee \u{1b}]8;;https://e\u{7}E0308\u{1b}]8;;\u{1b}\\ ok";
        t.push_tool(crate::ui::tool_card::tool_block("bash", "cargo", false, colored, None), colored.into(), false);
        let rs: Vec<String> = t.lines().iter().map(|l| painted(l, 60)).collect();
        assert_eq!(rs[1..3], ["  error: bad", "  see E0308 ok"]);
        t.select_block(0);
        assert_eq!(t.selected_copy_text().as_deref(), Some(colored));
    }

    #[test]
    fn mouse_selection_find_unicode_folding_and_export() {
        let mut t = tr(60);
        t.push_assistant(crate::ui::markdown::render("```rust\nfn a() -> u32 { 1 }\n```"));
        let li = text(&t.lines()).iter().position(|l| l.contains("fn a")).unwrap();
        assert!(t.begin_text_selection_at(li, 0) && t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("fn a() -> u32 { 1 }"));

        let mut t = tr(60);
        for s in ["alpha beta gamma", "delta epsilon", "zeta eta"] { t.push_assistant(lv(s)); }
        t.wrap_all();
        let built = |t: &Transcript| t.blocks.iter().filter(|b| b.selectable.is_some()).count();
        assert_eq!(built(&t), 0);
        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!((t.selected_text().as_deref(), built(&t)), (Some("beta"), 1));
        assert!(t.begin_text_selection_at(0, 11));
        t.end_text_selection_at(4, 3);
        assert_eq!((t.selected_text().as_deref(), built(&t)), (Some("gamma\n\ndelta epsilon\n\nzeta"), 2));
        t.set_width(10);
        assert_eq!(t.selected_text().as_deref(), Some("gamma\n\ndelta epsilon\n\nzeta"));
        assert!(t.clear_text_selection() && built(&t) == 0);
        assert!(t.begin_text_selection_at(0, 3) && t.selected_text().is_none());
        t.end_text_selection_at(0, 3);
        assert!(!t.has_text_selection() && built(&t) == 0);

        let mut t = tr(40);
        t.push_user(lv("héllo world"));
        t.push_assistant(vec![Line::from("second line"), Line::from(""), Line::from("delta epsilon")]);
        assert!(t.begin_text_selection_at(0, 2) && t.update_text_selection_at(0, 6));
        t.finish_text_selection();
        assert_eq!((t.selected_text().as_deref(), t.selection_columns(0)), (Some("héllo"), Some((2, 7))));
        assert!(!t.select_line_at(3, 0) && t.select_word_at(4, 2) && t.pop_last_user());
        assert!(t.update_text_selection_at(2, 4));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("delta"));

        let mut sample: String = (0u8..128).map(char::from).collect();
        sample.push_str("ÀÉÎõÜ ΣΑΣ İ \u{212A} 漢字 🦀 ZAza@[`{");
        for skew in 0..16 {
            let s = format!("{}{sample}", "Q".repeat(skew));
            let mut w = s.clone();
            lowercase_ascii(&mut w);
            assert_eq!(w, s.to_ascii_lowercase());
        }
        let mut ascii_hits = Vec::new();
        for ch in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            let into = !ch.is_ascii() && ch.to_lowercase().any(|c| c.is_ascii());
            if into { ascii_hits.push(ch); }
            assert_eq!(lowers_into_ascii(ch), into);
        }
        assert_eq!(ascii_hits, ['\u{130}', '\u{212A}']);

        let mut t = tr(80);
        for s in ["Check LEDGER", "300 \u{212A} kelvin", "\u{130}stanbul", "ΟΔΟΣ ΣΟΦΙΑ", "Straße ǅemal"] {
            t.push_assistant(lv(s));
        }
        t.push_tool(lv("✓ bash"), "\x1b[31mred\x1b[0m K\u{212A}\na fat\u{1b}[33mal\u{1b}[0m err".into(), true);
        let rfind = |q: &str| -> Vec<usize> {
            let ql = q.to_lowercase();
            let mut buf = String::new();
            (0..t.blocks.len()).filter(|&i| { t.blocks[i].search_text_into(&mut buf); buf.to_lowercase().contains(&ql) }).collect()
        };
        for q in ["", "k", "kk", "İs", "σ", "ς", "οδος", "strasse", "Ǆemal", "ledger", "fatal", "[31m", "zzz"] {
            assert_eq!(t.filter_matches(q), rfind(q), "q={q:?}");
        }
        assert_eq!(t.block_preview(5, "fatal").as_deref(), Some("a fatal err"));
        assert_eq!(t.last_assistant_text().as_deref(), Some("Straße ǅemal"));

        let out: String = (1..=95).map(|n| format!("line {n}\n")).collect();
        let mut t = tr(80);
        t.push_user(lv("run"));
        t.push_assistant(lv("stable"));
        t.push_tool(lv("✓ bash"), out.clone(), true);
        t.wrap_all();
        let ptr = t.blocks[1].cache[0].spans[0].content.as_ptr();
        let exp = t.export_text();
        assert!(exp.contains("    line 95\n") && t.expand_last_tool());
        assert_eq!(t.line_at(t.index.start(1)).unwrap().spans[0].content.as_ptr(), ptr);
        assert_eq!(t.export_text(), exp);
        let mut fail = tr(80);
        fail.push_tool(lv("✗ bash"), out, false);
        let shown = text(&fail.lines());
        assert_eq!((shown.len(), shown[shown.len() - 2].as_str()), (83, "  … 15 more lines"));
        fail.selected = Some(0);
        assert!(fail.toggle_fold_selected() && fail.blocks[0].folded);

        // Exhaustive match_line edge parity (ASCII memchr2 fast path + Unicode special cases + newlines).
        let hays = [
            "",
            "a",
            "baa",
            "Alpha\nBeta\nGAMMA\nfoo -> bar\n300 \u{212A}K\n\u{130}stanbul\nΟΔΟΣ ΣΟΦΙΑ",
            "line0\nline1\nline2 FINDME here\nline3",
            "no matches at all in this plain ascii text",
        ];
        let queries = [
            "", "a", "k", "i", "kk", "ki", "fi", "if", "aa", "->", "beta", "gamma", "findme",
            "beta\ngamma", "300 kk", "is", "İs", "σ", "ς", "οδος", "missing", "line2",
        ];
        let mut lowered = String::new();
        for hay in hays {
            for q in queries {
                let f = Find::new(q);
                let low_hay = hay.to_lowercase();
                let want_any = low_hay.contains(&f.needle).then_some(0);
                let want_line = low_hay
                    .find(&f.needle)
                    .map(|at| low_hay.as_bytes()[..at].iter().filter(|&&b| b == b'\n').count());
                let probe = if f.needle.contains('\n') { None } else { f.probe };
                assert_eq!(
                    match_line(hay, &mut lowered, &f.needle, f.ascii, probe, false),
                    want_any,
                    "lines=false hay={hay:?} q={q:?}"
                );
                assert_eq!(
                    match_line(hay, &mut lowered, &f.needle, f.ascii, probe, true),
                    want_line,
                    "lines=true hay={hay:?} q={q:?}"
                );
            }
        }
        // Wrapping with hanging indent exceeding SPACES_128 fallback.
        let deep = vec![Line::from(format!("{}word1 word2 word3", " ".repeat(140)))];
        assert_eq!(wrap_lines_mapped(&deep, 300), wrap_reference::wrap_lines_mapped(&deep, 300));
    }

    /// The rows drawn that hold text, in order.
    fn shown(t: &mut Transcript) -> Vec<String> {
        text(&t.lines()).into_iter().filter(|r| !r.is_empty()).collect()
    }
    fn call(t: &mut Transcript, n: usize, ok: bool) {
        t.push_tool(lv(&format!("{} Shell echo {n}", ["✗", "✓"][usize::from(ok)])), format!("out {n}\n"), ok);
    }
    fn edit(t: &mut Transcript, path: &str) {
        let change = FileChange { path: path.into(), added: 1, removed: 0, diff_kept: true, upper_bound: false };
        t.push_file_change(lv(&format!("✓ Edit {path}")), format!("+{path}"), change);
    }

    #[test]
    fn a_run_of_tool_rows_folds_under_one_line_and_loses_nothing() {
        let mut t = tr(40);
        t.push_user(lv("go"));
        for n in 0..4 { call(&mut t, n, n != 2); }
        edit(&mut t, "a.rs");
        for n in 4..6 { call(&mut t, n, true); }
        t.push_assistant(lv("done"));
        for n in 6..9 { call(&mut t, n, true); }
        let (exported, changes, last) = (t.export_text(), t.file_changes().count(), t.last_tool_output().map(str::to_owned));
        t.fold_runs();
        // Three rows or more fold; two do not, and a file change stays in sight between runs.
        let folded = ["❯ go", "▸ 4 tool calls · 1 failed", "✓ Edit a.rs", "✓ Shell echo 4", "✓ Shell echo 5", "done", "▸ 3 tool calls"];
        assert_eq!(shown(&mut t), folded);
        // What reads the transcript reads the rows as before.
        assert_eq!((t.export_text(), t.file_changes().count(), t.last_tool_output().map(str::to_owned)), (exported.clone(), changes, last));
        assert!(t.blocks.windows(2).all(|w| w[0].id < w[1].id));
        t.fold_runs();
        assert_eq!(shown(&mut t), folded);

        // Moving through the blocks steps over the rows a run hides.
        let mut seen = Vec::new();
        for _ in 0..t.blocks.len() {
            t.select_prev();
            let at = t.selected().unwrap();
            assert!(!t.blocks[at].hidden);
            seen.push(at);
        }
        seen.dedup();
        assert_eq!(seen.len(), 7);
        t.select_next();
        assert_eq!(t.selected(), Some(seen[5]));

        // The line opens its rows and closes them again.
        assert!(t.toggle_fold_selected());
        let open = shown(&mut t);
        assert_eq!(open[1], "▾ 4 tool calls · 1 failed");
        assert!(open[2].contains("Shell echo 0") && open.iter().any(|r| r.contains("Shell echo 3")) && open.iter().any(|r| r.trim() == "out 2"), "{open:?}");
        assert!(t.toggle_fold_selected());
        assert_eq!(shown(&mut t), folded);

        // A row found in a closed run opens it, and so does asking for the last call's output.
        let hits = t.find_matches("echo 1");
        assert_eq!(hits.len(), 1);
        t.select_find_match(hits[0]);
        assert!(shown(&mut t).iter().any(|r| r.contains("Shell echo 1")) && t.selected() == Some(hits[0]));
        // A find that moves on closes the run it opened, and leaves one opened by hand alone.
        let far = t.find_matches("done");
        t.select_find_match(far[0]);
        assert_eq!(shown(&mut t), folded);
        assert!(t.expand_last_tool());
        let open = shown(&mut t);
        assert!(open.contains(&"▾ 3 tool calls".into()) && open.iter().any(|r| r.trim() == "out 8"), "{open:?}");
        assert_eq!(t.export_text(), exported);

        // Rows whose turn was stopped stay as they are, and so does a run that holds the selection.
        let mut t = tr(40);
        for n in 0..3 { call(&mut t, n, true); }
        t.keep_runs();
        t.push_user(lv("again"));
        for n in 3..6 { call(&mut t, n, true); }
        t.push_assistant(lv("x"));
        for n in 6..9 { call(&mut t, n, true); }
        t.select_block(t.blocks.len() - 2);
        t.fold_runs();
        let rows = shown(&mut t);
        assert_eq!(rows.iter().filter(|r| r.contains("Shell")).count(), 6);
        assert_eq!(rows.iter().filter(|r| r.as_str() == "▸ 3 tool calls").count(), 1);
        assert!(rows.contains(&"✓ Shell echo 0".into()) && rows.contains(&"✓ Shell echo 8".into()) && !rows.contains(&"✓ Shell echo 4".into()));

        // A reader who has scrolled up keeps the rows they were reading, whichever side of them folds.
        for back in [3, 30] {
            let mut t = tr(40);
            for n in 0..8 { t.push_assistant(lv(&format!("before {n}"))); }
            for n in 0..5 { call(&mut t, n, true); }
            for n in 0..8 { t.push_assistant(lv(&format!("after {n}"))); }
            t.wrap_all();
            t.settle_view(6, 0);
            t.scroll_up(back);
            t.settle_view(6, 0);
            let view = |t: &mut Transcript| {
                let (from, to) = t.window_rows(0, 0).unwrap();
                text(&t.lines())[from..to].to_vec()
            };
            let reading = view(&mut t);
            assert!(reading.iter().any(|r| r.starts_with(["after", "before"][usize::from(back == 30)])), "{reading:?}");
            t.fold_runs();
            t.settle_view(6, 0);
            assert_eq!(view(&mut t), reading, "scrolled up {back}");
        }

        // While a turn runs, the run at the end folds behind its latest row: the line takes each
        // row that a newer one follows, and a run that something follows folds whole.
        let (mut t, mut plain) = (tr(40), tr(40));
        t.push_user(lv("go"));
        plain.push_user(lv("go"));
        let step = |t: &mut Transcript, plain: &mut Transcript, n: usize| {
            call(t, n, n != 1);
            call(plain, n, n != 1);
            t.fold_runs_behind(1);
        };
        for n in 0..3 { step(&mut t, &mut plain, n); }
        assert_eq!(shown(&mut t).iter().filter(|r| r.contains("Shell")).count(), 3);
        step(&mut t, &mut plain, 3);
        assert_eq!(shown(&mut t), ["❯ go", "▸ 3 tool calls · 1 failed", "✓ Shell echo 3"]);
        // A find and a copy read the line as it now counts, not as it first did.
        let head = t.find_matches("3 tool calls")[0];
        step(&mut t, &mut plain, 4);
        assert_eq!(shown(&mut t), ["❯ go", "▸ 4 tool calls · 1 failed", "✓ Shell echo 4"]);
        assert!(t.find_matches("3 tool calls").is_empty());
        assert_eq!(t.find_matches("4 tool calls"), [head]);
        t.select_block(head);
        assert_eq!(t.selected_copy_text().as_deref(), Some("▸ 4 tool calls · 1 failed"));
        assert_eq!(t.blocks[head].selectable_chars, "▸ 4 tool calls · 1 failed".chars().count());
        t.clear_selection();
        // A run opened by hand takes the rows in the open, and hides them with the rest.
        let head = t.find_matches("tool calls")[0];
        t.select_block(head);
        assert!(t.toggle_fold_selected());
        t.clear_selection();
        step(&mut t, &mut plain, 5);
        let open = shown(&mut t);
        assert!(open.contains(&"▾ 5 tool calls · 1 failed".into()) && open.contains(&"✓ Shell echo 4".into()) && open.contains(&"✓ Shell echo 5".into()), "{open:?}");
        t.select_block(head);
        assert!(t.toggle_fold_selected());
        t.clear_selection();
        assert_eq!(shown(&mut t), ["❯ go", "▸ 5 tool calls · 1 failed", "✓ Shell echo 5"]);
        // While text is selected nothing folds; once the selection is gone the rows fold as they
        // would have. A line with text selected on it keeps its words at the turn's end too.
        t.text_selection = Some(Selection::press(TextPoint { block: head, offset: 0 }));
        for n in 20..22 { step(&mut t, &mut plain, n); }
        assert_eq!(shown(&mut t), ["❯ go", "▸ 5 tool calls · 1 failed", "✓ Shell echo 5", "✓ Shell echo 20", "✓ Shell echo 21"]);
        t.clear_text_selection();
        step(&mut t, &mut plain, 22);
        assert_eq!(shown(&mut t), ["❯ go", "▸ 8 tool calls · 1 failed", "✓ Shell echo 22"]);
        t.text_selection = Some(Selection::press(TextPoint { block: head, offset: 0 }));
        t.fold_runs();
        assert_eq!(shown(&mut t), ["❯ go", "▸ 8 tool calls · 1 failed", "✓ Shell echo 22"]);
        t.clear_text_selection();
        assert_eq!(t.export_text(), plain.export_text());
        let (mut t, mut plain) = (tr(40), tr(40));
        t.push_user(lv("go"));
        plain.push_user(lv("go"));
        for n in 0..6 { step(&mut t, &mut plain, n); }
        t.push_assistant(lv("words"));
        plain.push_assistant(lv("words"));
        for n in 6..9 { step(&mut t, &mut plain, n); }
        assert_eq!(shown(&mut t), ["❯ go", "▸ 6 tool calls · 1 failed", "words", "✓ Shell echo 6", "✓ Shell echo 7", "✓ Shell echo 8"]);
        // The turn ends: what is left of its runs folds, and the transcript holds every row.
        t.fold_runs();
        assert_eq!(shown(&mut t), ["❯ go", "▸ 6 tool calls · 1 failed", "words", "▸ 3 tool calls"]);
        assert_eq!(t.export_text(), plain.export_text());
        assert!(t.blocks.windows(2).all(|w| w[0].id < w[1].id));
        // A reader who has scrolled up keeps their rows while the run below them grows.
        let mut t = tr(40);
        for n in 0..12 { t.push_assistant(lv(&format!("before {n}"))); }
        for n in 0..4 { call(&mut t, n, true); }
        t.fold_runs_behind(1);
        t.wrap_all();
        t.settle_view(6, 0);
        t.scroll_up(4);
        t.settle_view(6, 0);
        let view = |t: &mut Transcript| {
            let (from, to) = t.window_rows(0, 0).unwrap();
            text(&t.lines())[from..to].to_vec()
        };
        let reading = view(&mut t);
        assert!(reading.iter().any(|r| r.starts_with("before")), "{reading:?}");
        for n in 4..8 {
            call(&mut t, n, true);
            t.fold_runs_behind(1);
            t.settle_view(6, 0);
            assert_eq!(view(&mut t), reading, "after call {n}");
        }

        // The last call of a folded run failed: asked for, its output is shown, not hidden.
        let mut t = tr(40);
        for n in 0..4 { call(&mut t, n, n != 3); }
        t.push_assistant(lv("done"));
        t.fold_runs();
        assert_eq!(shown(&mut t), ["▸ 4 tool calls · 1 failed", "done"]);
        assert!(t.expand_last_tool());
        let open = shown(&mut t);
        assert!(open.contains(&"✗ Shell echo 3".into()) && open.iter().any(|r| r.trim() == "out 3"), "{open:?}");

        // On a screen shorter than the transcript, a run that is opened is in view under its line: all
        // of it where it fits, and from its first row where it does not. The last call's output,
        // asked for while its run is folded, is in view too.
        for (calls, fits) in [(3, true), (12, false)] {
            let mut t = tr(40);
            for n in 0..20 { t.push_assistant(lv(&format!("before {n}"))); }
            for n in 0..calls { call(&mut t, n, true); }
            t.push_assistant(lv("answer"));
            t.wrap_all();
            t.settle_view(10, 0);
            t.fold_runs();
            t.settle_view(10, 0);
            let view = |t: &mut Transcript| {
                t.settle_view(10, 0);
                let (from, to) = t.window_rows(0, 0).unwrap();
                text(&t.lines())[from..to].to_vec()
            };
            let line = format!("▸ {calls} tool calls");
            assert!(view(&mut t).contains(&line));
            let head = t.find_matches("tool calls")[0];
            t.select_block(head);
            assert!(t.toggle_fold_selected());
            let open = view(&mut t);
            let last = format!("✓ Shell echo {}", calls - 1);
            assert!(open.contains(&format!("▾ {calls} tool calls")) && open.contains(&"✓ Shell echo 0".into()), "{open:?}");
            assert_eq!(open.contains(&last), fits, "{open:?}");
            assert_eq!(open[0].starts_with("▾ "), !fits, "{open:?}");
            assert!(t.toggle_fold_selected());
            assert!(view(&mut t).contains(&line));
            t.clear_selection();
            t.follow();
            assert!(t.expand_last_tool());
            let open = view(&mut t);
            assert!(open.contains(&last) && open.iter().any(|r| r.trim() == format!("out {}", calls - 1)), "{open:?}");
        }

        // Whatever is pushed, folded, opened, closed, removed and resized, the transcript holds what
        // one that never folds holds, and draws it once every run is open.
        let (mut headed, mut toggled) = (0, 0);
        for seed in 1..=40_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (mut t, mut plain) = (tr(30), tr(30));
            for step in 0..120 {
                match rng.below(26) {
                    0 => { t.push_user(lv(&format!("ask {step}"))); plain.push_user(lv(&format!("ask {step}"))); }
                    1 => { t.push_assistant(lv(&format!("say {step} in words that wrap past thirty columns"))); plain.push_assistant(lv(&format!("say {step} in words that wrap past thirty columns"))); }
                    2 => { edit(&mut t, &format!("f{step}.rs")); edit(&mut plain, &format!("f{step}.rs")); }
                    3 => t.fold_runs(),
                    4 => t.keep_runs(),
                    5 => t.select_prev(),
                    6 => t.select_next(),
                    7 => {
                        let heads: Vec<usize> = (0..t.blocks.len()).filter(|&i| t.blocks[i].run > 0).collect();
                        if !heads.is_empty() {
                            t.select_block(heads[rng.below(heads.len())]);
                            toggled += usize::from(t.toggle_fold_selected());
                        }
                    }
                    8 => { let w = [20, 30, 55][rng.below(3)]; t.set_width(w); plain.set_width(w); }
                    9 => { if rng.below(4) == 0 { assert_eq!(t.pop_last_user(), plain.pop_last_user()); } }
                    10 => { t.clear_selection(); t.follow(); }
                    11 | 12 => t.fold_runs_behind(rng.below(3)),
                    _ => { let ok = rng.below(5) > 0; call(&mut t, step, ok); call(&mut plain, step, ok); }
                }
                let _ = t.lines();
                assert!(t.blocks.windows(2).all(|w| w[0].id < w[1].id), "seed {seed} step {step}");
                assert_eq!(t.export_text(), plain.export_text(), "seed {seed} step {step}");
                assert!(t.selected().is_none_or(|i| !t.blocks[i].hidden), "seed {seed} step {step}");
                let ids = |t: &mut Transcript, q: &str| -> Vec<String> {
                    let hits = t.find_matches(q);
                    hits.into_iter().filter(|&i| t.blocks[i].run == 0).map(|i| t.block_preview(i, q).unwrap()).collect()
                };
                assert_eq!(ids(&mut t, "echo 1"), ids(&mut plain, "echo 1"), "seed {seed} step {step}");
                let mut at = 0;
                while at < t.blocks.len() {
                    let run = t.blocks[at].run;
                    let hidden = t.blocks.get(at + 1).is_some_and(|b| b.hidden);
                    assert!(!t.blocks[at].hidden && t.blocks[at + 1..=at + run].iter().all(|b| b.hidden == hidden && b.folds()), "seed {seed} step {step}");
                    at += run + 1;
                }
            }
            t.clear_selection();
            for at in 0..t.blocks.len() {
                if t.blocks[at].run > 0 { t.set_run_open(at, true); headed += 1; }
            }
            let mut rows = text(&t.lines());
            // A line that counts a run, with the rows it wraps onto and the blank row under it.
            while let Some(at) = rows.iter().position(|r| r.starts_with("▾ ")) {
                let end = at + rows[at..].iter().position(String::is_empty).unwrap();
                rows.drain(at..=end);
            }
            assert_eq!(rows, text(&plain.lines()), "seed {seed}");
        }
        assert!(headed > 60 && toggled > 60, "{headed} runs folded, {toggled} opened or closed by hand");
    }
}
