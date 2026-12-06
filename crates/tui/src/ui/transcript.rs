use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;
use crate::ui::text::{
    cell_width, is_printable_ascii, paint_line, push_stripped, strip_escapes, Selection, TAB_WIDTH,
};

pub type Term = Terminal<crate::ui::screen::ShadowBackend<crate::FrameWriter<std::io::Stdout>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    User,
    Assistant,
    Tool,
    System,
}

struct Block {
    kind: BlockKind,
    // Monotonic push order; survives removals above this block.
    id: u64,
    raw: Vec<Line<'static>>,
    compact: Option<Vec<Line<'static>>>,
    folded: bool,
    full_output: Option<String>,
    change: Option<FileChange>,
    raw_cells: LineCells,
    compact_cells: LineCells,
    // Wrapped row count once wrapped at current width, lower-bound estimate before.
    height: usize,
    cache_width: u16,
    cache_folded: bool,
    cache: Vec<Line<'static>>,
    cache_maps: Vec<Option<CachedLineMap>>,
    selectable: Option<String>,
    selectable_chars: usize,
    chunks: Option<Box<[Chunk]>>,
}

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
    PIECE_OVERRIDE.with(|cell| cell.set(bytes));
}

fn piece_bytes() -> usize {
    #[cfg(test)]
    if let Some(bytes) = PIECE_OVERRIDE.with(std::cell::Cell::get) {
        return bytes;
    }
    PIECE_BYTES
}

#[cfg(test)]
pub(crate) fn set_chunk_lines(lines: Option<usize>) {
    CHUNK_OVERRIDE.with(|cell| cell.set(lines));
}

#[cfg(test)]
pub(crate) fn rows_wrapped() -> usize {
    ROWS_WRAPPED.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn block_wraps() -> usize {
    BLOCK_WRAPS.with(std::cell::Cell::get)
}

fn chunk_lines() -> usize {
    #[cfg(test)]
    if let Some(lines) = CHUNK_OVERRIDE.with(std::cell::Cell::get) {
        return lines.max(1);
    }
    CHUNK_LINES
}

#[cfg(test)]
fn count_rows_wrapped(rows: usize) {
    ROWS_WRAPPED.with(|c| c.set(c.get() + rows));
}

#[cfg(not(test))]
fn count_rows_wrapped(_: usize) {}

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
    fn is_wrapped_at(&self, width: u16) -> bool {
        self.width == width && !self.rows.is_empty()
    }
}

fn chunk(lines: &[Line<'static>]) -> Option<Box<[Chunk]>> {
    let size = chunk_lines();
    let mut chunks = Vec::new();
    let (mut chars, mut bytes) = (0, 0);
    let (mut held_lines, mut held_bytes) = (size, CHUNK_BYTES);
    for (line_index, line) in lines.iter().enumerate() {
        if held_lines >= size || held_bytes >= CHUNK_BYTES {
            (held_lines, held_bytes) = (0, 0);
            chunks.push(Chunk {
                line: line_index,
                chars,
                bytes,
                first_row: 0,
                height: 0,
                width: 0,
                rows: Vec::new(),
                maps: Vec::new(),
            });
        }
        let before = bytes;
        for span in &line.spans {
            chars += str_chars(&span.content);
            bytes += span.content.len();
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

impl CachedLineMap {
    fn new(start: usize, end: usize, byte_start: usize, byte_end: usize, x_offset: usize) -> Self {
        Self {
            start,
            end,
            byte_start,
            byte_end,
            x_offset,
        }
    }
}

#[derive(Default)]
struct LineCells {
    cells: Box<[u32]>,
    widest: u32,
}

impl LineCells {
    fn measure(lines: &[Line<'static>]) -> Self {
        let mut seen = SpanCells::default();
        let cells: Box<[u32]> = lines
            .iter()
            .map(|line| u32::try_from(line_cells_seen(line, &mut seen)).unwrap_or(u32::MAX))
            .collect();
        let widest = cells.iter().copied().max().unwrap_or(0);
        Self { cells, widest }
    }

    fn rows(&self, width: usize) -> usize {
        self.rows_in(0..self.cells.len(), width)
    }

    // Lower bound on wrapped rows; exact whenever every line fits.
    fn rows_in(&self, lines: std::ops::Range<usize>, width: usize) -> usize {
        if self.widest as usize <= width {
            return lines.len();
        }
        self.cells[lines]
            .iter()
            .map(|&cells| (cells as usize).div_ceil(width).max(1))
            .sum()
    }
}

#[cfg(test)]
fn line_cells(line: &Line<'_>) -> usize {
    line_cells_seen(line, &mut SpanCells::default())
}

#[derive(Default)]
struct SpanCells<'a> {
    seen: [Option<(&'a str, usize)>; 2],
    next: usize,
}

impl<'a> SpanCells<'a> {
    fn cells(&mut self, text: &'a str, measure: impl Fn(&str) -> usize) -> usize {
        if text.len() > 16 {
            return measure(text);
        }
        if let Some((_, cells)) = self.seen.iter().flatten().find(|(seen, _)| *seen == text) {
            return *cells;
        }
        let cells = measure(text);
        self.seen[self.next] = Some((text, cells));
        self.next = (self.next + 1) % self.seen.len();
        cells
    }
}

fn line_cells_seen<'a>(line: &'a Line<'_>, seen: &mut SpanCells<'a>) -> usize {
    if line.spans.iter().all(|span| span.content.is_ascii()) {
        return line
            .spans
            .iter()
            .map(|span| ascii_run_cells(span.content.as_bytes()))
            .sum();
    }
    let measure = |text: &str| {
        let mut cells = 0;
        for_each_grapheme(text, |_, grapheme| {
            cells += match grapheme {
                Grapheme::Ascii(bytes) => ascii_run_cells(bytes),
                // Cap per-grapheme estimate at TAB_WIDTH so malformed clusters never overestimate rows.
                Grapheme::Cluster(cluster) => cell_width(cluster).min(TAB_WIDTH),
            }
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
            .map(|s| {
                if s.content.is_ascii() {
                    ascii_run_cells(s.content.as_bytes())
                } else {
                    seen.cells(&s.content, measure)
                }
            })
            .sum();
    }
    let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    measure(&joined)
}

fn content_width(kind: BlockKind, width: u16) -> u16 {
    let gutter = if kind == BlockKind::User { 2 } else { 0 };
    width.saturating_sub(gutter).max(8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub block: usize,
    pub offset: usize,
}

impl Block {
    fn blank(kind: BlockKind) -> Self {
        Self {
            kind,
            id: 0,
            raw: Vec::new(),
            compact: None,
            folded: false,
            full_output: None,
            change: None,
            raw_cells: LineCells::default(),
            compact_cells: LineCells::default(),
            height: 0,
            cache_width: 0,
            cache_folded: false,
            cache: Vec::new(),
            cache_maps: Vec::new(),
            selectable: None,
            selectable_chars: 0,
            chunks: None,
        }
    }

    fn new(kind: BlockKind, raw: Vec<Line<'static>>) -> Self {
        Self {
            selectable_chars: plain_chars(&raw),
            chunks: chunk(&raw),
            raw_cells: LineCells::measure(&raw),
            raw,
            ..Self::blank(kind)
        }
    }

    fn tool(compact: Vec<Line<'static>>, full_output: String, ok: bool) -> Self {
        let mut block = Self {
            selectable_chars: plain_chars(&compact),
            compact_cells: LineCells::measure(&compact),
            compact: Some(compact),
            folded: true,
            cache_folded: true,
            full_output: Some(full_output),
            ..Self::blank(BlockKind::Tool)
        };
        if !ok {
            block.set_folded(false);
        }
        block
    }

    fn source_lines(&self) -> &[Line<'static>] {
        if self.folded {
            if let Some(c) = &self.compact {
                return c;
            }
        }
        &self.raw
    }

    fn is_wrapped_at(&self, width: u16) -> bool {
        match &self.chunks {
            Some(chunks) => chunks.iter().all(|c| c.is_wrapped_at(width)),
            None => {
                self.cache_width == width
                    && self.cache_folded == self.folded
                    && !self.cache.is_empty()
            }
        }
    }

    fn measure(&mut self, width: u16) -> usize {
        if width == 0 {
            return 0;
        }
        if let Some(chunks) = self.chunks.as_deref_mut() {
            let content = usize::from(content_width(self.kind, width));
            let mut row = 0;
            for at in 0..chunks.len() {
                let end = chunks.get(at + 1).map_or(self.raw.len(), |n| n.line);
                let chunk = &mut chunks[at];
                chunk.height = if chunk.is_wrapped_at(width) {
                    chunk.rows.len()
                } else {
                    self.raw_cells.rows_in(chunk.line..end, content)
                };
                chunk.first_row = row;
                row += chunk.height;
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
        cells.rows(usize::from(content_width(self.kind, width))) + 1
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

    fn selectable(&mut self) -> &str {
        if self.selectable.is_none() {
            self.selectable = Some(lines_to_plain(self.source_lines()));
        }
        self.selectable.as_deref().unwrap_or_default()
    }

    fn search_text_into(&self, out: &mut String) {
        out.clear();
        match &self.full_output {
            Some(output) => {
                push_plain(out, self.compact.as_deref().unwrap_or_default());
                if !out.is_empty() {
                    out.push('\n');
                }
                push_stripped(out, output);
            }
            None => push_plain(out, &self.raw),
        }
    }

    // The search text in whole-line pieces from `from` (a header or raw line, then a byte offset into the
    // output), each given with where it starts and its unstripped output; stops once `f` is true.
    fn search_pieces(
        &self,
        from: Resume,
        buf: &mut String,
        mut f: impl FnMut(&mut String, Resume, Option<&str>) -> bool,
    ) -> bool {
        let (lines, output) = match &self.full_output {
            Some(out) => (self.compact.as_deref().unwrap_or_default(), Some(out.as_str())),
            None => (&self.raw[..], None),
        };
        let header = output.is_none()
            || lines.len() > 1
            || lines.iter().flat_map(|l| &l.spans).any(|s| !s.content.is_empty());
        let (piece, mut start) = (piece_bytes(), None);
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
            let cut = rest.as_bytes().get(piece..).and_then(|t| memchr::memchr(b'\n', t));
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

    fn ensure_cache(&mut self, width: u16) {
        if self.is_wrapped_at(width) {
            return;
        }
        if let Some(count) = self.chunks.as_ref().map(|c| c.len()) {
            for at in 0..count {
                self.wrap_chunk(at, width);
            }
            return;
        }
        #[cfg(test)]
        BLOCK_WRAPS.with(|c| c.set(c.get() + 1));
        self.cache_width = width;
        self.cache_folded = self.folded;
        // Drop old buffers before allocating new ones to cap peak resize memory.
        self.cache = Vec::new();
        self.cache_maps = Vec::new();
        (self.cache, self.cache_maps) =
            wrap_decorated(self.source_lines(), self.kind, width, (0, 0), true, true);
    }

    fn wrap_chunk(&mut self, at: usize, width: u16) -> Option<(usize, usize, usize)> {
        let kind = self.kind;
        let chunks = self.chunks.as_deref_mut()?;
        let end = chunks.get(at + 1).map_or(self.raw.len(), |n| n.line);
        let chunk = chunks.get_mut(at)?;
        if chunk.is_wrapped_at(width) {
            return None;
        }
        #[cfg(test)]
        BLOCK_WRAPS.with(|c| c.set(c.get() + 1));
        let (before, replaced) = (chunk.height, chunk.rows.len());
        chunk.rows = Vec::new();
        chunk.maps = Vec::new();
        (chunk.rows, chunk.maps) = wrap_decorated(
            &self.raw[chunk.line..end],
            kind,
            width,
            (chunk.chars, chunk.bytes),
            chunk.line == 0,
            false,
        );
        chunk.width = width;
        chunk.height = chunk.rows.len();
        let after = chunk.height;
        let grown = after as isize - before as isize;
        for next in &mut chunks[at + 1..] {
            next.first_row = next.first_row.saturating_add_signed(grown);
        }
        Some((before, after, replaced))
    }

    fn rows_held(&self) -> usize {
        match &self.chunks {
            Some(chunks) => chunks.iter().map(|c| c.rows.len()).sum(),
            None => self.cache.len(),
        }
    }

    fn wrapped_height(&self) -> usize {
        match &self.chunks {
            Some(chunks) => chunks.iter().map(|c| c.height).sum::<usize>() + 1,
            None => self.cache.len(),
        }
    }

    fn chunk_count(&self) -> usize {
        self.chunks.as_ref().map_or(1, |c| c.len())
    }

    fn chunk_row(&self, row: usize) -> (usize, usize) {
        let Some(chunks) = &self.chunks else {
            return (0, row);
        };
        if row + 1 >= self.height {
            return (chunks.len(), 0);
        }
        let at = chunks.partition_point(|c| c.first_row <= row) - 1;
        (at, row - chunks[at].first_row)
    }

    fn chunk_rows(&self, at: usize) -> (usize, usize) {
        match self.chunks.as_ref().map(|c| c.get(at)) {
            None => (0, self.height),
            Some(Some(chunk)) => (chunk.first_row, chunk.first_row + chunk.height),
            Some(None) => (self.height.saturating_sub(1), self.height),
        }
    }

    fn chunk_is_wrapped(&self, at: usize, width: u16) -> bool {
        match self.chunks.as_ref().map(|c| c.get(at)) {
            None => self.is_wrapped_at(width),
            Some(Some(chunk)) => chunk.is_wrapped_at(width),
            Some(None) => true,
        }
    }

    fn wrapped_row(
        &self,
        at: usize,
        row: usize,
        width: u16,
    ) -> Option<(&Line<'static>, Option<CachedLineMap>)> {
        match &self.chunks {
            None => {
                if at != 0 || !self.is_wrapped_at(width) {
                    return None;
                }
                Some((self.cache.get(row)?, *self.cache_maps.get(row)?))
            }
            Some(chunks) => match chunks.get(at) {
                None => (at == chunks.len() && row == 0).then_some((&SPACER, None)),
                Some(chunk) => chunk
                    .is_wrapped_at(width)
                    .then(|| Some((chunk.rows.get(row)?, *chunk.maps.get(row)?)))
                    .flatten(),
            },
        }
    }

    fn invalidate(&mut self) {
        self.cache_width = 0;
        self.cache = Vec::new();
        self.cache_maps = Vec::new();
        for chunk in self.chunks.iter_mut().flat_map(|c| c.iter_mut()) {
            chunk.width = 0;
            chunk.rows = Vec::new();
            chunk.maps = Vec::new();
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
    let cap = lines.len() + usize::from(spacer);
    let (mut rows, mut maps) = (Vec::with_capacity(cap), Vec::with_capacity(cap));
    wrap_lines_into(
        lines,
        content_width(kind, width),
        start,
        &mut rows,
        &mut maps,
    );
    count_rows_wrapped(rows.len());
    if kind == BlockKind::User {
        let style = Style::new().fg(theme::USER).add_modifier(Modifier::BOLD);
        for (i, (line, map)) in rows.iter_mut().zip(&mut maps).enumerate() {
            let prefix = if first_block_line && i == 0 {
                "❯ "
            } else {
                "  "
            };
            line.spans.insert(0, Span::styled(prefix, style));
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
pub struct WrapAnchor {
    block: usize,
    chunk: usize,
    rows_into_chunk: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRef {
    block: usize,
    id: u64,
    chunk: usize,
    row: usize,
}

// Fenwick tree of block heights for O(log n) row start, locate, and update.
#[derive(Default)]
struct RowIndex(Vec<usize>);

fn low(i: usize) -> usize {
    i & i.wrapping_neg()
}

impl RowIndex {
    fn push(&mut self, height: usize) {
        let i = self.0.len() + 1;
        let (mut sum, mut j) = (height, i - 1);
        while j > i - low(i) {
            sum += self.0[j - 1];
            j -= low(j);
        }
        self.0.push(sum);
    }

    fn add(&mut self, bi: usize, delta: isize) {
        let mut i = bi + 1;
        while i <= self.0.len() {
            self.0[i - 1] = self.0[i - 1].wrapping_add_signed(delta);
            i += low(i);
        }
    }

    fn start(&self, bi: usize) -> usize {
        let (mut rows, mut i) = (0, bi);
        while i > 0 {
            rows += self.0[i - 1];
            i -= low(i);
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

    pub fn show_latest_from_start(&mut self) {
        self.follow();
        self.start_at_block = self.blocks.len().checked_sub(1);
    }

    pub fn push_kind(&mut self, kind: BlockKind, mut lines: Vec<Line<'static>>) {
        while lines
            .last()
            .is_some_and(|l| l.spans.is_empty() || line_is_blank(l))
        {
            lines.pop();
        }
        if !lines.is_empty() {
            self.push_block(Block::new(kind, lines));
        }
    }

    fn push_block(&mut self, mut block: Block) {
        block.id = self.next_id;
        self.next_id += 1;
        let bi = self.blocks.len();
        let wrap_now = self.offset > 0 && self.offset < self.view.1;
        #[cfg(test)]
        let wrap_now = wrap_now || self.eager;
        self.blocks.push(block);
        if wrap_now {
            self.ensure_wrap(bi);
        }
        let width = self.width;
        let height = self.blocks[bi].measure(width);
        self.blocks[bi].height = height;
        self.total += height;
        self.index.push(height);
        if self.blocks[bi].kind == BlockKind::User {
            self.users.push(bi);
        }
        if self.width > 0 && self.offset > 0 {
            self.offset = self.offset.saturating_add(height);
            self.unread += 1;
        }
    }

    pub fn push_user(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::User, lines);
    }

    pub fn pop_last_user(&mut self) -> bool {
        let Some(&i) = self.users.last() else {
            return false;
        };
        let held = self.held_block();
        self.wrap_held(i, held);
        self.wrap_across(i, held, -(self.blocks[i].height as isize));
        let removed = self.blocks.remove(i);
        self.users.pop();
        self.total -= removed.height;
        self.wraps.retain(|&id| id != removed.id);
        self.wrapped_rows -= removed.rows_held();
        self.index.0.truncate(i);
        for block in &self.blocks[i..] {
            self.index.push(block.height);
        }
        if let Some(sel) = self.selected {
            if sel == i {
                self.selected = None;
            } else if sel > i {
                self.selected = Some(sel - 1);
            }
        }
        let retreat = |p: TextPoint| TextPoint {
            block: p.block.saturating_sub(usize::from(p.block > i)),
            offset: p.offset,
        };
        self.text_selection = self
            .text_selection
            .filter(|s| !selection_contains_block(*s, i))
            .map(|s| s.map(retreat));
        if self.text_selection.is_none() {
            self.drop_selectables();
        }
        true
    }

    pub fn push_assistant(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::Assistant, lines);
    }

    pub fn push_tool(&mut self, compact: Vec<Line<'static>>, full_output: String, ok: bool) {
        self.push_block(Block::tool(compact, full_output, ok));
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
        self.blocks.iter().filter_map(|block| {
            let change = block.change.as_ref()?;
            Some((
                change,
                block.full_output.as_deref().filter(|_| change.diff_kept),
            ))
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
        let mut total = 0;
        self.index.0.clear();
        for block in &mut self.blocks {
            block.height = block.measure(width);
            total += block.height;
            self.index.push(block.height);
        }
        self.total = total;
    }

    pub fn anchor_at(&mut self, lines_from_bottom: usize) -> Option<WrapAnchor> {
        if lines_from_bottom == 0 || self.total == 0 {
            return None;
        }
        let index = self
            .total
            .saturating_sub(lines_from_bottom)
            .min(self.total - 1);
        let (block, row) = self.locate(index)?;
        let (chunk, rows_into_chunk) = self.blocks[block].chunk_row(row);
        Some(WrapAnchor {
            block,
            chunk,
            rows_into_chunk,
        })
    }

    pub fn resolve_anchor(&mut self, anchor: WrapAnchor) -> usize {
        if anchor.block >= self.blocks.len() {
            return 0;
        }
        if self.blocks[anchor.block].chunks.is_some() {
            self.wrap_chunk_held(anchor.block, anchor.chunk, None);
        } else {
            self.wrap_block(anchor.block);
        }
        let start = self.index.start(anchor.block);
        let (from, to) = self.blocks[anchor.block].chunk_rows(anchor.chunk);
        let index = (start + from + anchor.rows_into_chunk).min((start + to).saturating_sub(1));
        self.total - index
    }

    pub fn set_offset(&mut self, lines_from_bottom: usize) {
        self.offset = lines_from_bottom;
    }

    fn wrap_block(&mut self, bi: usize) -> isize {
        if self.width == 0 || self.blocks[bi].is_wrapped_at(self.width) {
            return 0;
        }
        self.ensure_wrap(bi);
        let before = self.blocks[bi].height;
        let height = self.blocks[bi].wrapped_height();
        self.set_height(bi, height);
        height as isize - before as isize
    }

    fn ensure_wrap(&mut self, bi: usize) {
        let block = &mut self.blocks[bi];
        if self.width == 0 || block.is_wrapped_at(self.width) {
            return;
        }
        let replaced = block.rows_held();
        block.ensure_cache(self.width);
        if replaced == 0 {
            self.wraps.push_back(block.id);
        }
        self.wrapped_rows = self.wrapped_rows + block.rows_held() - replaced;
    }

    fn wrap_chunk_held(&mut self, bi: usize, at: usize, held: Option<(usize, usize)>) -> isize {
        let width = self.width;
        let block = &mut self.blocks[bi];
        if width == 0 || block.chunk_is_wrapped(at, width) {
            return 0;
        }
        let holding = block.rows_held() > 0;
        let Some((before, after, replaced)) = block.wrap_chunk(at, width) else {
            return 0;
        };
        if !holding {
            self.wraps.push_back(block.id);
        }
        self.wrapped_rows = self.wrapped_rows + after - replaced;
        let added = after as isize - before as isize;
        if added != 0 {
            let height = self.blocks[bi].height - before + after;
            self.set_height(bi, height);
            if held.is_some_and(|edge| (bi, at) >= edge) {
                self.offset = self.offset.saturating_add_signed(added);
            }
        }
        added
    }

    fn set_height(&mut self, bi: usize, height: usize) {
        self.total = self.total - self.blocks[bi].height + height;
        self.index
            .add(bi, height as isize - self.blocks[bi].height as isize);
        self.blocks[bi].height = height;
    }

    fn refold(&mut self, bi: usize, folded: bool) {
        let held = self.held_block();
        self.wrap_held(bi, held);
        let before = self.blocks[bi].height;
        self.blocks[bi].set_folded(folded);
        if self
            .text_selection
            .is_some_and(|s| selection_contains_block(s, bi))
        {
            self.text_selection = None;
            self.drop_selectables();
        }
        self.ensure_wrap(bi);
        let width = self.width;
        let height = self.blocks[bi].measure(width);
        self.wrap_across(bi, held, height as isize - before as isize);
        self.set_height(bi, height);
    }

    fn wrap_across(&mut self, bi: usize, held: Option<(usize, usize)>, delta: isize) {
        if held.is_some_and(|(h, _)| bi >= h) {
            let rows = delta.unsigned_abs();
            if delta < 0 {
                self.settle(rows, 0);
            } else {
                self.settle(0, rows);
            }
        }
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
        let view = self.window(0, 0);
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
                    self.wraps.push_back(id);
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

    fn window(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (from, to) = self.window_rows(above, below)?;
        Some((self.locate(from)?.0, self.locate(to - 1)?.0))
    }

    fn window_rows(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (rows, tail_len) = self.view;
        if self.width == 0 || rows == 0 {
            return None;
        }
        let total = self.total + tail_len;
        let end = total - self.offset.min(total.saturating_sub(rows));
        let start = end.saturating_sub(rows);
        let (from, to) = (
            start.saturating_sub(above),
            end.saturating_add(below).min(self.total),
        );
        (from < to).then_some((from, to))
    }

    fn settle(&mut self, above: usize, below: usize) {
        while let Some((from, to)) = self.window_rows(above, below) {
            let held = self.held_block();
            let ((first, _), (last, _)) = (self.index.locate(from), self.index.locate(to - 1));
            let mut start = self.index.start(first);
            let mut grew = false;
            for bi in first..=last {
                let height = self.blocks[bi].height;
                grew |= self.wrap_rows_held(bi, from.saturating_sub(start), to - start, held);
                start += height;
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

    fn wrap_held(&mut self, bi: usize, held: Option<(usize, usize)>) -> bool {
        self.wrap_rows_held(bi, 0, usize::MAX, held)
    }

    fn wrap_rows_held(
        &mut self,
        bi: usize,
        from: usize,
        to: usize,
        held: Option<(usize, usize)>,
    ) -> bool {
        if self.blocks[bi].chunks.is_none() {
            let added = self.wrap_block(bi);
            if held.is_some_and(|edge| (bi, 0) >= edge) {
                self.offset = self.offset.saturating_add_signed(added);
            }
            return added != 0;
        }
        let mut grew = false;
        let mut row = from;
        while row < to {
            let (at, _) = self.blocks[bi].chunk_row(row);
            if at >= self.blocks[bi].chunk_count() {
                break;
            }
            grew |= self.wrap_chunk_held(bi, at, held) != 0;
            row = self.blocks[bi].chunk_rows(at).1;
        }
        grew
    }

    fn wrap_tail_rows(&mut self, bi: usize, rows: usize) {
        if self.blocks[bi].chunks.is_none() {
            self.wrap_block(bi);
            return;
        }
        let mut covered = 1;
        for at in (0..self.blocks[bi].chunk_count()).rev() {
            if covered >= rows {
                break;
            }
            self.wrap_chunk_held(bi, at, None);
            let (from, to) = self.blocks[bi].chunk_rows(at);
            covered += to - from;
        }
    }

    pub fn len_exact_up_to(&mut self, limit: usize) -> usize {
        if self.total > limit {
            return self.total;
        }
        let held = self.held_block();
        let mut bi = self.blocks.len();
        while self.total <= limit && bi > 0 {
            bi -= 1;
            self.wrap_held(bi, held);
        }
        self.total
    }

    fn locate(&self, idx: usize) -> Option<(usize, usize)> {
        (idx < self.total).then(|| self.index.locate(idx))
    }

    #[cfg(test)]
    pub(crate) fn block_id_at(&self, idx: usize) -> Option<u64> {
        let (bi, _) = self.locate(idx)?;
        Some(self.blocks[bi].id)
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
        debug_assert!(
            self.total == self.blocks.iter().map(Block::wrapped_height).sum::<usize>(),
            "wrapped-line index went stale against the block caches",
        );
        let mut row = 0;
        for (bi, block) in self.blocks.iter().enumerate() {
            debug_assert_eq!(
                self.index.start(bi),
                row,
                "the row index went stale at block {bi}"
            );
            row += block.height;
        }
        debug_assert!(
            self.users
                .iter()
                .copied()
                .eq((0..self.blocks.len()).filter(|&bi| self.blocks[bi].kind == BlockKind::User)),
            "the prompt list went stale against the blocks",
        );
        let end = end.min(self.total);
        let start = start.min(end);
        out.reserve(end - start);
        let Some((mut bi, mut li)) = self.locate(start) else {
            return;
        };
        for _ in start..end {
            while li >= self.blocks[bi].height {
                bi += 1;
                li = 0;
            }
            let (at, row) = self.blocks[bi].chunk_row(li);
            let mut line = self.blocks[bi]
                .wrapped_row(at, row, self.width)
                .expect("every block is wrapped")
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
                bi += 1;
                li = 0;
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
                if selected_bi == Some(bi) {
                    let line = surface_line(line.clone(), self.width, theme::BORDER);
                    paint_line(buf, row, None, &line);
                } else {
                    paint_line(buf, row, None, line);
                }
            }
            painted.push(line.map(|_| RowRef {
                block: bi,
                id: block.id,
                chunk: at,
                row: into,
            }));
            li += 1;
        }
    }

    pub fn line_of(&mut self, at: RowRef) -> Option<usize> {
        let bi = match self.blocks.get(at.block) {
            Some(block) if block.id == at.id => at.block,
            _ => self.blocks.binary_search_by_key(&at.id, |b| b.id).ok()?,
        };
        let block = &self.blocks[bi];
        block.wrapped_row(at.chunk, at.row, self.width)?;
        Some(self.index.start(bi) + block.chunk_rows(at.chunk).0 + at.row)
    }

    pub fn len(&self) -> usize {
        self.total
    }

    pub fn export_text(&self) -> String {
        let mut out = String::from("# openmax transcript\n");
        for block in &self.blocks {
            out.push('\n');
            match block.kind {
                BlockKind::User | BlockKind::Assistant => {
                    out.push_str(if block.kind == BlockKind::User {
                        "## user\n\n"
                    } else {
                        "## assistant\n\n"
                    });
                    push_plain(&mut out, &block.raw);
                    out.push('\n');
                }
                BlockKind::Tool => {
                    let header = block
                        .compact
                        .as_ref()
                        .and_then(|c| c.first())
                        .map(|line| lines_to_plain(std::slice::from_ref(line)))
                        .unwrap_or_else(|| "tool".into());
                    out.push_str(header.trim_end());
                    out.push('\n');
                    if let Some(full) = &block.full_output {
                        for line in full.lines() {
                            out.push_str("    ");
                            out.push_str(line);
                            out.push('\n');
                        }
                    }
                }
                BlockKind::System => {
                    for line in lines_to_plain(&block.raw).lines() {
                        out.push_str("> ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
        }
        out
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    pub fn scroll_up(&mut self, n: usize) {
        self.settle(n, 0);
        self.offset = self.offset.saturating_add(n);
    }

    pub fn scroll_down(&mut self, n: usize) {
        self.settle(0, n);
        self.offset = self.offset.saturating_sub(n);
        if self.offset == 0 {
            self.unread = 0;
        }
    }

    pub fn follow(&mut self) {
        self.start_at_block = None;
        self.offset = 0;
        self.unread = 0;
        self.selected = None;
    }

    pub fn unread(&self) -> usize {
        if self.offset == 0 {
            0
        } else {
            self.unread
        }
    }

    pub fn compensate_tail_delta(&mut self, delta: isize) {
        if self.offset > 0 && delta != 0 {
            self.offset = self.offset.saturating_add_signed(delta);
        }
    }

    pub fn clamp_offset(&mut self, max: usize) {
        self.offset = self.offset.min(max);
        if self.offset == 0 {
            self.unread = 0;
        }
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    fn focus_block(&mut self, bi: usize) {
        self.selected = Some(bi);
        self.scroll_to_block(bi);
    }

    pub fn select_next(&mut self) {
        if let Some(last) = self.blocks.len().checked_sub(1) {
            self.focus_block(self.selected.map_or(last, |i| (i + 1).min(last)));
        }
    }

    pub fn select_prev(&mut self) {
        if let Some(last) = self.blocks.len().checked_sub(1) {
            self.focus_block(self.selected.map_or(last, |i| i.saturating_sub(1)));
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
        let pick = upto
            .iter()
            .rev()
            .copied()
            .find(|&u| Some(u) != self.selected);
        if let Some(i) = pick.or(upto.last().copied()) {
            self.focus_block(i);
        }
    }

    pub fn select_first(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        self.selected = Some(0);
        self.wrap_rows_from(0, self.view.1);
        self.offset = self.total;
    }

    pub fn select_last_follow(&mut self) {
        self.follow();
    }

    fn scroll_to_block(&mut self, bi: usize) {
        if bi >= self.blocks.len() {
            return;
        }
        self.wrap_tail_rows(bi, self.view.0);
        self.wrap_rows_from(bi + 1, self.view.1);
        let end = self.index.start(bi) + self.blocks[bi].height;
        self.offset = self.total.saturating_sub(end);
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

    pub fn toggle_fold_selected(&mut self) -> bool {
        self.selected.is_some_and(|i| self.toggle_fold_at(i))
    }

    pub fn expand_last_tool(&mut self) -> bool {
        let Some(i) = self
            .blocks
            .iter()
            .rposition(|b| b.kind == BlockKind::Tool && b.compact.is_some())
        else {
            return false;
        };
        self.selected = Some(i);
        self.toggle_fold_at(i)
    }

    fn toggle_fold_at(&mut self, i: usize) -> bool {
        let Some(block) = self.blocks.get(i) else {
            return false;
        };
        if block.compact.is_none() {
            return false;
        }
        self.refold(i, !block.folded);
        true
    }

    pub fn selected_copy_text(&self) -> Option<String> {
        let b = self.blocks.get(self.selected?)?;
        if let Some(out) = &b.full_output {
            return Some(out.clone());
        }
        Some(copy_text_without_chrome(&b.raw))
    }

    #[cfg(test)]
    pub fn filter_matches(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return (0..self.blocks.len()).collect();
        }
        self.scan_from(&mut Find::new(query), 0).into_iter().map(|(i, _)| i).collect()
    }

    fn scan_from(&self, find: &mut Find, start: usize) -> Vec<(usize, Resume)> {
        let blocks = &self.blocks;
        (start..blocks.len()).filter_map(|i| Some((i, find.search(&blocks[i], (0, 0), false)?))).collect()
    }

    // Blocks matching `query`, narrowed from the newest cached set whose needle the new one contains.
    pub fn find_matches(&mut self, query: &str) -> Vec<usize> {
        let mut find = Find::new(query);
        if find.needle.is_empty() {
            return (0..self.blocks.len()).collect();
        }
        while self.finds.last().is_some_and(|s| !find.needle.contains(s.needle.as_str())) {
            self.finds.pop();
        }
        let blocks = &self.blocks;
        let (hits, exact) = match self.finds.last() {
            None => (self.scan_from(&mut find, 0), false),
            Some(set) => {
                let exact = set.needle == find.needle;
                let tail = blocks.partition_point(|b| b.id < set.upto);
                let (mut hits, mut lo) = (Vec::new(), 0);
                for &(id, from) in &set.hits {
                    let Ok(at) = blocks[lo..tail].binary_search_by_key(&id, |b| b.id) else {
                        continue;
                    };
                    lo += at + 1;
                    let from = if exact { Some(from) } else { find.search(&blocks[lo - 1], from, false) };
                    hits.extend(from.map(|from| (lo - 1, from)));
                }
                hits.extend(self.scan_from(&mut find, tail));
                (hits, exact)
            }
        };
        if exact || self.finds.len() == FIND_DEPTH {
            self.finds.remove(if exact { self.finds.len() - 1 } else { 0 });
        }
        let kept = hits.iter().map(|&(i, from)| (blocks[i].id, from)).collect();
        self.finds.push(FindSet { needle: find.needle, hits: kept, upto: self.next_id });
        hits.into_iter().map(|(i, _)| i).collect()
    }

    #[cfg(test)]
    pub fn select_block(&mut self, bi: usize) {
        if bi < self.blocks.len() {
            self.focus_block(bi);
        }
    }

    pub fn select_find_match(&mut self, bi: usize) {
        if bi >= self.blocks.len() {
            return;
        }
        if self.blocks[bi].kind == BlockKind::Tool
            && self.blocks[bi].folded
            && self.blocks[bi].compact.is_some()
        {
            self.refold(bi, false);
        }
        self.focus_block(bi);
    }

    pub fn block_preview(&self, i: usize, query: &str) -> Option<String> {
        let b = self.blocks.get(i)?;
        let q = query.trim();
        let mut find = Find::new(q);
        if !q.is_empty() {
            let set = self.finds.iter().rev().find(|s| s.needle == find.needle);
            let at = set.and_then(|s| s.hits.binary_search_by_key(&b.id, |h| h.0).ok().map(|at| s.hits[at].1));
            if find.search(b, at.unwrap_or_default(), true).is_some() {
                if let Some(line) = find.line.take() {
                    return Some(preview_text(&line));
                }
            }
        }
        let mut first = None;
        b.search_pieces((0, 0), &mut find.text, |piece, _, raw| {
            let at = piece.split('\n').position(|l| !l.trim().is_empty());
            first = at.and_then(|at| raw.unwrap_or(piece).split('\n').nth(at).map(preview_text));
            first.is_some()
        });
        Some(first.unwrap_or_default())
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

    pub fn has_text_selection(&self) -> bool {
        self.text_selection.is_some_and(|s| !s.is_empty())
    }

    pub fn clear_text_selection(&mut self) -> bool {
        self.drop_selectables();
        self.text_selection.take().is_some()
    }

    fn drop_selectables(&mut self) {
        for id in std::mem::take(&mut self.selectable_built) {
            if let Ok(bi) = self.blocks.binary_search_by_key(&id, |b| b.id) {
                self.blocks[bi].selectable = None;
            }
        }
    }

    fn selectable(&mut self, bi: usize) -> Option<&str> {
        let block = self.blocks.get_mut(bi)?;
        if block.selectable.is_none() {
            self.selectable_built.push(block.id);
        }
        Some(block.selectable())
    }

    pub fn begin_text_selection_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.drop_selectables();
        let Some(point) = self.hit_test(line_idx, x) else {
            return false;
        };
        self.text_selection = Some(Selection::press(point));
        true
    }

    pub fn select_word_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::word_bounds)
    }

    pub fn select_line_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::line_bounds)
    }

    fn select_range_at(
        &mut self,
        line_idx: usize,
        x: usize,
        bounds: fn(&str, usize) -> (usize, usize),
    ) -> bool {
        self.text_selection = None;
        self.drop_selectables();
        let Some(point) = self.hit_test(line_idx, x) else {
            return false;
        };
        self.text_selection = Some(Selection::press(point));
        let Some(text) = self.selectable(point.block) else {
            return false;
        };
        let (start, end) = bounds(text, point.offset);
        if start >= end {
            return false;
        }
        let (lo, hi) = (
            TextPoint {
                offset: start,
                ..point
            },
            TextPoint {
                offset: end - 1,
                ..point
            },
        );
        self.text_selection = Some(Selection::range(lo, hi));
        true
    }

    pub fn update_text_selection_at(&mut self, line_idx: usize, x: usize) -> bool {
        let Some(point) = self.hit_test(line_idx, x) else {
            return false;
        };
        let Some(selection) = &mut self.text_selection else {
            return false;
        };
        selection.drag_to(point);
        true
    }

    pub fn end_text_selection_at(&mut self, line_idx: usize, x: usize) {
        self.update_text_selection_at(line_idx, x);
        self.finish_text_selection();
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
        if !self.blocks[block].chunk_is_wrapped(at, self.width) {
            let held = self.held_block();
            self.wrap_rows_held(block, li, li + 1, held);
        }
        Some((
            block,
            self.blocks[block].wrapped_row(at, row, self.width)?.1?,
        ))
    }

    fn row_text(&mut self, block: usize, map: CachedLineMap) -> Option<&str> {
        self.selectable(block)?.get(map.byte_start..map.byte_end)
    }

    fn hit_test(&mut self, line_idx: usize, x: usize) -> Option<TextPoint> {
        let (block, map) = self.row(line_idx)?;
        let text = self.row_text(block, map)?;
        let offset =
            map.start + display_column_to_char_offset(text, x.saturating_sub(map.x_offset));
        Some(TextPoint {
            block,
            offset: offset.min(map.end),
        })
    }

    pub fn selection_columns(&mut self, line_idx: usize) -> Option<(usize, usize)> {
        let (start, end) = self.text_selection?.bounds()?;
        let (block, map) = self.row(line_idx)?;
        if block < start.block || block > end.block {
            return None;
        }
        let (range_start, range_end) =
            covered_chars(start, end, block, self.blocks.get(block)?.selectable_chars);
        let text = self.row_text(block, map)?;
        let local_start = range_start.max(map.start).min(map.end);
        let local_end = range_end.min(map.end).max(map.start);
        if local_start >= local_end {
            return None;
        }
        let start_col = map.x_offset + char_offset_to_display_column(text, local_start - map.start);
        let end_col = map.x_offset + char_offset_to_display_column(text, local_end - map.start);
        Some((start_col, end_col.max(start_col + 1)))
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.text_selection?.bounds()?;
        if start.block >= self.blocks.len() || end.block >= self.blocks.len() {
            return None;
        }
        let mut parts = Vec::new();
        for (bi, block) in self
            .blocks
            .iter()
            .enumerate()
            .take(end.block + 1)
            .skip(start.block)
        {
            let (from, to) = covered_chars(start, end, bi, block.selectable_chars);
            let text = match &block.selectable {
                Some(text) => std::borrow::Cow::Borrowed(text.as_str()),
                None => std::borrow::Cow::Owned(lines_to_plain(block.source_lines())),
            };
            parts.push(slice_block_chars(block, &text, from, to));
        }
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

    pub fn has_sticky_user(&mut self, view_start_line: usize) -> bool {
        self.sticky_user_block_idx(view_start_line).is_some()
    }

    pub fn sticky_user_line(&mut self, view_start_line: usize) -> Option<&Line<'static>> {
        let i = self.sticky_user_block_idx(view_start_line)?;
        self.blocks[i].source_lines().first()
    }

    #[cfg(test)]
    pub fn is_selected_block_for_line(&mut self, line_idx: usize) -> bool {
        let Some(sel) = self.selected else {
            return false;
        };
        self.locate(line_idx).map(|(bi, _)| bi) == Some(sel)
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    pub fn clear_selection(&mut self) {
        self.selected = None;
    }
}

fn open_view(compact: &[Line<'static>], output: &str) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::DIM);
    let mut lines = vec![compact
        .first()
        .cloned()
        .unwrap_or_else(|| Line::from("tool"))];
    for line in output.lines().take(80) {
        lines.push(Line::from(Span::styled(
            format!("  {}", strip_escapes(line)),
            dim,
        )));
    }
    let total = output.lines().count();
    if total > 80 {
        lines.push(Line::from(Span::styled(
            format!("  … {} more lines", total - 80),
            dim.add_modifier(Modifier::ITALIC),
        )));
    }
    lines
}

fn line_is_blank(l: &Line<'_>) -> bool {
    l.spans.iter().all(|s| s.content.trim().is_empty())
}

// Fence rail is structurally a separate leading "│ " span; single-span literal content is kept.
fn is_rail_line(line: &Line<'static>) -> bool {
    line.spans.len() >= 2 && line.spans[0].content.as_ref() == "│ "
}

fn is_fence_label(line: &Line<'static>) -> bool {
    is_rail_line(line)
        && line.spans.len() == 2
        && line.spans[1].style == crate::ui::markdown::FENCE_LABEL
}

fn slice_block_chars(block: &Block, text: &str, from: usize, to: usize) -> String {
    let source = block.source_lines();
    let is_label = |i: usize| source.get(i).is_some_and(is_fence_label);
    let mut out = String::new();
    let mut pos = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            if pos >= from && pos < to && !is_label(i - 1) {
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
        let mut count = 0usize;
        for (j, ch) in line.chars().enumerate() {
            count += 1;
            let p = pos + j;
            if p >= from && p < to && j >= skip {
                out.push(ch);
            }
        }
        pos += count;
    }
    out
}

fn copy_text_without_chrome(lines: &[Line<'static>]) -> String {
    lines
        .iter()
        .filter(|line| !is_fence_label(line))
        .map(|line| {
            line.spans
                .iter()
                .skip(usize::from(is_rail_line(line)))
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn lines_to_plain(lines: &[Line<'static>]) -> String {
    let mut out = String::new();
    push_plain(&mut out, lines);
    out
}

fn push_plain(out: &mut String, lines: &[Line<'static>]) {
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        for span in &line.spans {
            out.push_str(&span.content);
        }
    }
}

#[inline]
fn str_chars(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().count() }
}

fn plain_chars(lines: &[Line<'static>]) -> usize {
    let chars: usize = lines
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| str_chars(&span.content))
        .sum();
    chars + lines.len().saturating_sub(1)
}

// Where a block's search resumes: a header or raw line, then a byte offset into the tool output.
type Resume = (usize, usize);

// Block ids are never reused and a block's search text never changes after push, so the set stays
// exact for every block with an id below `upto`; blocks removed since simply drop out. Each hit keeps
// the piece holding its first match: a longer needle's first match is on that line or later.
struct FindSet {
    needle: String,
    hits: Vec<(u64, Resume)>,
    upto: u64,
}

struct Find {
    needle: String,
    ascii: bool,
    probe: Option<(u8, usize)>,
    text: String,
    lowered: String,
    line: Option<String>,
}

impl Find {
    fn new(query: &str) -> Self {
        let needle = query.to_lowercase();
        // Only U+212A and U+0130 lower into ASCII ('k', 'i'), so any other ASCII byte of the
        // needle must appear in the raw text in one case or the other.
        let rank = |b: u8| {
            b"etaonsrhldcumfpgwybvxjqz"
                .iter()
                .position(|&r| r == b)
                .map_or(25, |p| p + 1)
        };
        let probe = needle
            .bytes()
            .enumerate()
            .filter(|&(_, b)| b.is_ascii() && !matches!(b, b'k' | b'i' | b' ' | b'\t' | b'\n'))
            .max_by_key(|&(_, b)| rank(b))
            .map(|(i, b)| (b, i));
        Self {
            ascii: needle.is_ascii(),
            needle,
            probe,
            text: String::new(),
            lowered: String::new(),
            line: None,
        }
    }

    // Where the piece holding the first match from `from` starts; with `keep`, `line` gets the
    // unstripped line of that match.
    fn search(&mut self, b: &Block, from: Resume, keep: bool) -> Option<Resume> {
        #[cfg(test)]
        FIND_SCANS.with(|c| c.set(c.get() + 1));
        let Self { needle, ascii, probe, text, lowered, line } = self;
        if memchr::memchr(b'\n', needle.as_bytes()).is_some() {
            b.search_text_into(text);
            let at = match_line(text, lowered, needle, *ascii, None, keep)?;
            if keep {
                *line = search_text_line(b, at);
            }
            return Some((0, 0));
        }
        let mut found = None;
        b.search_pieces(from, text, |piece, start, raw| {
            let Some(at) = match_line(piece, lowered, needle, *ascii, *probe, keep) else {
                return false;
            };
            if keep {
                *line = nth_line(raw.unwrap_or(piece), at).map(str::to_string);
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
    let end = iter.next().unwrap_or(s.len());
    Some(&s[start..end])
}

fn probe_ascii_needle(needle: &[u8]) -> (u8, usize) {
    let rank = |b: u8| {
        b"etaonsrhldcumfpgwybvxjqz"
            .iter()
            .position(|&r| r == b)
            .unwrap_or(24)
    };
    needle
        .iter()
        .copied()
        .enumerate()
        .max_by_key(|&(_, b)| rank(b))
        .map_or((needle[0], 0), |(i, b)| (b, i))
}

#[inline]
fn second_probe_ascii(needle: &[u8], pos1: usize) -> (u8, usize) {
    let rank = |b: u8| {
        b"etaonsrhldcumfpgwybvxjqz"
            .iter()
            .position(|&r| r == b)
            .map_or(25, |p| p + 1)
    };
    needle
        .iter()
        .copied()
        .enumerate()
        .filter(|&(i, _)| i != pos1)
        .max_by_key(|&(_, b)| rank(b))
        .map_or((needle[0], 0), |(i, b)| (b, i))
}

fn find_ascii_ignore_case_from(
    hay: &[u8],
    needle: &[u8],
    p: u8,
    pos: usize,
    first_at: usize,
) -> Option<usize> {
    let n = needle.len();
    let start0 = first_at - pos;
    if n == 1 || hay[start0..start0 + n].eq_ignore_ascii_case(needle) {
        return Some(start0);
    }
    let limit = hay.len() - (n - 1 - pos);
    let next_at = first_at + 1;
    if next_at >= limit {
        return None;
    }
    let (p2, pos2) = second_probe_ascii(needle, pos);
    let base = next_at - pos;
    let scan = &hay[next_at..limit];
    let check = |rel: usize| {
        let start = base + rel;
        hay[start + pos2].to_ascii_lowercase() == p2
            && hay[start..start + n].eq_ignore_ascii_case(needle)
    };
    let up = p.to_ascii_uppercase();
    let rel = if p == up {
        memchr::memchr_iter(p, scan).find(|&rel| check(rel))?
    } else {
        memchr::memchr2_iter(p, up, scan).find(|&rel| check(rel))?
    };
    Some(base + rel)
}

// Finds `needle` case-insensitively in `text` without allocating or mutating on the ASCII path:
// returns the lines before the match when `lines`, or Some(0) for any match otherwise. Pieces split
// at line breaks lower as the whole does: final sigma never looks across one.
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
    let hay = text.as_bytes();
    let needle_bytes = needle.as_bytes();
    if ascii {
        let n = needle_bytes.len();
        if hay.len() < n {
            return None;
        }
        if let Some((p, pos)) = probe {
            let up = p.to_ascii_uppercase();
            let limit = hay.len() - (n - 1 - pos);
            let rel = if p == up {
                memchr::memchr(p, &hay[pos..limit])?
            } else {
                memchr::memchr2(p, up, &hay[pos..limit])?
            };
            // ASCII lowering differs only where U+212A or U+0130 lower to 'k' or 'i'.
            let special = memchr::memchr2(b'k', b'i', needle_bytes).is_some()
                && lowers_any_into_ascii(text);
            if !special {
                let at = find_ascii_ignore_case_from(hay, needle_bytes, p, pos, pos + rel)?;
                return Some(if lines {
                    memchr::memchr_iter(b'\n', &hay[..at]).count()
                } else {
                    0
                });
            }
        } else {
            let special = memchr::memchr2(b'k', b'i', needle_bytes).is_some()
                && lowers_any_into_ascii(text);
            if !special {
                let (p, pos) = probe_ascii_needle(needle_bytes);
                let up = p.to_ascii_uppercase();
                let limit = hay.len() - (n - 1 - pos);
                let rel = if p == up {
                    memchr::memchr(p, &hay[pos..limit])?
                } else {
                    memchr::memchr2(p, up, &hay[pos..limit])?
                };
                let at = find_ascii_ignore_case_from(hay, needle_bytes, p, pos, pos + rel)?;
                return Some(if lines {
                    memchr::memchr_iter(b'\n', &hay[..at]).count()
                } else {
                    0
                });
            }
        }
    } else if let Some((p, _)) = probe {
        let up = p.to_ascii_uppercase();
        let has = if p == up {
            memchr::memchr(p, hay).is_some()
        } else {
            memchr::memchr2(p, up, hay).is_some()
        };
        if !has {
            return None;
        }
    }
    lowercase_into(text, lowered);
    if !lines {
        return lowered.contains(needle).then_some(0);
    }
    let at = lowered.find(needle)?;
    Some(memchr::memchr_iter(b'\n', &lowered.as_bytes()[..at]).count())
}

// Only non-ASCII chars whose `to_lowercase` emits ASCII: U+212A (K -> k), U+0130 (İ -> i\u{307}).
fn lowers_into_ascii(ch: char) -> bool {
    matches!(ch, '\u{212A}' | '\u{130}')
}

fn lowers_any_into_ascii(text: &str) -> bool {
    memchr::memchr2(0xB0, 0xAA, text.as_bytes()).is_some() && text.contains(lowers_into_ascii)
}

// SWAR ASCII lowercasing (8 bytes/word) for opt-level="z" release builds.
fn lowercase_ascii(text: &mut str) {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    // SAFETY: only ASCII 'A'..='Z' bytes are modified to 'a'..='z', preserving UTF-8.
    let bytes = unsafe { text.as_bytes_mut() };
    // SAFETY: every bit pattern is a valid u64.
    let (head, words, tail) = unsafe { bytes.align_to_mut::<u64>() };
    head.make_ascii_lowercase();
    for word in words {
        let low = *word & (ONES * 0x7F);
        let above_z = low + ONES * u64::from(0x7F - b'Z');
        let from_a = low + ONES * u64::from(0x80 - b'A');
        let upper = !*word & from_a & !above_z & (ONES * 0x80);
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
        let ascii = if rest.is_ascii() {
            rest.len()
        } else {
            rest.bytes()
                .position(|b| !b.is_ascii())
                .unwrap_or(rest.len())
        };
        let start = out.len();
        out.push_str(&rest[..ascii]);
        lowercase_ascii(&mut out[start..]);
        let mut chars = rest[ascii..].chars();
        if let Some(ch) = chars.next() {
            out.extend(ch.to_lowercase());
        }
        rest = chars.as_str();
    }
}

fn search_text_line(b: &Block, line_idx: usize) -> Option<String> {
    let nth = |s: &str, i: usize| nth_line(s, i).map(str::to_string);
    let Some(out) = &b.full_output else {
        return nth(&lines_to_plain(&b.raw), line_idx);
    };
    let header = b.compact.as_deref().map(lines_to_plain).unwrap_or_default();
    if header.is_empty() {
        return nth(out, line_idx);
    }
    let header_slots = memchr::memchr_iter(b'\n', header.as_bytes()).count() + 1;
    if line_idx < header_slots {
        nth(&header, line_idx)
    } else {
        nth(out, line_idx - header_slots)
    }
}

fn preview_text(line: &str) -> String {
    strip_escapes(line).replace('\t', " ").trim().to_string()
}

pub fn wrap_lines(lines: &[Line<'static>], width: u16) -> Vec<Line<'static>> {
    wrap_lines_mapped(lines, width).0
}

fn wrap_lines_mapped(
    lines: &[Line<'static>],
    width: u16,
) -> (Vec<Line<'static>>, Vec<Option<CachedLineMap>>) {
    let mut out = Vec::new();
    let mut maps = Vec::new();
    wrap_lines_into(lines, width, (0, 0), &mut out, &mut maps);
    (out, maps)
}

#[derive(Clone, Copy)]
struct Unit {
    char_start: usize,
    byte_start: usize,
    width: usize,
    space: bool,
}

// Emits ASCII runs without invoking Unicode segmentation; boundaries between ASCII bytes always split except CR LF.
fn for_each_grapheme(text: &str, mut f: impl FnMut(usize, Grapheme<'_>)) {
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
            f(at, Grapheme::Ascii(&bytes[at..end]));
            at = end;
            continue;
        }
        end = at + 1;
        while !splits(end) {
            end += 1;
        }
        for (offset, grapheme) in text[at..end].grapheme_indices(true) {
            f(at + offset, Grapheme::Cluster(grapheme));
        }
        at = end;
    }
}

fn ascii_prefix(bytes: &[u8]) -> usize {
    let mut at = 0;
    for &word in bytes.as_chunks::<8>().0 {
        if u64::from_ne_bytes(word) & 0x8080_8080_8080_8080 != 0 {
            break;
        }
        at += 8;
    }
    at + bytes[at..].iter().take_while(|b| b.is_ascii()).count()
}

enum Grapheme<'a> {
    Ascii(&'a [u8]),
    Cluster(&'a str),
}

// SWAR cell-width sum over ASCII bytes (8 bytes/word).
fn ascii_run_cells(bytes: &[u8]) -> usize {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH: u64 = ONES << 7;
    let equal = |word: u64, byte: u8| {
        8 - (((word ^ (ONES * u64::from(byte))) + ONES * 0x7f) & HIGH).count_ones()
    };
    let (words, remainder) = bytes.as_chunks::<8>();
    let mut cells = 0u32;
    for &word in words {
        let word = u64::from_ne_bytes(word);
        let printable = ((word + ONES * 0x60) & HIGH).count_ones();
        cells += printable - equal(word, 0x7f) + equal(word, b'\t') * TAB_WIDTH as u32;
    }
    let rest: u32 = remainder.iter().map(|&b| ascii_cells(b) as u32).sum();
    (cells + rest) as usize
}

fn ascii_cells(byte: u8) -> usize {
    match byte {
        b'\t' => TAB_WIDTH,
        0x20..=0x7e => 1,
        _ => 0,
    }
}

fn break_at(start: usize, end: usize, len: usize, last_space: Option<usize>) -> usize {
    if end == len {
        end
    } else if let Some(space) = last_space.filter(|&s| s > start) {
        space + 1
    } else {
        end.max(start + 1)
    }
}

const SPACES_128: &str = "                                                                                                                                ";
const _: () = assert!(SPACES_128.len() == 128);

#[inline]
fn indent_span(n: usize) -> Span<'static> {
    if n <= SPACES_128.len() {
        Span::raw(&SPACES_128[..n])
    } else {
        Span::raw(" ".repeat(n))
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
    let (mut logical_start, mut logical_byte) = start;
    let mut joined = String::new();
    let mut units: Vec<Unit> = Vec::new();
    for line in lines {
        if let [span] = line.spans.as_slice() {
            let s = span.content.as_ref();
            if !s.is_empty()
                && s.len() <= width
                && s.is_ascii()
                && memchr::memchr(b'\t', s.as_bytes()).is_none()
            {
                out.push(Line::from(vec![span.clone()]));
                maps.push(Some(CachedLineMap::new(
                    logical_start,
                    logical_start + s.len(),
                    logical_byte,
                    logical_byte + s.len(),
                    0,
                )));
                logical_start += s.len() + 1;
                logical_byte += s.len() + 1;
                continue;
            }
        } else if let [rail_span, code_span] = line.spans.as_slice() {
            let code = code_span.content.as_ref();
            if rail_span.content == "│ "
                && rail_span.style != code_span.style
                && !code.is_empty()
                && 2 + code.len() <= width
                && code.is_ascii()
                && memchr::memchr(b'\t', code.as_bytes()).is_none()
            {
                let (chars, bytes) = (2 + code.len(), 4 + code.len());
                out.push(Line::from(vec![rail_span.clone(), code_span.clone()]));
                maps.push(Some(CachedLineMap::new(
                    logical_start,
                    logical_start + chars,
                    logical_byte,
                    logical_byte + bytes,
                    0,
                )));
                logical_start += chars + 1;
                logical_byte += bytes + 1;
                continue;
            }
        }
        let plain: &str = match line.spans.as_slice() {
            [] => "",
            [span] => &span.content,
            spans => {
                joined.clear();
                for span in spans {
                    joined.push_str(&span.content);
                }
                &joined
            }
        };
        if plain.is_empty() {
            out.push(Line::default());
            maps.push(Some(CachedLineMap::new(
                logical_start,
                logical_start,
                logical_byte,
                logical_byte,
                0,
            )));
            logical_start += 1;
            logical_byte += 1;
            continue;
        }
        let indent = hanging_indent(plain, width);
        let rail = is_rail_line(line);
        let mut cursor = SpanCursor::default();
        let mut emit_row = |from_char, to_char, from_byte, to_byte, first_row: bool| {
            let row_indent = if first_row { 0 } else { indent };
            let row = rebuild(line, from_byte, to_byte, &mut cursor, row_indent, rail);
            out.push(row);
            maps.push(Some(CachedLineMap::new(
                logical_start + from_char,
                logical_start + to_char,
                logical_byte + from_byte,
                logical_byte + to_byte,
                row_indent,
            )));
        };
        let bytes = plain.as_bytes();
        let line_chars;
        if is_printable_ascii(bytes) {
            line_chars = bytes.len();
            let (mut start, mut first_row) = (0usize, true);
            if let [span] = line.spans.as_slice() {
                let style = span.style;
                while start < bytes.len() {
                    let avail = if first_row { width } else { width - indent };
                    let end = (start + avail).min(bytes.len());
                    let cut = if end == bytes.len() {
                        end
                    } else if let Some(rel) = memchr::memrchr(b' ', &bytes[start + 1..end]) {
                        start + rel + 2
                    } else {
                        end
                    };
                    let row_indent = if first_row { 0 } else { indent };
                    let body = Span::styled(plain[start..cut].to_owned(), style);
                    let spans = if row_indent > 0 {
                        vec![indent_span(row_indent), body]
                    } else {
                        vec![body]
                    };
                    out.push(Line::from(spans));
                    maps.push(Some(CachedLineMap::new(
                        logical_start + start,
                        logical_start + cut,
                        logical_byte + start,
                        logical_byte + cut,
                        row_indent,
                    )));
                    start = cut;
                    first_row = false;
                }
            } else {
                while start < bytes.len() {
                    let avail = if first_row { width } else { width - indent };
                    let end = (start + avail).min(bytes.len());
                    let cut = if end == bytes.len() {
                        end
                    } else if let Some(rel) = memchr::memrchr(b' ', &bytes[start + 1..end]) {
                        start + rel + 2
                    } else {
                        end
                    };
                    emit_row(start, cut, start, cut, first_row);
                    start = cut;
                    first_row = false;
                }
            }
        } else if plain.is_ascii() {
            line_chars = bytes.len();
            let (mut start, mut first_row) = (0usize, true);
            while start < bytes.len() {
                let avail = if first_row { width } else { width - indent };
                let (mut used, mut end, mut last_space) = (0usize, start, None);
                while end < bytes.len() {
                    let byte = bytes[end];
                    let w = ascii_cells(byte);
                    if used + w > avail {
                        break;
                    }
                    if byte == b' ' || byte == b'\t' {
                        last_space = Some(end);
                    }
                    used += w;
                    end += 1;
                }
                let cut = break_at(start, end, bytes.len(), last_space);
                emit_row(start, cut, start, cut, first_row);
                start = cut;
                first_row = false;
            }
        } else {
            units.clear();
            let mut chars = 0usize;
            for_each_grapheme(plain, |byte_start, grapheme| match grapheme {
                Grapheme::Ascii(bytes) => {
                    units.extend(bytes.iter().enumerate().map(|(i, &b)| Unit {
                        char_start: chars + i,
                        byte_start: byte_start + i,
                        width: ascii_cells(b),
                        space: (b as char).is_whitespace(),
                    }));
                    chars += bytes.len();
                }
                Grapheme::Cluster(cluster) => {
                    units.push(Unit {
                        char_start: chars,
                        byte_start,
                        width: cell_width(cluster),
                        space: cluster.chars().all(char::is_whitespace),
                    });
                    chars += str_chars(cluster);
                }
            });
            line_chars = chars;
            let (mut start, mut first_row) = (0usize, true);
            while start < units.len() {
                let avail = if first_row { width } else { width - indent };
                let (mut used, mut end, mut last_space) = (0usize, start, None);
                while end < units.len() {
                    let unit = units[end];
                    if used + unit.width > avail {
                        break;
                    }
                    if unit.space {
                        last_space = Some(end);
                    }
                    used += unit.width;
                    end += 1;
                }
                let cut = break_at(start, end, units.len(), last_space);
                let (from_char, from_byte) = (units[start].char_start, units[start].byte_start);
                let (to_char, to_byte) = match units.get(cut) {
                    Some(u) => (u.char_start, u.byte_start),
                    None => (chars, plain.len()),
                };
                emit_row(from_char, to_char, from_byte, to_byte, first_row);
                start = cut;
                first_row = false;
            }
        }
        logical_start += line_chars + 1;
        logical_byte += plain.len() + 1;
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
    let leading: usize = text.as_bytes()[..text.len() - rest.len()]
        .iter()
        .map(|&b| if b == b'\t' { TAB_WIDTH } else { 1 })
        .sum();
    let mut chars = rest.chars();
    let marker = match (chars.next(), chars.next()) {
        (Some('•' | '-' | '*'), Some(' ')) => 2,
        (Some('│'), Some(' ')) => {
            let code: usize = chars
                .as_str()
                .bytes()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .map(|b| if b == b'\t' { TAB_WIDTH } else { 1 })
                .sum();
            let indent = leading + 2 + code;
            return if indent < width / 2 {
                indent
            } else if leading + 2 < width / 2 {
                leading + 2
            } else {
                0
            };
        }
        (Some(d), _) if d.is_ascii_digit() => {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            match rest.as_bytes().get(digits..digits + 2) {
                Some([b'.' | b')', b' ']) => digits + 2,
                _ => 0,
            }
        }
        _ => 0,
    };
    let indent = leading + marker;
    if indent >= width / 2 {
        0
    } else {
        indent
    }
}

fn surface_line(
    mut line: Line<'static>,
    width: u16,
    background: ratatui::style::Color,
) -> Line<'static> {
    line.style = line.style.bg(background);
    for span in &mut line.spans {
        span.style = span.style.bg(background);
    }
    let used = line.width();
    if used < width as usize {
        line.spans.push(Span::styled(
            " ".repeat(width as usize - used),
            Style::new().bg(background),
        ));
    }
    line
}

fn covered_chars(start: TextPoint, end: TextPoint, block: usize, len: usize) -> (usize, usize) {
    let from = if block == start.block {
        start.offset.min(len)
    } else {
        0
    };
    let to = if block == end.block {
        end.offset.saturating_add(1).min(len)
    } else {
        len
    };
    (from, to)
}

fn selection_contains_block(selection: Selection<TextPoint>, block: usize) -> bool {
    let (start, end) = selection.ordered();
    block >= start.block && block <= end.block
}

fn display_column_to_char_offset(text: &str, column: usize) -> usize {
    let (mut used, mut chars) = (0usize, 0usize);
    for grapheme in text.graphemes(true) {
        let w = cell_width(grapheme);
        if used + w > column {
            return chars;
        }
        used += w;
        chars += str_chars(grapheme);
    }
    chars
}

fn char_offset_to_display_column(text: &str, offset: usize) -> usize {
    let byte = text
        .char_indices()
        .nth(offset)
        .map_or(text.len(), |(b, _)| b);
    text[..byte].graphemes(true).map(cell_width).sum()
}

#[derive(Default)]
struct SpanCursor {
    span: usize,
    start: usize,
}

fn rebuild(
    line: &Line<'static>,
    from: usize,
    to: usize,
    cursor: &mut SpanCursor,
    indent: usize,
    rail: bool,
) -> Line<'static> {
    while line
        .spans
        .get(cursor.span)
        .is_some_and(|s| cursor.start + s.content.len() <= from)
    {
        cursor.start += line.spans[cursor.span].content.len();
        cursor.span += 1;
    }
    let prefix_spans = if indent == 0 {
        0
    } else if rail && indent >= 2 {
        2
    } else {
        1
    };
    let rem_spans = line.spans.len().saturating_sub(cursor.span);
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(prefix_spans + rem_spans.clamp(1, 4));
    if indent > 0 {
        if rail && indent >= 2 {
            spans.push(Span::styled("│ ", line.spans[0].style));
            spans.push(indent_span(indent - 2));
        } else {
            spans.push(indent_span(indent));
        }
    }
    let mut buf = String::new();
    let mut style: Option<Style> = None;
    let mut span_start = cursor.start;
    for span in &line.spans[cursor.span.min(line.spans.len())..] {
        let span_end = span_start + span.content.len();
        let (lo, hi) = (from.max(span_start), to.min(span_end));
        if lo < hi {
            if style.is_some_and(|cur| cur != span.style) {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    style.unwrap_or_default(),
                ));
            }
            style = Some(span.style);
            let text = &span.content[lo - span_start..hi - span_start];
            if buf.is_empty() {
                buf.reserve(hi - lo);
            }
            if memchr::memchr(b'\t', text.as_bytes()).is_some() {
                for ch in text.chars() {
                    if ch == '\t' {
                        buf.extend(std::iter::repeat_n(' ', TAB_WIDTH));
                    } else {
                        buf.push(ch);
                    }
                }
            } else {
                buf.push_str(text);
            }
        }
        span_start = span_end;
        if span_start >= to {
            break;
        }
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
        "path/to/file.rs:214",
    ];

    fn rand_line(rng: &mut Rng) -> Line<'static> {
        let st = [Style::default(), Style::default().fg(theme::DIM), Style::default().fg(theme::CODE), Style::default().add_modifier(Modifier::BOLD)];
        let mut spans = Vec::new();
        if rng.below(6) == 0 { spans.push(Span::styled("│ ", st[1])); }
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
}
