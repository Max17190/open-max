use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;
use crate::ui::text::{cell_width, paint_line, push_stripped, strip_escapes, Selection, TAB_WIDTH};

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
            chars += span.content.chars().count();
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

    pub fn filter_matches(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return (0..self.blocks.len()).collect();
        }
        let mut find = Find::new(query);
        self.blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| find.first_match_line(b).is_some())
            .map(|(i, _)| i)
            .collect()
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
            if let Some(line_idx) = find.first_match_line(b) {
                if let Some(line) = search_text_line(b, line_idx) {
                    return Some(preview_text(&line));
                }
            }
        } else {
            b.search_text_into(&mut find.text);
        }
        let first_content = find.text.split('\n').position(|l| !l.trim().is_empty());
        Some(
            first_content
                .and_then(|idx| search_text_line(b, idx))
                .map(|l| preview_text(&l))
                .unwrap_or_default(),
        )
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

fn plain_chars(lines: &[Line<'static>]) -> usize {
    let chars: usize = lines
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| span.content.chars().count())
        .sum();
    chars + lines.len().saturating_sub(1)
}

struct Find {
    needle: String,
    ascii: bool,
    text: String,
    lowered: String,
}

impl Find {
    fn new(query: &str) -> Self {
        let needle = query.to_lowercase();
        Self {
            ascii: needle.is_ascii(),
            needle,
            text: String::new(),
            lowered: String::new(),
        }
    }

    fn first_match_line(&mut self, b: &Block) -> Option<usize> {
        b.search_text_into(&mut self.text);
        let (text, at) = if self.ascii && !lowers_any_into_ascii(&self.text) {
            lowercase_ascii(&mut self.text);
            let at = self.text.find(&self.needle)?;
            (&self.text, at)
        } else {
            lowercase_into(&self.text, &mut self.lowered);
            let at = self.lowered.find(&self.needle)?;
            (&self.lowered, at)
        };
        Some(
            text.as_bytes()[..at]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count(),
        )
    }
}

// Only non-ASCII chars whose `to_lowercase` emits ASCII: U+212A (K -> k), U+0130 (İ -> i\u{307}).
fn lowers_into_ascii(ch: char) -> bool {
    matches!(ch, '\u{212A}' | '\u{130}')
}

fn lowers_any_into_ascii(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.contains(&0xB0) || bytes.contains(&0xAA)) && text.contains(lowers_into_ascii)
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
    let nth = |s: &str, i: usize| s.split('\n').nth(i).map(str::to_string);
    let Some(out) = &b.full_output else {
        return nth(&lines_to_plain(&b.raw), line_idx);
    };
    let header = b.compact.as_deref().map(lines_to_plain).unwrap_or_default();
    if header.is_empty() {
        return nth(out, line_idx);
    }
    let header_slots = header.matches('\n').count() + 1;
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
        if let Some(cr) = bytes[at..end]
            .iter()
            .position(|&b| b == b'\r')
            .map(|p| at + p)
        {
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

fn wrap_lines_into(
    lines: &[Line<'static>],
    width: u16,
    start: (usize, usize),
    out: &mut Vec<Line<'static>>,
    maps: &mut Vec<Option<CachedLineMap>>,
) {
    let width = width.max(8) as usize;
    let (mut logical_start, mut logical_byte) = start;
    let mut joined = String::new();
    let mut units: Vec<Unit> = Vec::new();
    for line in lines {
        if let [span] = line.spans.as_slice() {
            let s = span.content.as_ref();
            if !s.is_empty() && s.is_ascii() && s.len() <= width && !s.contains('\t') {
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
                && code.is_ascii()
                && 2 + code.len() <= width
                && !code.contains('\t')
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
            let mut row = rebuild(line, from_byte, to_byte, &mut cursor);
            if !first_row && indent > 0 {
                if rail && indent >= 2 {
                    row.spans.insert(0, Span::raw(" ".repeat(indent - 2)));
                    row.spans.insert(0, Span::styled("│ ", line.spans[0].style));
                } else {
                    row.spans.insert(0, Span::raw(" ".repeat(indent)));
                }
            }
            out.push(row);
            maps.push(Some(CachedLineMap::new(
                logical_start + from_char,
                logical_start + to_char,
                logical_byte + from_byte,
                logical_byte + to_byte,
                if first_row { 0 } else { indent },
            )));
        };
        let line_chars;
        if plain.is_ascii() {
            let bytes = plain.as_bytes();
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
                    chars += cluster.chars().count();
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

fn hanging_indent(text: &str, width: usize) -> usize {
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
        chars += grapheme.chars().count();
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

fn rebuild(line: &Line<'static>, from: usize, to: usize, cursor: &mut SpanCursor) -> Line<'static> {
    while line
        .spans
        .get(cursor.span)
        .is_some_and(|s| cursor.start + s.content.len() <= from)
    {
        cursor.start += line.spans[cursor.span].content.len();
        cursor.span += 1;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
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
            if text.contains('\t') {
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

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    const PIECES: &[&str] = &[
        "a",
        "word",
        "x1",
        " ",
        " ",
        "\t",
        "- ",
        "* ",
        "• ",
        "│ ",
        "12. ",
        "3) ",
        ".",
        ")",
        "`",
        "漢",
        "かな",
        "e\u{301}",
        "\u{308}",
        "漢\u{301}",
        "\u{200d}",
        "🦀",
        "👩\u{200d}💻",
        "👍\u{1f3fd}",
        "❤\u{fe0f}",
        "🇺🇸",
        "🇫",
        "\u{1100}\u{1161}\u{11a8}",
        "\u{600}1",
        "\u{915}\u{94d}\u{937}",
        "\u{903}",
        "\r",
        "\n",
        "\r\n",
        "\u{1b}",
        "\u{0}",
        "\u{7f}",
        "\u{a0}",
        "\u{85}",
        "\u{3000}",
        "path/to/file.rs:214",
    ];

    fn random_line(rng: &mut Rng) -> Line<'static> {
        let styles = [
            Style::default(),
            Style::default().fg(theme::DIM),
            Style::default().fg(theme::CODE),
            Style::default().add_modifier(Modifier::BOLD),
        ];
        let mut spans = Vec::new();
        if rng.below(6) == 0 {
            spans.push(Span::styled("│ ", styles[1]));
        }
        for _ in 0..rng.below(4) {
            let mut text = String::new();
            for _ in 0..rng.below(24) {
                text.push_str(PIECES[rng.below(PIECES.len())]);
            }
            spans.push(Span::styled(text, styles[rng.below(styles.len())]));
        }
        Line::from(spans)
    }

    #[test]
    fn the_wrapper_splits_every_line_as_the_segmenter_wraps_it() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..3_000 {
            let mut lines: Vec<Line<'static>> = (0..1 + rng.below(4))
                .map(|_| random_line(&mut rng))
                .collect();
            lines.extend(lines.clone());
            let measured = LineCells::measure(&lines);
            for (line, &cells) in lines.iter().zip(&measured.cells) {
                assert_eq!(
                    line_cells(line),
                    wrap_reference::line_cells(line),
                    "case {case}: {line:?}"
                );
                assert_eq!(
                    cells as usize,
                    wrap_reference::line_cells(line),
                    "case {case}, measured at push: {line:?}"
                );
            }
            for width in [1, 8, 9, 10, 13, 17, 24, 40, 60, 80, 120] {
                assert_eq!(
                    wrap_lines_mapped(&lines, width),
                    wrap_reference::wrap_lines_mapped(&lines, width),
                    "case {case} at width {width}: {lines:?}",
                );
            }
        }
    }

    #[test]
    fn anchor_finds_the_same_block_after_a_rewrap() {
        let mut t = Transcript::new();
        t.set_width(30);
        for i in 0..20 {
            t.push_user(vec![Line::from(format!(
                "block {i:02} body long enough to wrap at thirty columns"
            ))]);
        }
        let anchor = t.anchor_at(10).unwrap();
        assert_eq!(t.resolve_anchor(anchor), 10);
        let total = t.len();
        let block = t.locate(total - 10).unwrap().0;

        t.set_width(120);
        let from_bottom = t.resolve_anchor(anchor);
        assert!(from_bottom >= 1);
        let index = t.len() - from_bottom;
        assert_eq!(t.locate(index).unwrap().0, block);

        t.set_width(24);
        let index = t.len() - t.resolve_anchor(anchor);
        assert_eq!(t.locate(index).unwrap().0, block);
    }

    #[test]
    fn literal_rail_content_wraps_without_fabricated_fence_chrome() {
        let mut t = Transcript::new();
        t.set_width(24);
        t.push_assistant(vec![Line::from(
            "│ a literal border line long enough to wrap at this width",
        )]);
        let rows = text(&t.lines());
        let wrapped: Vec<&String> = rows.iter().filter(|r| !r.trim().is_empty()).collect();
        assert!(wrapped.len() >= 2, "expected a wrap: {rows:?}");
        assert!(wrapped[0].starts_with("│ "));
        for row in &wrapped[1..] {
            assert!(
                !row.trim_start().starts_with('│'),
                "fabricated rail on literal content: {row:?}"
            );
        }
    }

    #[test]
    fn wrapped_code_lines_keep_the_fence_rail() {
        let mut t = Transcript::new();
        t.set_width(30);
        t.push_assistant(crate::ui::markdown::render(
            "```rust\nlet value = a_deliberately_long_identifier_that_wraps + another_long_identifier;\n```",
        ));
        let rows = text(&t.lines());
        let code_rows: Vec<&String> = rows
            .iter()
            .filter(|row| row.contains("identifier") || row.contains("let value"))
            .collect();
        assert!(code_rows.len() >= 2, "expected a wrapped fence: {rows:?}");
        for row in code_rows {
            assert!(
                row.starts_with("│ "),
                "a fence row escaped the rail: {row:?}"
            );
        }
    }

    #[test]
    fn literal_rail_prefixed_content_is_not_chrome() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("│ literal table border")]);
        t.select_prev();
        assert_eq!(
            t.selected_copy_text().as_deref(),
            Some("│ literal table border")
        );

        assert!(t.begin_text_selection_at(0, 0));
        assert!(t.update_text_selection_at(0, 21));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("│ literal table border"));
    }

    #[test]
    fn copied_block_carries_no_fence_rails() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(crate::ui::markdown::render(
            "Intro.\n\n```rust\nfn a() -> u32 { 1 }\nfn b() -> u32 { 2 }\n```\n\nOutro.",
        ));
        t.select_prev();
        let copied = t.selected_copy_text().unwrap();
        assert!(text(&t.lines()).iter().any(|row| row == "│ rust"));
        assert_eq!(
            copied,
            "Intro.\n\nfn a() -> u32 { 1 }\nfn b() -> u32 { 2 }\n\nOutro."
        );
    }

    #[test]
    fn a_wrapped_code_line_continues_under_its_indent() {
        let mut t = Transcript::new();
        t.set_width(30);
        t.push_assistant(crate::ui::markdown::render(
            "```rust\n    let value = compute(input, &config).map(|v| v * 2);\n\tlet tabbed = compute(input, &config).map(|v| v);\n                    let deep = compute(input, &config);\n```",
        ));
        assert_eq!(
            text(&t.lines()),
            [
                "│ rust",
                "│     let value = ",
                "│     compute(input, ",
                "│     &config).map(|v| v * 2);",
                "│     let tabbed = ",
                "│     compute(input, ",
                "│     &config).map(|v| v);",
                "│                     let ",
                "│ deep = compute(input, ",
                "│ &config);",
                "",
            ],
        );
    }

    #[test]
    fn mouse_selection_is_release_inclusive_and_rail_free() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(crate::ui::markdown::render(
            "```rust\nfn a() -> u32 { 1 }\n```",
        ));
        let li = text(&t.lines())
            .iter()
            .position(|l| l.contains("fn a"))
            .unwrap();

        assert!(t.begin_text_selection_at(li, 2));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");

        assert!(t.begin_text_selection_at(li, 0));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");

        assert!(t.begin_text_selection_at(li - 1, 0));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");
    }

    #[test]
    fn a_gesture_survives_its_own_release() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "beta");

        assert!(t.select_line_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "alpha beta gamma");
    }

    #[test]
    fn a_selection_builds_the_text_it_reads_and_frees_it_when_it_ends() {
        let built = |t: &Transcript| {
            t.blocks
                .iter()
                .filter(|block| block.selectable.is_some())
                .count()
        };
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);
        t.push_assistant(vec![Line::from("delta epsilon")]);
        t.push_assistant(vec![Line::from("zeta eta theta")]);
        t.wrap_all();
        assert_eq!(built(&t), 0, "a block built its text with no selection");

        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "beta");
        assert_eq!(built(&t), 1);
        assert!(t.selection_columns(0).is_some());

        assert!(t.begin_text_selection_at(0, 11));
        t.end_text_selection_at(4, 3);
        assert_eq!(t.selected_text().unwrap(), "gamma\n\ndelta epsilon\n\nzeta");
        assert_eq!(
            built(&t),
            2,
            "the press dropped the word's text and built the ends' own"
        );

        assert!(t.clear_text_selection());
        assert_eq!(built(&t), 0, "a cleared selection kept the text it built");
        assert!(t.begin_text_selection_at(0, 3));
        t.end_text_selection_at(0, 3);
        assert!(!t.has_text_selection());
        assert_eq!(
            built(&t),
            0,
            "a click that selected nothing kept the text it built"
        );
    }

    #[test]
    fn a_dragged_gesture_still_takes_the_release_cell() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.select_word_at(0, 7));
        assert!(t.update_text_selection_at(0, 12));
        t.end_text_selection_at(0, 12);
        assert_eq!(t.selected_text().unwrap(), "beta ga");
    }

    #[test]
    fn a_coalesced_gesture_drag_still_reaches_the_release_cell() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 12);
        assert_eq!(t.selected_text().unwrap(), "beta ga");
    }

    #[test]
    fn a_gesture_drag_returning_to_the_press_cell_keeps_the_word() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.select_word_at(0, 7));
        assert!(t.update_text_selection_at(0, 12));
        assert!(t.update_text_selection_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "beta");
    }

    #[test]
    fn a_plain_press_selects_to_the_release_cell_without_drag_events() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.begin_text_selection_at(0, 0));
        t.end_text_selection_at(0, 9);
        assert_eq!(t.selected_text().unwrap(), "alpha beta");
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn wraps_at_word_boundaries() {
        let lines = vec![Line::from("the quick brown fox jumps over the lazy dog")];
        let wrapped = wrap_lines(&lines, 16);
        for l in text(&wrapped) {
            assert!(l.chars().count() <= 16, "line too long: {l:?}");
        }
        assert_eq!(
            text(&wrapped).join(""),
            "the quick brown fox jumps over the lazy dog"
        );
    }

    #[test]
    fn wrapped_list_items_hang_under_their_marker() {
        let wrapped = text(&wrap_lines(&[Line::from("• alpha beta gamma delta")], 16));
        assert_eq!(wrapped[0], "• alpha beta ");
        for row in &wrapped[1..] {
            assert!(row.starts_with("  "), "continuation not indented: {row:?}");
            assert!(row.chars().count() <= 16, "line too long: {row:?}");
        }
        let rejoined: String = std::iter::once(wrapped[0].clone())
            .chain(wrapped[1..].iter().map(|r| r[2..].to_string()))
            .collect();
        assert_eq!(rejoined, "• alpha beta gamma delta");

        let numbered = text(&wrap_lines(&[Line::from("12. alpha beta gamma delta")], 16));
        assert!(numbered[1].starts_with("    "), "{:?}", numbered[1]);

        let prose = text(&wrap_lines(&[Line::from("alpha beta gamma delta")], 12));
        assert!(!prose[1].starts_with(' '), "{:?}", prose[1]);
    }

    #[test]
    fn hanging_indent_applies_to_the_unicode_path_too() {
        let wrapped = text(&wrap_lines(&[Line::from("• héllo wörld again now")], 14));
        assert!(wrapped.len() > 1);
        for row in &wrapped[1..] {
            assert!(row.starts_with("  "), "continuation not indented: {row:?}");
        }
    }

    #[test]
    fn mouse_selection_accounts_for_the_hanging_indent() {
        let mut t = Transcript::new();
        t.set_width(20);
        t.push(vec![Line::from("• alpha beta gamma delta")]);
        let rendered = text(&t.lines());
        let row = rendered
            .iter()
            .position(|r| r.trim_start() == "delta")
            .expect("wrapped continuation row");
        assert_eq!(rendered[row], "  delta");

        assert!(t.begin_text_selection_at(row, 2));
        assert!(t.update_text_selection_at(row, 7));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("delta"));
        assert_eq!(t.selection_columns(row), Some((2, 7)));
    }

    #[test]
    fn double_click_selects_the_whole_token() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push(vec![Line::from("edited crates/tui/src/app.rs:42 ok")]);
        let row = 0;
        let col = "edited cr".len();

        assert!(t.select_word_at(row, col));
        t.finish_text_selection();
        assert_eq!(
            t.selected_text().as_deref(),
            Some("crates/tui/src/app.rs:42"),
        );
        let (from, to) = t.selection_columns(row).expect("highlight");
        assert_eq!(to - from, "crates/tui/src/app.rs:42".chars().count());
    }

    #[test]
    fn double_click_selects_a_one_character_word() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push(vec![Line::from("let x = 1")]);
        assert!(t.select_word_at(0, 4));
        t.finish_text_selection();
        assert!(t.has_text_selection());
        assert_eq!(t.selected_text().as_deref(), Some("x"));
    }

    #[test]
    fn triple_click_selects_the_logical_line_across_wraps() {
        let mut t = Transcript::new();
        t.set_width(16);
        t.push(vec![
            Line::from("first line here"),
            Line::from("second line that wraps across rows"),
        ]);
        let rendered = text(&t.lines());
        let row = rendered
            .iter()
            .position(|r| r.contains("across"))
            .expect("a continuation row of the second line");
        assert!(row > 1, "the second line must actually wrap");

        assert!(t.select_line_at(row, 2));
        t.finish_text_selection();
        assert_eq!(
            t.selected_text().as_deref(),
            Some("second line that wraps across rows"),
        );
    }

    #[test]
    fn a_gesture_on_a_blank_line_clears_the_previous_selection() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push(vec![
            Line::from("alpha beta"),
            Line::from(""),
            Line::from("gamma"),
        ]);
        assert!(t.select_word_at(0, 0));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("alpha"));

        assert!(!t.select_line_at(1, 0));
        assert_eq!(
            t.selected_text(),
            None,
            "stale selection after a blank line"
        );
        assert!(!t.has_text_selection());
    }

    #[test]
    fn a_click_that_never_moved_is_not_a_selection() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push(vec![Line::from("hello there")]);
        assert!(t.begin_text_selection_at(0, 3));
        t.finish_text_selection();
        assert!(!t.has_text_selection());
        assert_eq!(t.selected_text(), None);
    }

    #[test]
    fn hard_breaks_long_tokens() {
        let lines = vec![Line::from("abcdefghijklmnopqrstuvwxyz")];
        let wrapped = wrap_lines(&lines, 10);
        assert_eq!(text(&wrapped), vec!["abcdefghij", "klmnopqrst", "uvwxyz"]);
    }

    #[test]
    fn wrapping_never_splits_emoji_or_combining_graphemes() {
        let wrapped = wrap_lines(&[Line::from("1234567👩‍💻x")], 9);
        assert_eq!(text(&wrapped), vec!["1234567👩‍💻", "x"]);

        let wrapped = wrap_lines(&[Line::from("1234567e\u{301}x")], 8);
        assert_eq!(text(&wrapped), vec!["1234567e\u{301}", "x"]);
    }

    #[test]
    fn empty_line_survives() {
        let wrapped = wrap_lines(&[Line::default()], 10);
        assert_eq!(wrapped.len(), 1);
    }

    fn painted(line: &Line<'static>, width: u16) -> String {
        let area = ratatui::layout::Rect::new(0, 0, width, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        buf.set_line(0, 0, line, width);
        let row: String = (0..width).map(|x| buf[(x, 0)].symbol()).collect();
        row.trim_end().to_string()
    }

    #[test]
    fn tab_indented_tool_output_renders_indented_and_copies_with_its_tab() {
        let mut t = Transcript::new();
        t.set_width(60);
        let output = "build:\n\tcargo build --release\n";
        t.push_tool(
            vec![Line::from("✓ Read Makefile")],
            output.to_string(),
            true,
        );
        assert!(t.expand_last_tool());
        let lines = t.lines();
        let row = text(&lines)
            .iter()
            .position(|r| r.contains("cargo build"))
            .expect("the recipe line");
        assert_eq!(painted(&lines[row], 60), "      cargo build --release");

        assert!(t.begin_text_selection_at(row, 2));
        assert!(t.update_text_selection_at(row, 10));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("\tcargo"));
        assert_eq!(t.selection_columns(row), Some((2, 11)));
        assert!(t.begin_text_selection_at(row, 5));
        assert!(t.update_text_selection_at(row, 6));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("\tc"));

        t.select_block(0);
        assert_eq!(t.selected_copy_text().as_deref(), Some(output));
    }

    #[test]
    fn tab_indented_code_fence_renders_indented_and_copies_with_its_tab() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(crate::ui::markdown::render(
            "```go\nfunc main() {\n\tfmt.Println(1)\n}\n```",
        ));
        let lines = t.lines();
        let row = text(&lines)
            .iter()
            .position(|r| r.contains("Println"))
            .expect("the fenced line");
        assert_eq!(painted(&lines[row], 60), "│     fmt.Println(1)");

        t.select_block(0);
        let copied = t.selected_copy_text().unwrap();
        assert!(copied.contains("\n\tfmt.Println(1)\n"), "{copied:?}");
    }

    #[test]
    fn a_wrapped_tab_indented_line_hangs_under_its_code() {
        let tabbed = wrap_lines(&[Line::from("\tlet value = first + second + third")], 24);
        let spaced = wrap_lines(&[Line::from("    let value = first + second + third")], 24);
        let painted_rows =
            |rows: &[Line<'static>]| rows.iter().map(|r| painted(r, 24)).collect::<Vec<_>>();
        assert!(tabbed.len() > 1, "expected a wrap");
        assert_eq!(painted_rows(&tabbed), painted_rows(&spaced));
    }

    #[test]
    fn colored_tool_output_renders_without_escape_fragments() {
        let mut t = Transcript::new();
        t.set_width(60);
        let output = "\u{1b}[1m\u{1b}[31merror\u{1b}[0m: mismatched types\n\
                      see \u{1b}]8;;https://example.com/e0308\u{7}E0308\u{1b}]8;;\u{1b}\\ for more";
        let compact = crate::ui::tool_card::tool_block("bash", "cargo build", false, output, None);
        t.push_tool(compact, output.to_string(), false);
        let no_fragments = |rows: &[String]| {
            for row in rows {
                assert!(
                    !row.contains("[31m") && !row.contains("[0m") && !row.contains("]8;;"),
                    "an escape fragment reached the screen: {row:?}"
                );
            }
        };
        let rows: Vec<String> = t.lines().iter().map(|l| painted(l, 60)).collect();
        assert_eq!(
            rows[1..3],
            ["  error: mismatched types", "  see E0308 for more"]
        );
        no_fragments(&rows);

        t.select_block(0);
        assert!(t.toggle_fold_selected());
        let rows: Vec<String> = t.lines().iter().map(|l| painted(l, 60)).collect();
        assert_eq!(rows[1], "  error: mismatched types", "{rows:#?}");
        no_fragments(&rows);

        assert_eq!(
            t.block_preview(0, "for more").as_deref(),
            Some("see E0308 for more")
        );

        assert_eq!(t.selected_copy_text().as_deref(), Some(output));
    }

    #[test]
    fn find_matches_colored_tool_output_as_shown() {
        let mut t = Transcript::new();
        t.set_width(60);
        let output = "\u{1b}[0m\n\
                      \u{1b}[1m\u{1b}[31merror\u{1b}[0m\u{1b}[1m: mismatched types\u{1b}[0m\n\
                      a fat\u{1b}[33mal\u{1b}[0m warning";
        t.push_tool(vec![Line::from("✗ bash cargo build")], output.into(), false);
        assert_eq!(t.filter_matches("error: mismatched"), vec![0]);
        assert_eq!(t.filter_matches("fatal"), vec![0]);
        assert_eq!(t.filter_matches("[31m"), Vec::<usize>::new());
        assert_eq!(t.filter_matches("[0m"), Vec::<usize>::new());
        assert_eq!(
            t.block_preview(0, "error: mismatched").as_deref(),
            Some("error: mismatched types")
        );
        assert_eq!(
            t.block_preview(0, "fatal").as_deref(),
            Some("a fatal warning")
        );

        let mut bare = Transcript::new();
        bare.set_width(60);
        bare.push_tool(Vec::new(), output.into(), false);
        assert_eq!(
            bare.block_preview(0, "").as_deref(),
            Some("error: mismatched types")
        );
        assert_eq!(bare.filter_matches("error: mismatched"), vec![0]);
    }

    #[test]
    fn transcript_appends_wrapped_blocks_with_spacer() {
        let mut t = Transcript::new();
        t.set_width(10);
        t.push(vec![Line::from("hello world wide")]);
        assert!(t.len() >= 2);
        assert_eq!(text(&t.lines())[0], "hello ");
    }

    fn awkward_lines() -> Vec<Line<'static>> {
        vec![
            Line::from("plain prose that runs well past any narrow width you could pick"),
            Line::from("short"),
            Line::from(""),
            Line::from("• a bullet whose continuation rows hang under the marker text"),
            Line::from("12. a numbered item that also hangs once it wraps around"),
            Line::from("\tindented\twith\ttabs between words that wrap"),
            Line::from("漢字テキストと english mixed 漢字テキスト wraps on wide cells"),
            Line::from(vec![
                Span::raw("joined e"),
                Span::raw("\u{301} across spans é é é"),
            ]),
            Line::from("e\u{301}e\u{301} 👩\u{200d}💻👩\u{200d}💻 emoji 👩\u{200d}💻 and marks"),
            Line::from("a_single_unbroken_token_far_longer_than_the_row_it_lands_in"),
            Line::from("bell\u{7} and esc\u{1b} controls"),
        ]
    }

    fn rows_and_maps(block: &mut Block, width: u16) -> Vec<(Line<'static>, Option<CachedLineMap>)> {
        block.ensure_cache(width);
        block.height = block.wrapped_height();
        (0..block.height)
            .map(|row| {
                let (at, into) = block.chunk_row(row);
                let (line, map) = block
                    .wrapped_row(at, into, width)
                    .expect("a block wrapped whole has every row");
                (line.clone(), map)
            })
            .collect()
    }

    #[test]
    fn a_long_block_wrapped_by_the_chunk_holds_the_rows_a_whole_wrap_makes() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut lines = awkward_lines();
        lines.extend((0..60).map(|_| random_line(&mut rng)));
        lines.extend(awkward_lines());
        for kind in [BlockKind::User, BlockKind::Assistant] {
            set_chunk_lines(None);
            let mut whole = Block::new(kind, lines.clone());
            assert!(
                whole.chunks.is_none(),
                "{} lines of under 16 KiB make one chunk",
                lines.len()
            );
            for size in [1, 2, 3, 7, 40] {
                set_chunk_lines(Some(size));
                for width in [9, 17, 40, 83] {
                    let mut chunked = Block::new(kind, lines.clone());
                    assert_eq!(
                        chunked.chunk_count(),
                        lines.len().div_ceil(size),
                        "{size}-line chunks"
                    );
                    let estimate = chunked.measure(width);
                    for chunk in chunked.chunks.as_deref().unwrap_or_default() {
                        assert!(!chunk.is_wrapped_at(width));
                    }
                    let rows = rows_and_maps(&mut chunked, width);
                    assert!(
                        estimate <= rows.len(),
                        "{kind:?} in {size}-line chunks at {width}: {estimate} > {}",
                        rows.len()
                    );
                    assert_eq!(
                        rows,
                        rows_and_maps(&mut whole, width),
                        "{kind:?} in {size}-line chunks at {width}"
                    );
                    assert_eq!(
                        chunked.measure(width),
                        rows.len(),
                        "a wrapped chunk counts its rows"
                    );
                }
            }
        }
        set_chunk_lines(None);
    }

    fn chunked_transcript(lines: usize, width: u16) -> Transcript {
        set_chunk_lines(Some(4));
        let mut t = Transcript::new();
        t.set_width(width);
        t.push_user(vec![Line::from("summarize the ledger")]);
        t.push_assistant(
            (0..lines)
                .map(|n| Line::from(format!("line {n:05} of the reply, long enough to wrap below eighty columns, and then some")))
                .collect(),
        );
        set_chunk_lines(None);
        t
    }

    fn source_line_at(t: &mut Transcript, row: usize) -> Option<usize> {
        let (block, map) = t.row(row)?;
        let text = t.row_text(block, map)?.to_string();
        let full = lines_to_plain(t.blocks[block].source_lines());
        (!text.is_empty()).then(|| full[..map.byte_start].matches('\n').count())
    }

    #[test]
    fn a_frame_over_a_long_block_wraps_the_chunks_in_view_and_a_resize_keeps_its_text() {
        let most = |width: u16| 20 + 2 * 4 * 80usize.div_ceil(usize::from(width));
        let mut t = chunked_transcript(2_000, 80);
        let wrapped = rows_wrapped();
        t.settle_view(20, 0);
        assert!(
            rows_wrapped() - wrapped <= most(80),
            "the first frame wrapped {} rows",
            rows_wrapped() - wrapped
        );
        t.scroll_up(1_500);
        t.settle_view(20, 0);
        let bottom = t.len() - t.offset();
        let shown = source_line_at(&mut t, bottom - 1).expect("the bottom row shows reply text");
        for width in [40, 120, 33, 80] {
            let anchor = t.anchor_at(t.offset());
            t.set_width(width);
            let from_bottom = t.resolve_anchor(anchor.expect("scrolled into history"));
            t.set_offset(from_bottom);
            let wrapped = rows_wrapped();
            t.settle_view(20, 0);
            let frame = rows_wrapped() - wrapped;
            assert!(
                frame <= most(width),
                "a resize to {width} columns wrapped {frame} rows"
            );
            let bottom = t.len() - t.offset();
            let now = source_line_at(&mut t, bottom - 1).expect("the bottom row shows reply text");
            assert!(
                now.abs_diff(shown) < 4,
                "at {width} columns the bottom row shows line {now}, not near {shown}"
            );
        }
    }

    #[test]
    fn painted_rows_keep_their_text_when_a_chunk_above_them_wraps() {
        let mut t = chunked_transcript(400, 50);
        t.scroll_up(300);
        t.settle_view(12, 0);
        let start = t.len() - t.offset() - 12;
        let area = Rect::new(0, 0, 50, 12);
        let mut rows = Vec::new();
        t.paint_rows(
            &mut Buffer::empty(area),
            area,
            start,
            start + 12,
            None,
            &mut rows,
        );
        let text_at = |t: &mut Transcript, row: usize| {
            let (block, map) = t.row(row)?;
            t.row_text(block, map).map(str::to_string)
        };
        let text_of = |t: &mut Transcript, at: Option<RowRef>| {
            let row = t.line_of(at?)?;
            text_at(t, row)
        };
        let painted: Vec<_> = (start..start + 12)
            .map(|row| text_at(&mut t, row))
            .collect();
        assert!(
            painted.iter().all(Option::is_some),
            "every painted row shows text: {painted:?}"
        );
        let named: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        assert_eq!(named, painted, "a painted row names the text it painted");
        let wrapped = rows_wrapped();
        t.scroll_up(40);
        assert!(
            rows_wrapped() > wrapped,
            "the scroll wrapped the chunks above the view"
        );
        let found: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        assert_eq!(found, painted);
    }

    #[test]
    fn estimates_never_exceed_the_wrap_and_are_exact_when_lines_fit() {
        for kind in [BlockKind::User, BlockKind::Assistant] {
            for width in 1..=90 {
                let mut block = Block::new(kind, awkward_lines());
                let estimate = block.measure(width);
                block.ensure_cache(width);
                let exact = block.wrapped_height();
                assert!(
                    estimate <= exact,
                    "{kind:?} at {width}: {estimate} > {exact}"
                );
                if block.raw_cells.widest as usize <= usize::from(content_width(kind, width)) {
                    assert_eq!(estimate, exact, "{kind:?} at {width}");
                }
            }
        }
        let mut block = Block::new(BlockKind::Assistant, awkward_lines());
        let estimate = block.measure(200);
        block.ensure_cache(200);
        assert_eq!(estimate, block.wrapped_height());
    }

    #[test]
    fn row_maps_slice_exactly_the_text_they_count() {
        for width in [9u16, 13, 24, 40, 200] {
            let mut t = Transcript::new();
            t.set_width(width);
            t.push_user(awkward_lines());
            t.push_assistant(awkward_lines());
            t.push_tool(
                vec![Line::from("✓ cat notes")],
                "first\n\tsecond 漢字\n".into(),
                false,
            );
            t.wrap_all();
            for block in &t.blocks {
                let selectable = lines_to_plain(block.source_lines());
                assert_eq!(
                    selectable.chars().count(),
                    block.selectable_chars,
                    "width {width}"
                );
                let chars: Vec<char> = selectable.chars().collect();
                for map in block.cache_maps.iter().flatten() {
                    let sliced = &selectable[map.byte_start..map.byte_end];
                    let counted: String = chars[map.start..map.end].iter().collect();
                    assert_eq!(sliced, counted, "width {width}");
                }
            }
        }
    }

    #[test]
    fn paint_rows_paints_what_the_cloned_lines_paint() {
        use ratatui::widgets::{Paragraph, Widget};
        let mut t = Transcript::new();
        t.set_width(30);
        t.push_user(awkward_lines());
        t.push_assistant(crate::ui::markdown::render(
            "A reply.\n\n```rust\nfn a() {}\n```",
        ));
        t.push_tool(
            vec![Line::from("✗ bash cargo test")],
            "error: one\nnote: two".into(),
            false,
        );
        t.push(vec![Line::from("a notice")]);
        let total = t.lines().len();
        for selected in [None, Some(1), Some(2)] {
            for (start, end) in [(0, total), (3, 17), (total - 4, total)] {
                let area = Rect::new(1, 2, 30, (end - start) as u16);
                let mut expected = Buffer::empty(Rect::new(0, 0, 32, area.bottom() + 1));
                let mut painted = expected.clone();
                let mut lines = Vec::new();
                t.fill_viewport(&mut lines, start, end, selected);
                Paragraph::new(lines).render(area, &mut expected);
                let mut rows = Vec::new();
                t.paint_rows(&mut painted, area, start, end, selected, &mut rows);
                assert_eq!(
                    painted, expected,
                    "rows {start}..{end}, selected {selected:?}"
                );
                let found: Vec<_> = rows
                    .iter()
                    .map(|at| at.and_then(|at| t.line_of(at)))
                    .collect();
                assert_eq!(found, (start..end).map(Some).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn painted_rows_keep_their_text_when_a_block_above_is_removed() {
        let mut t = Transcript::new();
        t.set_width(30);
        t.push_assistant(vec![Line::from("an earlier reply")]);
        t.push_user(vec![Line::from("a prompt a hook rejects")]);
        t.push(vec![Line::from("first hook notice")]);
        t.push(vec![Line::from("second hook notice")]);
        t.push(vec![Line::from("third hook notice")]);
        let total = t.lines().len();
        let area = Rect::new(0, 0, 30, total as u16);
        let mut rows = Vec::new();
        t.paint_rows(&mut Buffer::empty(area), area, 0, total, None, &mut rows);
        let text_of = |t: &mut Transcript, at: Option<RowRef>| {
            let line = at.and_then(|at| t.line_of(at))?;
            t.line_at(line)
                .map(|line| lines_to_plain(std::slice::from_ref(line)))
        };
        let painted: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        let prompt = t.index.start(1)..t.index.start(2);
        assert!(t.pop_last_user());
        let found: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        let expected: Vec<_> = painted
            .into_iter()
            .enumerate()
            .map(|(row, text)| text.filter(|_| !prompt.contains(&row)))
            .collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn transcript_rewraps_on_width_change() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push(vec![Line::from("abcdefghijklmnopqrst")]);
        let wide = t.len();
        t.set_width(10);
        assert!(t.len() >= wide);
    }

    #[test]
    fn turn_jumps_and_the_sticky_prompt_find_the_nearest_prompt() {
        let mut t = Transcript::new();
        t.set_width(40);
        let kinds = [0, 1, 0, 0, 1, 0, 1, 1, 0, 0];
        for (i, &user) in kinds.iter().enumerate() {
            let text = format!("block {i}, which wraps onto a second row at forty columns");
            if user == 1 {
                t.push_user(vec![Line::from(text)]);
            } else {
                t.push_assistant(vec![Line::from(text)]);
            }
        }
        t.wrap_all();
        let starts: Vec<usize> = (0..t.blocks.len())
            .map(|i| t.blocks[..i].iter().map(|b| b.height).sum())
            .collect();
        let total = t.len();
        let jump = |t: &mut Transcript, next: bool| {
            if next {
                t.select_next_user()
            } else {
                t.select_prev_user()
            }
            let i = t.selected().unwrap();
            assert_eq!(
                t.offset(),
                total - starts[i] - t.blocks[i].height,
                "the jump to block {i} left the view"
            );
            i
        };
        let forward: Vec<usize> = (0..5).map(|_| jump(&mut t, true)).collect();
        assert_eq!(forward, [1, 4, 6, 7, 7]);
        let back: Vec<usize> = (0..5).map(|_| jump(&mut t, false)).collect();
        assert_eq!(back, [6, 4, 1, 1, 1]);
        t.selected = Some(5);
        t.select_prev_user();
        assert_eq!(t.selected(), Some(4), "from a reply, the prompt above it");
        t.selected = Some(5);
        t.select_next_user();
        assert_eq!(t.selected(), Some(6), "from a reply, the prompt below it");
        t.selected = None;
        t.select_prev_user();
        assert_eq!(
            t.selected(),
            Some(7),
            "with nothing selected, the last prompt"
        );

        for top in 0..total + 3 {
            let block = if top < total {
                starts.iter().rposition(|&start| start <= top).unwrap()
            } else {
                0
            };
            let walked = (0..=block)
                .rev()
                .find(|&i| t.blocks[i].kind == BlockKind::User && starts[i] < top);
            let walked = walked.filter(|_| top > 0);
            assert_eq!(t.has_sticky_user(top), walked.is_some(), "top row {top}");
            let shown = t
                .sticky_user_line(top)
                .map(|line| line.spans[0].content.to_string());
            let expected = walked.map(|i| t.blocks[i].raw[0].spans[0].content.to_string());
            assert_eq!(shown, expected, "top row {top}");
        }
    }

    #[test]
    fn a_resize_anchor_needs_history_above_the_edge() {
        let mut t = Transcript::new();
        t.set_width(40);
        assert!(t.anchor_at(5).is_none(), "an empty history anchored a row");
        t.push_assistant(vec![Line::from("one")]);
        assert!(t.anchor_at(0).is_none(), "the bottom edge anchored a row");
        assert!(t.anchor_at(1).is_some());
    }

    #[test]
    fn a_scroll_before_any_frame_wraps_nothing() {
        let mut t = Transcript::new();
        t.set_width(40);
        for i in 0..6 {
            t.push_assistant(vec![Line::from(format!(
                "reply {i}, long enough to wrap onto a second row"
            ))]);
        }
        t.scroll_up(3);
        t.scroll_down(1);
        assert!(
            t.blocks.iter().all(|block| block.cache.is_empty()),
            "a scroll with no view wrapped a block"
        );
        assert_eq!(t.offset(), 2);
    }

    #[test]
    fn nothing_wraps_before_a_frame_gives_the_transcript_a_width() {
        let mut t = Transcript::new();
        t.eager = true;
        t.push_assistant(vec![Line::from(
            "a reply long enough to wrap at any narrow width",
        )]);
        t.push_tool(
            vec![Line::from("✓ bash")],
            "line one\nline two".into(),
            true,
        );
        assert!(t.toggle_fold_at(1));
        assert!(
            t.blocks.iter().all(|block| block.cache.is_empty()),
            "a block wrapped with no width"
        );
        assert_eq!(t.wrapped_rows, 0);
    }

    #[test]
    fn wraps_past_the_budget_drop_oldest_first_but_never_in_view() {
        let mut t = Transcript::new();
        t.wrap_budget = Some(10);
        t.set_width(40);
        for i in 0..20 {
            t.push_assistant(vec![Line::from(format!("reply {i}"))]);
        }
        let show = |t: &mut Transcript, first_block: usize| {
            t.set_offset(40 - 2 * first_block - 4);
            t.settle_view(4, 0);
            (0..20)
                .filter(|&bi| t.blocks[bi].is_wrapped_at(40))
                .collect::<Vec<_>>()
        };
        assert_eq!(show(&mut t, 0), [0, 1]);
        assert_eq!(show(&mut t, 2), [0, 1, 2, 3]);
        assert_eq!(
            show(&mut t, 3),
            [0, 1, 2, 3, 4],
            "ten rows of wraps, the budget, drop none"
        );
        assert_eq!(
            show(&mut t, 4),
            [1, 2, 3, 4, 5],
            "twelve drop the oldest, and only it"
        );
        assert_eq!(
            show(&mut t, 0),
            [0, 1, 3, 4, 5],
            "block 1 in view stays; block 2 goes"
        );
        assert_eq!(t.dropped_wraps, 2);
        assert_eq!(t.wrapped_rows, 10);
    }

    #[test]
    fn paging_through_history_holds_wraps_to_their_budget() {
        const BUDGET: usize = 120;
        const ROWS: usize = 30;
        let push = |t: &mut Transcript| {
            for i in 0..400 {
                let reply = format!("reply{i:<16} {} {}", "b".repeat(21), "c".repeat(21));
                t.push_assistant(vec![Line::from(reply)]);
                t.push_user(vec![Line::from(format!("prompt {i}"))]);
            }
        };
        let mut t = Transcript::new();
        t.wrap_budget = Some(BUDGET);
        t.set_width(40);
        push(&mut t);
        let mut eager = Transcript::new();
        eager.eager = true;
        eager.set_width(40);
        push(&mut eager);
        t.settle_view(ROWS, 0);
        t.set_offset(t.len() - ROWS);
        loop {
            t.settle_view(ROWS, 0);
            let (first, last) = t.window(0, 0).unwrap();
            assert!(
                t.blocks[first..=last].iter().all(|b| b.is_wrapped_at(40)),
                "a block in view lost its wrap"
            );
            let in_view: usize = t.blocks[first..=last].iter().map(|b| b.height).sum();
            let held: usize = t.blocks.iter().map(|b| b.cache.len()).sum();
            assert!(
                held <= BUDGET + in_view,
                "{held} rows of wraps held at offset {}, budget {BUDGET}",
                t.offset()
            );
            if t.offset() == 0 {
                break;
            }
            t.scroll_down(ROWS);
        }
        assert!(
            t.wrapped_rows <= BUDGET,
            "{} rows of wraps counted, budget {BUDGET}",
            t.wrapped_rows
        );
        assert!(
            t.len() > t.blocks.len() * 5 / 2,
            "the replies did not wrap past their estimates"
        );
        assert_eq!(
            t.len(),
            eager.len(),
            "a dropped wrap took its exact height with it"
        );
    }

    #[test]
    fn wraps_taken_again_in_place_count_only_the_rows_held() {
        let history = || {
            let mut t = Transcript::new();
            t.wrap_budget = Some(50);
            t.set_width(40);
            for i in 0..200 {
                t.push_assistant(vec![Line::from(format!(
                    "reply {i}, long enough to wrap onto a second row at forty columns"
                ))]);
            }
            t.push_user(vec![Line::from("a prompt a hook blocks")]);
            let output: String = (1..=30).map(|n| format!("line {n}\n")).collect();
            t.push_tool(vec![Line::from("✓ bash cargo test")], output, true);
            t.settle_view(40, 0);
            t
        };
        let exact = |t: &Transcript, when: &str| {
            let held: usize = t.blocks.iter().map(|b| b.cache.len()).sum();
            let holding = t.blocks.iter().filter(|b| !b.cache.is_empty()).count();
            assert_eq!(
                t.wrapped_rows, held,
                "rows counted against the rows held {when}"
            );
            assert_eq!(
                t.wraps.len(),
                holding,
                "entries against the blocks holding a wrap {when}"
            );
        };
        let mut t = history();
        let card = t.blocks.len() - 1;
        exact(&t, "at the first frame");
        for k in 0..100 {
            t.set_width(if k % 2 == 0 { 41 } else { 40 });
            t.settle_view(40, 0);
            exact(&t, &format!("after resize {k}"));
            assert!(t.toggle_fold_at(card));
            t.settle_view(40, 0);
            exact(&t, &format!("after fold toggle {k}"));
        }
        assert!(t.dropped_wraps > 0, "the budget never dropped a wrap");
        let scroll = |t: &mut Transcript| {
            let before = block_wraps();
            for _ in 0..10 {
                t.scroll_up(2);
                t.settle_view(40, 0);
                t.scroll_down(2);
                t.settle_view(40, 0);
            }
            block_wraps() - before
        };
        assert_eq!(
            scroll(&mut t),
            scroll(&mut history()),
            "the resizes and toggles cost the scroll its wraps"
        );
        assert!(t.pop_last_user());
        exact(&t, "after the prompt is removed");
    }

    #[test]
    #[ignore]
    fn measure_transcript_resize_cost() {
        use std::time::Instant;

        let mut transcript = Transcript::new();
        transcript.set_width(100);
        for turn in 0..2_500 {
            transcript.push_user(vec![Line::from(format!(
                "request {turn}: inspect the rendering path and preserve exact terminal behavior"
            ))]);
            transcript.push_assistant(vec![
                Line::from("The implementation keeps completed history in stable block caches."),
                Line::from(
                    "Resize changes wrapping width while preserving the styled source spans.",
                ),
                Line::from(
                    "Normal streaming and typing should never rebuild this finished prefix.",
                ),
            ]);
        }
        let source_lines = 10_000usize;

        for width in [72, 120, 88, 100] {
            let started = Instant::now();
            transcript.set_width(width);
            transcript.settle_view(40, 0);
            std::hint::black_box(transcript.len());
            eprintln!(
                "MEASURE transcript_resize source_lines={source_lines} width={width} elapsed_ms={:.3}",
                started.elapsed().as_secs_f64() * 1e3
            );
        }
    }

    #[test]
    fn scrolled_view_stays_anchored_when_new_blocks_arrive() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push(vec![Line::from("one")]);
        t.scroll_up(2);
        assert_eq!(t.offset(), 2);
        t.push(vec![Line::from("two")]);
        assert!(t.offset() >= 2);
        t.follow();
        assert_eq!(t.offset(), 0);
    }

    #[test]
    fn pop_last_user_removes_optimistic_bubble() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("first")]);
        t.push_assistant(vec![Line::from("reply")]);
        t.push_user(vec![Line::from("blocked later")]);
        assert!(t.pop_last_user());
        assert_eq!(t.blocks.len(), 2);
        assert_eq!(t.blocks[0].kind, BlockKind::User);
        assert_eq!(t.blocks[1].kind, BlockKind::Assistant);
        assert!(t.pop_last_user());
        assert_eq!(t.blocks.len(), 1);
        assert_eq!(t.blocks[0].kind, BlockKind::Assistant);
        assert!(!t.pop_last_user());
    }

    #[test]
    fn tool_block_folds_by_default() {
        let mut t = Transcript::new();
        t.set_width(80);
        let compact = vec![Line::from("✓ read_file foo"), Line::from("  preview")];
        t.push_tool(compact, "line1\nline2\nline3\nline4".into(), true);
        assert_eq!(t.block_count(), 1);
        let folded = t.len();
        t.selected = Some(0);
        assert!(t.toggle_fold_selected());
        let expanded = t.len();
        assert!(expanded >= folded);
        assert!(t.toggle_fold_selected());
    }

    #[test]
    fn export_covers_the_full_output_regardless_of_fold_and_screen_caps() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("please run it")]);
        t.push_assistant(vec![Line::from("running now")]);
        let output: String = (1..=100).map(|i| format!("out {i}\n")).collect();
        t.push_tool(vec![Line::from("✓ bash cargo test")], output, true);
        t.push(vec![Line::from("a system note")]);

        let exported = t.export_text();
        assert!(exported.starts_with("# openmax transcript\n"));
        assert!(exported.contains("## user\n\nplease run it\n"));
        assert!(exported.contains("## assistant\n\nrunning now\n"));
        assert!(exported.contains("✓ bash cargo test\n"));
        assert!(
            exported.contains("    out 100\n"),
            "the file carries output past the 80-line screen cap"
        );
        assert!(exported.contains("> a system note\n"));

        t.selected = Some(2);
        assert!(t.toggle_fold_selected());
        assert_eq!(t.export_text(), exported);
    }

    #[test]
    fn an_open_tool_card_shows_80_output_lines_and_counts_the_rest() {
        for (lines, tail) in [
            (80, "  line 80"),
            (81, "  … 1 more lines"),
            (95, "  … 15 more lines"),
        ] {
            let output: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
            let mut t = Transcript::new();
            t.set_width(80);
            t.push_tool(vec![Line::from("✗ bash cargo test")], output, false);
            let shown = text(&t.lines());
            assert_eq!(
                shown.len(),
                1 + 80 + usize::from(lines > 80) + 1,
                "{lines} lines of output"
            );
            assert_eq!(shown[shown.len() - 2], tail, "{lines} lines of output");
        }
    }

    #[test]
    fn failed_tools_arrive_unfolded_and_fold_back_by_hand() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_tool(
            vec![Line::from("✗ bash boom"), Line::from("  error: exploded")],
            "error: exploded\nbecause of a missing file\nat step three".into(),
            false,
        );
        assert!(
            !t.blocks[0].folded,
            "a failure opens on its output; the reason must not cost a keystroke"
        );
        let open = t.len();
        t.selected = Some(0);
        assert!(t.toggle_fold_selected());
        assert!(t.blocks[0].folded, "the user can still fold a failure away");
        assert!(t.len() < open);
    }

    #[test]
    fn filter_matches_empty_query_matches_all() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("a")]);
        t.push_assistant(vec![Line::from("b")]);
        t.push(vec![Line::from("c")]);
        assert_eq!(t.filter_matches(""), vec![0, 1, 2]);
    }

    #[test]
    fn filter_matches_case_insensitive_substring() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push(vec![Line::from("Error: file not found")]);
        t.push(vec![Line::from("ok done")]);
        t.push(vec![Line::from("ERROR in path /tmp/foo")]);
        t.push(vec![Line::from("nothing here")]);
        assert_eq!(t.filter_matches("error"), vec![0, 2]);
        assert_eq!(t.filter_matches("PATH"), vec![2]);
        assert_eq!(t.filter_matches("zzz"), Vec::<usize>::new());
    }

    #[test]
    fn find_covers_tool_full_output_beyond_the_folded_view() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("you: check logs")]);
        t.push_assistant(vec![Line::from("assistant: looking")]);
        t.push_tool(
            vec![Line::from("✓ read_file app.rs")],
            "secret_token_xyz\nline2".into(),
            true,
        );
        assert_eq!(t.filter_matches("check logs"), vec![0]);
        assert_eq!(t.filter_matches("looking"), vec![1]);
        assert_eq!(t.filter_matches("read_file"), vec![2]);
        assert_eq!(t.filter_matches("secret_token"), vec![2]);
    }

    #[test]
    fn find_matches_what_lowercasing_each_block_matches() {
        let texts = [
            "Check the LEDGER totals",
            "temperature 300 \u{212A} and kelvin",
            "\u{130}stanbul and istanbul",
            "ΟΔΟΣ and ΣΟΦΙΑ, Σ alone",
            "ABΣ CDΣE Σ\u{212A}",
            "Straße STRASSE ǅemal",
            "plain ascii only",
            "",
        ];
        let mut t = Transcript::new();
        t.set_width(80);
        for text in texts {
            t.push_assistant(vec![Line::from(text.to_string())]);
        }
        t.push_tool(
            vec![Line::from("✓ bash")],
            "\x1b[31mred\x1b[0m K\u{212A}\nnext Line".into(),
            true,
        );
        t.push_tool(Vec::new(), "only output, no header".into(), false);
        let reference = |query: &str| -> Vec<usize> {
            let q = query.to_lowercase();
            let mut text = String::new();
            (0..t.blocks.len())
                .filter(|&i| {
                    t.blocks[i].search_text_into(&mut text);
                    text.to_lowercase().contains(&q)
                })
                .collect()
        };
        for query in [
            "k",
            "K",
            "kk",
            "kelvin",
            "300 k",
            "i",
            "is",
            "İs",
            "i\u{307}",
            "\u{307}s",
            "σ",
            "ς",
            "οδος",
            "οδοσ",
            "σοφια",
            "Σ ",
            "ς,",
            "bς",
            "bσ",
            "dσe",
            "dςe",
            "σk",
            "ςk",
            "ss",
            "strasse",
            "ß",
            "ǆ",
            "Ǆemal",
            "ledger",
            "LEDGER",
            "red",
            "[31m",
            "k\nnext",
            "header\nonly",
            "output, no",
            "zzz",
            " ",
            "\n",
        ] {
            assert_eq!(t.filter_matches(query), reference(query), "query {query:?}");
        }
    }

    #[test]
    fn lowercasing_ascii_by_the_word_matches_the_standard_library() {
        let mut sample: String = (0u8..128).map(char::from).collect();
        sample.push_str("ÀÉÎõÜ ΣΑΣ İ \u{212A} 漢字 🦀 ZAza@[`{");
        for skew in 0..16 {
            let text = format!("{}{sample}{sample}", "Q".repeat(skew));
            let mut words = text.clone();
            lowercase_ascii(&mut words);
            assert_eq!(words, text.to_ascii_lowercase(), "skew {skew}");
        }
    }

    #[test]
    fn lowercasing_turns_only_two_characters_into_ascii_and_keeps_whitespace() {
        let mut into_ascii = Vec::new();
        for ch in (0..=u32::from(char::MAX)).filter_map(char::from_u32) {
            let lowered = ch.to_lowercase();
            let into = !ch.is_ascii() && lowered.clone().any(|c| c.is_ascii());
            if into {
                into_ascii.push(ch);
            }
            assert_eq!(lowers_into_ascii(ch), into, "{ch:?}");
            assert_eq!(
                ch.is_whitespace(),
                lowered.clone().all(char::is_whitespace),
                "{ch:?}"
            );
        }
        assert_eq!(into_ascii, ['\u{130}', '\u{212A}']);
    }

    #[test]
    #[ignore]
    fn measure_find_filter_cost() {
        use std::time::Instant;
        let mut t = Transcript::new();
        t.set_width(120);
        let output = "a log line about work being done in the harness\n".repeat(40);
        for i in 0..500 {
            t.push_user(vec![Line::from(format!("user turn {i}: check the ledger"))]);
            t.push_assistant(vec![Line::from(format!("assistant reply {i} with prose"))]);
            t.push_tool(vec![Line::from("✓ bash")], output.clone(), true);
        }

        let n = 200;
        let t0 = Instant::now();
        for _ in 0..n {
            std::hint::black_box(t.filter_matches("ledger"));
        }
        let find_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

        let t0 = Instant::now();
        for _ in 0..n {
            let texts: Vec<String> = t
                .blocks
                .iter()
                .map(|b| match &b.full_output {
                    Some(out) => {
                        let header = b
                            .compact
                            .as_ref()
                            .map(|c| lines_to_plain(c))
                            .unwrap_or_default();
                        if header.is_empty() {
                            out.clone()
                        } else {
                            format!("{header}\n{out}")
                        }
                    }
                    None => lines_to_plain(&b.raw),
                })
                .collect();
            let q = "ledger";
            std::hint::black_box(
                texts
                    .iter()
                    .enumerate()
                    .filter(|(_, text)| text.to_lowercase().contains(q))
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>(),
            );
        }
        let rebuilt_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;
        println!(
            "1500 blocks (~1 MB): find {find_ms:.3} ms per keystroke, a new lowercase string per block {rebuilt_ms:.3} ms"
        );
    }

    #[test]
    #[ignore]
    fn measure_find_keystroke_cost_at_scale() {
        use std::time::Instant;
        let output = "a log line about work being done in the harness\n".repeat(40);
        for turns in [500usize, 3_400] {
            let mut t = Transcript::new();
            t.set_width(120);
            for i in 0..turns {
                t.push_user(vec![Line::from(format!("user turn {i}: check the ledger"))]);
                t.push_assistant(vec![Line::from(format!(
                    "assistant reply {i}: prose that mentions the harness and its ledger work"
                ))]);
                t.push_tool(vec![Line::from("✓ bash")], output.clone(), true);
            }
            let mut text = String::new();
            let bytes: usize = t
                .blocks
                .iter()
                .map(|b| {
                    b.search_text_into(&mut text);
                    text.len()
                })
                .sum();

            let n = 50;
            let t0 = Instant::now();
            for _ in 0..n {
                let matches = std::hint::black_box(t.filter_matches("ledger"));
                for &bi in matches.iter().take(6) {
                    std::hint::black_box(t.block_preview(bi, "ledger"));
                }
            }
            let hit_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            let t0 = Instant::now();
            for _ in 0..n {
                std::hint::black_box(t.filter_matches("zzzq"));
            }
            let miss_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            let t0 = Instant::now();
            for _ in 0..n {
                std::hint::black_box(t.filter_matches("lédger"));
            }
            let wide_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            println!(
                "MEASURE find keystroke {} blocks / {:.1} MB searched: hit+previews {hit_ms:.3} ms, miss {miss_ms:.3} ms, non-ASCII miss {wide_ms:.3} ms",
                turns * 3,
                bytes as f64 / 1e6,
            );
        }
    }

    #[test]
    fn preview_matches_the_uncached_reference() {
        fn reference(t: &TestBlockText, query: &str) -> String {
            let text = &t.0;
            let q = query.trim();
            if !q.is_empty() {
                let q_low = q.to_lowercase();
                if let Some(line) = text.lines().find(|l| l.to_lowercase().contains(&q_low)) {
                    return line.trim().to_string();
                }
            }
            text.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string()
        }
        struct TestBlockText(String);

        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("İstanbul Σ ΟΔΟΣ mixed")]);
        t.push_assistant(vec![
            Line::from("first"),
            Line::from(""),
            Line::from("  Second Line  "),
        ]);
        t.push_tool(
            vec![Line::from("✓ read_file notes.md")],
            "Header MATCH here\n\n漢字テスト row\ntail line".into(),
            true,
        );
        let texts = [
            TestBlockText("İstanbul Σ ΟΔΟΣ mixed".into()),
            TestBlockText("first\n\n  Second Line  ".into()),
            TestBlockText(
                "✓ read_file notes.md\nHeader MATCH here\n\n漢字テスト row\ntail line".into(),
            ),
        ];
        for (bi, text) in texts.iter().enumerate() {
            for query in [
                "",
                "istanbul",
                "σ",
                "second",
                "match",
                "漢字",
                "tail",
                "zzz",
                "  match  ",
            ] {
                assert_eq!(
                    t.block_preview(bi, query).unwrap(),
                    reference(text, query),
                    "diverged on block {bi}, query {query:?}"
                );
            }
        }
    }

    #[test]
    fn select_block_sets_selection() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("one")]);
        t.push_assistant(vec![Line::from("two")]);
        t.select_block(1);
        assert_eq!(t.selected(), Some(1));
        t.select_block(99);
        assert_eq!(t.selected(), Some(1));
    }

    #[test]
    fn append_matches_rebuild_oracle() {
        const W: u16 = 40;
        let mut incremental = Transcript::new();
        incremental.set_width(W);

        let kind_pushes: Vec<(BlockKind, Vec<Line<'static>>)> = vec![
            (
                BlockKind::User,
                vec![Line::from("hello from the user side")],
            ),
            (
                BlockKind::Assistant,
                vec![Line::from(
                    "a longer assistant reply that will wrap at this width",
                )],
            ),
            (BlockKind::System, vec![Line::from("notice")]),
            (
                BlockKind::User,
                vec![Line::from("second question with more words than fit")],
            ),
            (BlockKind::Assistant, vec![Line::from("short ok")]),
        ];

        for (i, (kind, lines)) in kind_pushes.iter().enumerate() {
            incremental.push_kind(*kind, lines.clone());

            let mut oracle = Transcript::new();
            for (kind, lines) in kind_pushes.iter().take(i + 1) {
                oracle.push_kind(*kind, lines.clone());
            }
            oracle.set_width(W);

            assert_eq!(
                text(&incremental.lines()),
                text(&oracle.lines()),
                "mismatch after {} kind blocks",
                i + 1
            );
        }

        let tool_compact = vec![Line::from("✓ tool"), Line::from("  preview line")];
        let tool_out = "out1\nout2\nout3".to_string();
        incremental.push_tool(tool_compact.clone(), tool_out.clone(), true);

        let mut oracle = Transcript::new();
        for (kind, lines) in &kind_pushes {
            oracle.push_kind(*kind, lines.clone());
        }
        oracle.push_tool(tool_compact, tool_out, true);
        oracle.set_width(W);

        assert_eq!(text(&incremental.lines()), text(&oracle.lines()));
    }

    #[test]
    fn sticky_user_line_stable_after_many_appends() {
        let mut t = Transcript::new();
        t.set_width(80);
        for i in 0..25 {
            t.push_user(vec![Line::from(format!("user turn {i}"))]);
            t.push_assistant(vec![Line::from(format!("assistant reply {i}"))]);
        }
        let total = t.len();
        assert!(total > 10);
        let view_start = total / 3;
        assert!(t.has_sticky_user(view_start));
        let sticky = t
            .sticky_user_line(view_start)
            .cloned()
            .expect("sticky above mid viewport");
        let plain: String = sticky.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            plain.starts_with("user turn "),
            "sticky should be a user line, got {plain:?}"
        );

        t.scroll_up(4);
        for i in 25..40 {
            t.push_user(vec![Line::from(format!("user turn {i}"))]);
            t.push_assistant(vec![Line::from(format!("assistant reply {i}"))]);
        }
        assert!(t.has_sticky_user(view_start));
        let sticky2 = t
            .sticky_user_line(view_start)
            .cloned()
            .expect("sticky after appends");
        assert_eq!(text(&[sticky]), text(&[sticky2]));
        let bi_at = t.locate(view_start).unwrap().0;
        assert!(bi_at < t.block_count());
        assert!(t.line_at(view_start).is_some());
        let n = t.len();
        assert!(t.line_at(n).is_none());
    }

    #[test]
    fn selection_index_stable_after_many_appends() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("select me")]);
        t.push_assistant(vec![Line::from("first answer")]);
        t.selected = Some(0);
        assert_eq!(t.selected(), Some(0));
        assert!(t.is_selected_block_for_line(0));

        for i in 0..30 {
            t.push_user(vec![Line::from(format!("u{i}"))]);
            t.push_assistant(vec![Line::from(format!("a{i}"))]);
        }
        assert_eq!(t.selected(), Some(0));
        assert!(t.is_selected_block_for_line(0));
        let last = t.len() - 1;
        assert!(!t.is_selected_block_for_line(last));
        assert_eq!(t.locate(last).unwrap().0, t.block_count() - 1);
    }

    #[test]
    fn fill_viewport_clones_range_and_styles_block_selection() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_user(vec![Line::from("hello")]);
        t.push_assistant(vec![Line::from("world")]);
        let n = t.len();
        assert!(n >= 2);

        let mut out = Vec::new();
        t.fill_viewport(&mut out, 0, n, None);
        assert_eq!(out.len(), n);
        assert_eq!(text(&out), text(&t.lines()));

        t.selected = Some(0);
        let mut marked = Vec::new();
        t.fill_viewport(&mut marked, 0, n, Some(0));
        for (idx, line) in marked.iter().enumerate() {
            let selected_surface = line.style.bg == Some(theme::BORDER);
            assert_eq!(selected_surface, t.is_selected_block_for_line(idx));
            assert_eq!(selected_surface, t.locate(idx).unwrap().0 == 0);
        }
    }

    #[test]
    fn user_prompt_and_assistant_prose_have_distinct_structure() {
        let mut t = Transcript::new();
        t.set_width(24);
        t.push_user(vec![Line::from("hello")]);
        t.push_assistant(vec![Line::from("world")]);
        let rendered = text(&t.lines());
        assert!(rendered[0].starts_with("❯ hello"));
        assert!(rendered[2].starts_with("world"));
        assert!(!rendered[2].starts_with('│'));
        let gutter = &t.lines()[0].spans[0];
        assert_eq!(gutter.content, "❯ ");
        assert!(gutter.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn mouse_selection_uses_character_offsets_for_unicode() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("héllo world")]);
        assert!(t.begin_text_selection_at(0, 2));
        assert!(t.update_text_selection_at(0, 6));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("héllo"));
        assert_eq!(t.selection_columns(0), Some((2, 7)));
    }

    #[test]
    fn unread_counts_blocks_while_scrolled_and_clears_at_the_bottom() {
        let mut t = Transcript::new();
        t.set_width(40);
        for i in 0..10 {
            t.push(vec![Line::from(format!("history {i}"))]);
        }
        assert_eq!(t.unread(), 0, "at the bottom nothing is unread");

        t.scroll_up(5);
        t.push(vec![Line::from("first arrival")]);
        t.push_tool(vec![Line::from("⚙ tool")], "output".into(), true);
        assert_eq!(t.unread(), 2, "blocks landing below a scrolled view count");

        let offset = t.offset();
        assert!(offset > 5, "arrivals below push the offset out");
        t.scroll_down(offset);
        assert_eq!(t.offset(), 0);
        assert_eq!(t.unread(), 0, "reaching the bottom clears the count");

        t.scroll_up(3);
        assert_eq!(t.unread(), 0);
        t.push(vec![Line::from("second arrival")]);
        assert_eq!(t.unread(), 1);

        t.follow();
        assert_eq!(t.unread(), 0, "the re-arm clears the count");
    }

    #[test]
    fn text_selection_survives_rewrap_and_crosses_blocks() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("alpha beta")]);
        t.push_assistant(vec![Line::from("gamma delta")]);
        assert!(t.begin_text_selection_at(0, 8));
        assert!(t.update_text_selection_at(2, 4));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("beta\n\ngamma"));
        t.set_width(10);
        assert_eq!(t.selected_text().as_deref(), Some("beta\n\ngamma"));
        assert!(t.has_text_selection());
    }

    #[test]
    fn reverse_drag_normalizes_text_and_block_removal_clears_range() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("alpha")]);
        t.push_assistant(vec![Line::from("beta")]);
        t.push_user(vec![Line::from("gamma")]);
        t.push_assistant(vec![Line::from("delta")]);
        assert!(t.begin_text_selection_at(6, 7));
        assert!(t.update_text_selection_at(0, 2));
        t.finish_text_selection();
        assert_eq!(
            t.selected_text().as_deref(),
            Some("alpha\n\nbeta\n\ngamma\n\ndelta")
        );
        assert!(t.pop_last_user());
        assert!(!t.has_text_selection());
    }

    #[test]
    fn a_plain_press_highlights_and_copies_nothing() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_assistant(vec![Line::from("alpha beta")]);
        assert!(t.begin_text_selection_at(0, 3));
        assert_eq!(t.selection_columns(0), None);
        assert_eq!(t.selected_text(), None);
        assert!(t.update_text_selection_at(0, 6));
        assert_eq!(t.selected_text().as_deref(), Some("ha b"));
    }

    #[test]
    fn a_removal_above_a_word_gesture_moves_the_range_it_extends_from() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("alpha")]);
        t.push_assistant(vec![Line::from("beta")]);
        t.push_user(vec![Line::from("gamma")]);
        t.push_assistant(vec![Line::from("delta epsilon")]);
        let row_of = |t: &mut Transcript, block: usize| {
            (0..t.len())
                .find(|&row| t.row(row).is_some_and(|(at, _)| at == block))
                .unwrap()
        };
        let delta = row_of(&mut t, 3);
        assert!(t.select_word_at(delta, 2));
        assert!(t.pop_last_user());
        let delta = row_of(&mut t, 2);
        assert!(t.update_text_selection_at(delta, 4));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("delta"));
    }

    #[test]
    fn folding_a_selected_tool_clears_text_selection() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_tool(
            vec![Line::from("✓ Read file")],
            "line one\nline two".into(),
            true,
        );
        assert!(t.begin_text_selection_at(0, 2));
        assert!(t.update_text_selection_at(0, 5));
        t.finish_text_selection();
        assert!(t.has_text_selection());
        t.selected = Some(0);
        assert!(t.toggle_fold_selected());
        assert!(!t.has_text_selection());
    }

    #[test]
    fn latest_assistant_text_ignores_newer_system_and_tool_blocks() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("first")]);
        t.push_assistant(vec![Line::from("latest"), Line::from("response")]);
        t.push_tool(vec![Line::from("✓ Shell")], "done".into(), true);
        t.push(vec![Line::from("notice")]);
        assert_eq!(t.last_assistant_text().as_deref(), Some("latest\nresponse"));
    }

    #[test]
    fn fold_toggle_reads_untouched_blocks_from_their_own_cache() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_assistant(vec![Line::from(String::from(
            "stable prose that stays where it was put",
        ))]);
        t.push_tool(
            vec![Line::from("✓ bash")],
            "line one\nline two".into(),
            true,
        );
        t.wrap_all();
        let cached = t.blocks[0].cache[0].spans[0].content.as_ptr();
        assert_eq!(
            t.line_at(0).unwrap().spans[0].content.as_ptr(),
            cached,
            "the transcript keeps a second cloned copy of every wrapped line"
        );
        assert!(t.expand_last_tool());
        assert_eq!(
            t.line_at(0).unwrap().spans[0].content.as_ptr(),
            cached,
            "a fold toggle re-cloned an untouched block's lines"
        );
    }

    #[test]
    #[ignore]
    fn measure_fold_resize_append_cost() {
        use std::time::Instant;
        let output = "a log line about work being done in the harness\n".repeat(40);
        for turns in [500usize, 2_000] {
            let mut t = Transcript::new();
            t.set_width(120);
            for i in 0..turns {
                t.push_user(vec![Line::from(format!("user turn {i}: check the ledger"))]);
                t.push_assistant(vec![Line::from(format!(
                    "assistant reply {i}: a longer sentence of prose that wraps once or twice at a hundred and twenty columns to look like a real reply"
                ))]);
                t.push_tool(vec![Line::from("✓ bash")], output.clone(), true);
            }
            t.wrap_all();
            let lines = t.len();

            let n = 40;
            let t0 = Instant::now();
            for _ in 0..n {
                assert!(t.expand_last_tool());
            }
            let fold_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            let t0 = Instant::now();
            for w in [110u16, 120, 110, 120] {
                t.set_width(w);
                t.settle_view(40, 0);
            }
            let resize_ms = t0.elapsed().as_secs_f64() * 1e3 / 4.0;

            let t0 = Instant::now();
            for i in 0..200 {
                t.push_assistant(vec![Line::from(format!("tail reply {i}"))]);
            }
            let append_us = t0.elapsed().as_secs_f64() * 1e6 / 200.0;

            println!(
                "MEASURE {} blocks / {lines} wrapped lines: fold_toggle {fold_ms:.3} ms, resize {resize_ms:.3} ms, append {append_us:.1} us",
                turns * 3,
            );
        }
    }
}
