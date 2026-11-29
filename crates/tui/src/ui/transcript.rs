//! Block-oriented conversation scrollback.
//!
//! Finished turns are typed blocks (user, assistant, tool, system) with
//! per-block wrap caches. Tools fold by default; selection and sticky user
//! headers support dual-focus navigation. Scroll offset is in wrapped lines
//! from the bottom; 0 follows the latest output.
//!
//! Blocks wrap lazily. A width change, a first paint, or a replay sizes
//! every block from its source lines' measured widths (an estimate that is
//! exact unless a line wraps, and never more than the wrap produces) and
//! wraps only the blocks the viewport shows; the rest are wrapped when they
//! scroll into view. Wrapping the whole history on each of those made them
//! linear in the session's length. Past a budget of wrapped rows, the
//! blocks wrapped longest ago drop their wraps again, so a frame's work and
//! the memory beyond the history's own lines stay the same at any length.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::Terminal;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;
use crate::ui::markdown::{table_cells, table_role, TableRole, TABLE_MAX_CELLS};
use crate::ui::text::{cell_width, paint_line, push_stripped, strip_escapes, Selection, WideBreak, TAB_WIDTH};

/// Frames go through one large buffer per flush: bare `Stdout` is
/// line-buffered at 1 KiB, which turns a busy streaming frame into dozens of
/// write(2) calls. `FrameWriter` also keeps a mid-panic partial frame from
/// flushing over the restored shell. `ShadowBackend` moves rows with the
/// terminal's own scroll where a frame shifts them.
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
    /// Push order, never reused, so ids rise along `Transcript::blocks`.
    /// Names the block for rows painted before a removal shifted its index.
    id: u64,
    /// Full content when expanded (or the only content when not foldable).
    raw: Vec<Line<'static>>,
    /// Compact body when foldable; shown while `folded`.
    compact: Option<Vec<Line<'static>>>,
    folded: bool,
    /// Full tool output for expand / copy.
    full_output: Option<String>,
    /// The file a write or edit tool changed, read by /diff, whose diff
    /// is this block's `full_output` when `diff_kept` says so.
    change: Option<FileChange>,
    /// Cell widths of `raw` and `compact`, measured once at push: what
    /// sizes the block at a width it has not been wrapped at.
    raw_cells: LineCells,
    compact_cells: LineCells,
    /// Rows the block takes in the index at the transcript's width: the
    /// length of `cache` once it is wrapped there, the estimate until then.
    height: usize,
    cache_width: u16,
    cache_folded: bool,
    cache: Vec<Line<'static>>,
    cache_maps: Vec<Option<CachedLineMap>>,
    /// Plain text of the source lines shown (`compact` while folded), which
    /// selection offsets and every wrapped row's map point into. Built when
    /// a text selection reaches the block and dropped when the selection
    /// ends: kept for every block, it was a second copy of the history's
    /// text that only a selection reads.
    selectable: Option<String>,
    /// Characters in that text, counted from the source lines.
    selectable_chars: usize,
    /// A block longer than one chunk (see [`CHUNK_LINES`]) wraps a chunk of
    /// its lines at a time, only the chunks a frame needs; `cache` then
    /// holds nothing, the chunks hold the rows, and the spacer row follows
    /// them.
    chunks: Option<Box<[Chunk]>>,
}

/// Most source lines, and text, a chunk of a long block holds: a chunk ends
/// at [`CHUNK_LINES`] lines, or at the end of the line that takes its text
/// to [`CHUNK_BYTES`], since a wrap costs about what its text weighs. Wrapped
/// whole, a block costs its frame time in proportion to its length the first
/// time a frame shows it, after its wrap was dropped, and on every resize
/// over it; wrapped a chunk at a time, such a frame wraps about what the
/// view shows. Each line wraps on its own, so chunks wrap exactly as the
/// whole block would.
const CHUNK_LINES: usize = 128;
const CHUNK_BYTES: usize = 16 * 1024;

#[cfg(test)]
thread_local! {
    static CHUNK_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    static ROWS_WRAPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Chunk blocks pushed on this thread at `lines` source lines instead of
/// [`CHUNK_LINES`], so tests reach chunk edges with a few lines, or at the
/// default again with `None`. The byte limit holds either way.
#[cfg(test)]
pub(crate) fn set_chunk_lines(lines: Option<usize>) {
    CHUNK_OVERRIDE.with(|cell| cell.set(lines));
}

/// Rows wrapped on this thread so far, the spacer rows aside: what a frame
/// wraps, counted the same in every build.
#[cfg(test)]
pub(crate) fn rows_wrapped() -> usize {
    ROWS_WRAPPED.with(std::cell::Cell::get)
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
    ROWS_WRAPPED.with(|counter| counter.set(counter.get() + rows));
}

#[cfg(not(test))]
fn count_rows_wrapped(_: usize) {}

/// The spacer row under a chunked block, which no chunk holds.
static SPACER: Line<'static> = Line { style: Style::new(), alignment: None, spans: Vec::new() };

/// A run of a long block's source lines (see [`CHUNK_LINES`]), and its
/// wrap.
struct Chunk {
    /// First source line, and where its text starts in the block's
    /// selectable text, in chars and in bytes.
    line: usize,
    chars: usize,
    bytes: usize,
    /// First row in the block: the heights of the chunks above it.
    first_row: usize,
    /// Rows at the transcript's width: the length of `rows` once wrapped
    /// there, the estimate from the measured line widths until then.
    height: usize,
    /// Width `rows` were wrapped at, while they hold any.
    width: u16,
    rows: Vec<Line<'static>>,
    maps: Vec<Option<CachedLineMap>>,
}

impl Chunk {
    fn is_wrapped_at(&self, width: u16) -> bool {
        self.width == width && !self.rows.is_empty()
    }
}

/// Split `lines` into chunks, or none when they make one.
fn chunk(lines: &[Line<'static>]) -> Option<Box<[Chunk]>> {
    let size = chunk_lines();
    let mut chunks = Vec::new();
    let (mut chars, mut bytes) = (0, 0);
    // Lines and bytes in the chunk being filled.
    let (mut held_lines, mut held_bytes) = (size, CHUNK_BYTES);
    for (line_index, line) in lines.iter().enumerate() {
        // A table's lines stay in one chunk: its rows are laid out by its
        // header (see `wrap_lines_into`).
        let in_table = matches!(table_role(line), Some(TableRole::Rule | TableRole::Row));
        if (held_lines >= size || held_bytes >= CHUNK_BYTES) && !in_table {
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
        // The offsets the wrapper counts: each line's text and its newline.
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
    /// Character offsets into the block's selectable text.
    start: usize,
    end: usize,
    /// The same range in bytes, so a row's text is a slice of the
    /// selectable text rather than another copy of the block's text.
    byte_start: usize,
    byte_end: usize,
    /// Terminal column where selectable content starts after UI gutters.
    x_offset: usize,
}

/// Painted width of each source line, measured the way the wrapper measures
/// it, so a block can be sized at any width without wrapping it.
#[derive(Default)]
struct LineCells {
    cells: Box<[u32]>,
    widest: u32,
}

/// Set on the measured cells of a table's header and rule, which hold the
/// table's width: wider than the row, the table is laid out as labeled
/// lines (see [`wrap_table_row`]), where its header and rule take no row.
const TABLE_HIDES: u32 = 1 << 31;

impl LineCells {
    /// A table's body row counts no cells: it takes one row where the table
    /// fits and at least one where it does not, so its estimate is a row
    /// either way. Its header and rule count the table's width, flagged.
    fn measure(lines: &[Line<'static>]) -> Self {
        let mut seen = SpanCells::default();
        let mut cells_of = |line| u32::try_from(line_cells_seen(line, &mut seen)).unwrap_or(u32::MAX >> 1).min(u32::MAX >> 1);
        // A table wider than the cap never fits (see `narrow_table`).
        let table = |cells: u32| TABLE_HIDES | if cells as usize > TABLE_MAX_CELLS { u32::MAX >> 1 } else { cells };
        let cells: Box<[u32]> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| match table_role(line) {
                None => cells_of(line),
                Some(TableRole::Row) => 0,
                Some(TableRole::Rule) => table(cells_of(line)),
                Some(TableRole::Header) => {
                    let rule = lines.get(index + 1).filter(|next| table_role(next) == Some(TableRole::Rule));
                    table(cells_of(rule.unwrap_or(line)))
                }
            })
            .collect();
        let widest = cells.iter().map(|cells| cells & !TABLE_HIDES).max().unwrap_or(0);
        Self { cells, widest }
    }

    /// Rows these lines wrap to at `width` columns, never more than
    /// `wrap_lines_mapped` produces: a row holds at most `width` measured
    /// cells and a line takes at least one row, but a table's header and
    /// rule none when the table is wider than the row. Exact when every line
    /// fits, which is the common case and costs no per-line work.
    fn rows(&self, width: usize) -> usize {
        self.rows_in(0..self.cells.len(), width)
    }

    /// [`Self::rows`] for the source lines `lines` alone.
    fn rows_in(&self, lines: std::ops::Range<usize>, width: usize) -> usize {
        if self.widest as usize <= width {
            return lines.len();
        }
        self.cells[lines]
            .iter()
            .map(|&cells| {
                let measured = (cells & !TABLE_HIDES) as usize;
                if cells & TABLE_HIDES != 0 {
                    usize::from(measured <= width)
                } else {
                    measured.div_ceil(width).max(1)
                }
            })
            .sum()
    }
}

/// Cells `wrap_lines_mapped` counts for one line: a tab as [`TAB_WIDTH`],
/// each other character (ASCII) or grapheme (otherwise) as it paints. A
/// grapheme counts at most a tab's width. Every row has room for that much,
/// so only a malformed wider cluster can overflow a row, and it gets a row
/// to itself: counting it whole could size the block above what the wrap
/// produces.
#[cfg(test)]
fn line_cells(line: &Line<'_>) -> usize {
    line_cells_seen(line, &mut SpanCells::default())
}

/// The last two short spans holding more than ASCII that a measurement met,
/// with their cells: markdown repeats such a span on nearly every line (the
/// bullet, the fence rail), and the cells a span paints depend on its text
/// alone.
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

/// [`line_cells`], with the short spans `seen` measured before.
fn line_cells_seen<'a>(line: &'a Line<'_>, seen: &mut SpanCells<'a>) -> usize {
    if line.spans.iter().all(|span| span.content.is_ascii()) {
        return line.spans.iter().map(|span| ascii_run_cells(span.content.as_bytes())).sum();
    }
    let measure = |text: &str| {
        let mut cells = 0;
        for_each_grapheme(text, |_, grapheme| {
            cells += match grapheme {
                Grapheme::Ascii(bytes) => ascii_run_cells(bytes),
                Grapheme::Cluster(cluster) => cell_width(cluster).min(TAB_WIDTH),
            }
        });
        cells
    };
    // Graphemes can join across span boundaries, so a line is measured as
    // the wrapper splits it, joined, unless every boundary between its
    // spans falls between two ASCII bytes that are not CR LF, where the
    // splitter would split it anyway (see `for_each_grapheme`).
    let mut last: Option<u8> = None;
    let separable = line.spans.iter().map(|span| span.content.as_bytes()).filter(|text| !text.is_empty()).all(|text| {
        let joins = last.is_some_and(|before| !(before.is_ascii() && text[0].is_ascii()) || [before, text[0]] == *b"\r\n");
        last = text.last().copied();
        !joins
    });
    if separable {
        return line
            .spans
            .iter()
            .map(|span| match span.content.is_ascii() {
                true => ascii_run_cells(span.content.as_bytes()),
                false => seen.cells(&span.content, measure),
            })
            .sum();
    }
    let joined: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
    measure(&joined)
}

/// Columns a block's source lines wrap to at transcript width `width`.
fn content_width(kind: BlockKind, width: u16) -> u16 {
    let gutter = match kind {
        BlockKind::User => 2,
        BlockKind::Assistant | BlockKind::Tool | BlockKind::System => 0,
    };
    width.saturating_sub(gutter).max(8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub block: usize,
    pub offset: usize,
}

#[cfg(test)]
thread_local! {
    static BLOCK_WRAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Blocks wrapped on this thread so far: the oracle for the promise that a
/// resize, a first paint, or a replay wraps only what the viewport shows.
#[cfg(test)]
pub(crate) fn block_wraps() -> usize {
    BLOCK_WRAPS.with(std::cell::Cell::get)
}

impl Block {
    fn new(kind: BlockKind, raw: Vec<Line<'static>>) -> Self {
        let selectable_chars = plain_chars(&raw);
        let chunks = chunk(&raw);
        Self {
            kind,
            id: 0,
            raw_cells: LineCells::measure(&raw),
            compact_cells: LineCells::default(),
            raw,
            compact: None,
            folded: false,
            full_output: None,
            change: None,
            height: 0,
            cache_width: 0,
            cache_folded: false,
            cache: Vec::new(),
            cache_maps: Vec::new(),
            selectable: None,
            selectable_chars,
            chunks,
        }
    }

    /// `ok` picks the initial fold: successes fold to their compact card,
    /// failures open on their output so the reason is on screen without a
    /// keystroke (the card's one clipped diagnostic line rarely is the
    /// reason). The user can fold either state back by hand.
    fn tool(compact: Vec<Line<'static>>, full_output: String, ok: bool) -> Self {
        let selectable_chars = plain_chars(&compact);
        let mut block = Self {
            kind: BlockKind::Tool,
            id: 0,
            raw_cells: LineCells::default(),
            compact_cells: LineCells::measure(&compact),
            raw: Vec::new(),
            compact: Some(compact),
            folded: true,
            full_output: Some(full_output),
            change: None,
            height: 0,
            cache_width: 0,
            cache_folded: true,
            cache: Vec::new(),
            cache_maps: Vec::new(),
            selectable: None,
            selectable_chars,
            chunks: None,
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

    /// Whether `cache` holds this block wrapped at `width` as it is now
    /// folded.
    fn is_wrapped_at(&self, width: u16) -> bool {
        match &self.chunks {
            Some(chunks) => chunks.iter().all(|chunk| chunk.is_wrapped_at(width)),
            None => self.cache_width == width && self.cache_folded == self.folded && !self.cache.is_empty(),
        }
    }

    /// Rows the block takes at transcript width `width`: exact once
    /// wrapped there, otherwise the estimate from its measured line widths
    /// (plus the spacer row), which never exceeds what the wrap produces.
    fn measure(&mut self, width: u16) -> usize {
        if width == 0 {
            return 0;
        }
        if let Some(chunks) = self.chunks.as_deref_mut() {
            // Each chunk is exact where it is wrapped at this width.
            let content = usize::from(content_width(self.kind, width));
            let mut row = 0;
            for at in 0..chunks.len() {
                let end = chunks.get(at + 1).map_or(self.raw.len(), |next| next.line);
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

    /// Show the block folded or open. The copy text follows the view (the
    /// card while folded, the output while open); the wrap does too, at the
    /// next `ensure_cache`, in place of the other view's. A tool's open view
    /// is built as it opens and dropped as it folds: most are never opened.
    fn set_folded(&mut self, folded: bool) {
        self.folded = folded;
        if let (Some(compact), Some(output)) = (&self.compact, &self.full_output) {
            self.raw = if folded { Vec::new() } else { open_view(compact, output) };
            self.raw_cells = LineCells::measure(&self.raw);
        }
        self.selectable = None;
        self.selectable_chars = plain_chars(self.source_lines());
    }

    /// The plain text of the source lines shown, built on first use.
    fn selectable(&mut self) -> &str {
        if self.selectable.is_none() {
            self.selectable = Some(lines_to_plain(self.source_lines()));
        }
        self.selectable.as_deref().unwrap_or_default()
    }

    /// The text find searches: the compact header and the whole output of
    /// a tool, as the screen shows it (a color code inside a phrase would
    /// otherwise hide it from find while a query for the hidden code
    /// matched); any other block's lines. Written into `out`, so a find
    /// keystroke reuses one buffer for every block, and nothing is kept.
    /// Stripping never removes a newline, so line slots agree with the raw
    /// output, which `search_text_line` reads back out.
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
        if let Some(count) = self.chunks.as_ref().map(|chunks| chunks.len()) {
            for at in 0..count {
                self.wrap_chunk(at, width);
            }
            return;
        }
        #[cfg(test)]
        BLOCK_WRAPS.with(|counter| counter.set(counter.get() + 1));
        self.cache_width = width;
        self.cache_folded = self.folded;
        let content_width = content_width(self.kind, width);
        // The old wrap is freed first, so the new one takes the memory it
        // held: built beside it, a resize held a long block's rows twice.
        // The new one is held at its own length, where the old vectors kept
        // the room of the most rows any width had wrapped the block to.
        self.cache = Vec::new();
        self.cache_maps = Vec::new();
        let (wrapped, maps) = wrap_lines_mapped(self.source_lines(), content_width);
        self.cache.reserve_exact(wrapped.len() + 1);
        self.cache_maps.reserve_exact(maps.len() + 1);
        for (i, (line, map)) in wrapped.into_iter().zip(maps).enumerate() {
            let (line, x_offset) = decorate_line(self.kind, line, i == 0);
            self.cache.push(line);
            self.cache_maps.push(map.map(|mut map| {
                // The wrapper may already have shifted continuation rows by a
                // hanging indent; the gutter stacks on top of that.
                map.x_offset += x_offset;
                map
            }));
        }
        count_rows_wrapped(self.cache.len());
        self.cache.push(Line::default());
        self.cache_maps.push(None);
    }

    /// Wrap chunk `at` at `width` unless it is, and return its height before
    /// and after and the rows it held before, at whatever width; none when
    /// it is already wrapped there. The chunks under it move by what it
    /// grows; the block's own height is the caller's to move.
    fn wrap_chunk(&mut self, at: usize, width: u16) -> Option<(usize, usize, usize)> {
        let kind = self.kind;
        let chunks = self.chunks.as_deref_mut()?;
        let end = chunks.get(at + 1).map_or(self.raw.len(), |next| next.line);
        let chunk = chunks.get_mut(at)?;
        if chunk.is_wrapped_at(width) {
            return None;
        }
        #[cfg(test)]
        BLOCK_WRAPS.with(|counter| counter.set(counter.get() + 1));
        let (before, replaced) = (chunk.height, chunk.rows.len());
        // As for a whole block: the old rows go first, and the new ones are
        // held at their own length.
        chunk.rows = Vec::new();
        chunk.maps = Vec::new();
        let (mut rows, mut maps) = (Vec::new(), Vec::new());
        let lines = &self.raw[chunk.line..end];
        wrap_lines_into(lines, content_width(kind, width), (chunk.chars, chunk.bytes), &mut rows, &mut maps);
        count_rows_wrapped(rows.len());
        chunk.rows.reserve_exact(rows.len());
        chunk.maps.reserve_exact(maps.len());
        for (i, (line, map)) in rows.into_iter().zip(maps).enumerate() {
            let (line, x_offset) = decorate_line(kind, line, chunk.line == 0 && i == 0);
            chunk.rows.push(line);
            chunk.maps.push(map.map(|mut map| {
                map.x_offset += x_offset;
                map
            }));
        }
        chunk.width = width;
        chunk.height = chunk.rows.len();
        let after = chunk.height;
        // Never negative, since an estimate never exceeds the wrap.
        let grown = after as isize - before as isize;
        for next in &mut chunks[at + 1..] {
            next.first_row = next.first_row.saturating_add_signed(grown);
        }
        Some((before, after, replaced))
    }

    /// Rows the block's wraps hold, at whatever width: what the wrap budget
    /// counts.
    fn rows_held(&self) -> usize {
        match &self.chunks {
            Some(chunks) => chunks.iter().map(|chunk| chunk.rows.len()).sum(),
            None => self.cache.len(),
        }
    }

    /// The block's rows once wrapped whole at the width it was wrapped at.
    fn wrapped_height(&self) -> usize {
        match &self.chunks {
            Some(chunks) => chunks.iter().map(|chunk| chunk.height).sum::<usize>() + 1,
            None => self.cache.len(),
        }
    }

    /// Chunks of the block: one for a block that is not chunked.
    fn chunk_count(&self) -> usize {
        self.chunks.as_ref().map_or(1, |chunks| chunks.len())
    }

    /// The chunk holding row `row` of the block and the row's place in it.
    /// A block that is not chunked is its one chunk; the spacer under a
    /// chunked block is the chunk after its last, at row 0.
    fn chunk_row(&self, row: usize) -> (usize, usize) {
        let Some(chunks) = &self.chunks else {
            return (0, row);
        };
        if row + 1 >= self.height {
            return (chunks.len(), 0);
        }
        let at = chunks.partition_point(|chunk| chunk.first_row <= row) - 1;
        (at, row - chunks[at].first_row)
    }

    /// The rows chunk `at` spans in the block, `from..to`; the spacer is
    /// the last chunk's when the block is not chunked.
    fn chunk_rows(&self, at: usize) -> (usize, usize) {
        match self.chunks.as_ref().map(|chunks| chunks.get(at)) {
            None => (0, self.height),
            Some(Some(chunk)) => (chunk.first_row, chunk.first_row + chunk.height),
            Some(None) => (self.height.saturating_sub(1), self.height),
        }
    }

    /// Whether chunk `at` is wrapped at `width`.
    fn chunk_is_wrapped(&self, at: usize, width: u16) -> bool {
        match self.chunks.as_ref().map(|chunks| chunks.get(at)) {
            None => self.is_wrapped_at(width),
            Some(Some(chunk)) => chunk.is_wrapped_at(width),
            Some(None) => true,
        }
    }

    /// Row `row` of chunk `at` as wrapped at `width`, with its column map,
    /// or none when that chunk is not wrapped there.
    fn wrapped_row(&self, at: usize, row: usize, width: u16) -> Option<(&Line<'static>, Option<CachedLineMap>)> {
        match &self.chunks {
            None => {
                if at != 0 || !self.is_wrapped_at(width) {
                    return None;
                }
                Some((self.cache.get(row)?, *self.cache_maps.get(row)?))
            }
            Some(chunks) => match chunks.get(at) {
                None => (at == chunks.len() && row == 0).then_some((&SPACER, None)),
                Some(chunk) => {
                    if !chunk.is_wrapped_at(width) {
                        return None;
                    }
                    Some((chunk.rows.get(row)?, *chunk.maps.get(row)?))
                }
            },
        }
    }

    /// Drop the wrap and free it. A height the wrap measured at this width
    /// stays exact: wrapping again yields the same rows.
    fn invalidate(&mut self) {
        self.cache_width = 0;
        self.cache = Vec::new();
        self.cache_maps = Vec::new();
        for chunk in self.chunks.iter_mut().flat_map(|chunks| chunks.iter_mut()) {
            chunk.width = 0;
            chunk.rows = Vec::new();
            chunk.maps = Vec::new();
        }
    }
}

/// A content position in the wrapped transcript that survives re-wraps.
/// See [`Transcript::anchor_at`].
#[derive(Clone, Copy, Debug)]
pub struct WrapAnchor {
    block: usize,
    /// The chunk of the block (see [`Block::chunk_row`]) and the rows into
    /// it: a long block is found again without wrapping the rows above.
    chunk: usize,
    rows_into_chunk: usize,
}

/// A painted history row by its content: the block and the row in that
/// block's wrap. An absolute row index names other text once a block above
/// it changes height, and wrapping does that between any two frames (a
/// scroll wraps the blocks it crosses), so a pointer event resolved through
/// the last frame's indices would land rows above the text under the
/// pointer. A block index shifts as well, when a rejected prompt is removed
/// from above the row, so the block is named by its id; the index it had
/// when painted only saves the search while nothing was removed. This
/// names the painted text until its own block changes. See
/// [`Transcript::paint_rows`] and [`Transcript::line_of`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRef {
    block: usize,
    id: u64,
    /// The row by its chunk (see [`Block::chunk_row`]): a long block's
    /// rows below a chunk move when that chunk is wrapped, and its own do
    /// not.
    chunk: usize,
    row: usize,
}

/// Rows of wrapped lines the blocks keep beyond the ones in view, about
/// 4 MB of them: the screens a reader scrolls back over stay wrapped.
const WRAP_BUDGET: usize = 10_000;

/// Where each block's rows start: a Fenwick tree over the block heights,
/// so a block's first row, the block holding a row, and a change of one
/// block's height each cost O(log n) at any depth of history.
#[derive(Default)]
struct RowIndex(Vec<usize>);

/// The lowest set bit: node `i` (from 1) sums the `low(i)` heights up to
/// and including block `i - 1`.
fn low(i: usize) -> usize {
    i & i.wrapping_neg()
}

impl RowIndex {
    /// Append a block: its node sums its own height and the `log2(low(i))`
    /// nodes under it, one on average, so indexing n blocks costs O(n).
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

    /// First row of block `bi`: the rows of every block above it.
    fn start(&self, bi: usize) -> usize {
        let (mut rows, mut i) = (0, bi);
        while i > 0 {
            rows += self.0[i - 1];
            i -= low(i);
        }
        rows
    }

    /// The block holding `row`, and the row's offset into it: the last
    /// block that starts at or above `row`, which holds it as long as
    /// `row` is under the total, since a block is at least one row.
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

/// What one finished write or edit changed: its path and line counts, and
/// whether its block's output is the diff. A replayed edit keeps only the
/// counts its result text carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub diff_kept: bool,
    /// The diff was cut off at its deadline, so the counts may include
    /// unchanged lines, as the tool's result says.
    pub upper_bound: bool,
}

#[derive(Default)]
pub struct Transcript {
    blocks: Vec<Block>,
    /// Id of the next block pushed.
    next_id: u64,
    /// First wrapped line of each block, by its height: estimated until the
    /// block is wrapped at the current width. The per-block caches own the
    /// only copy of every wrapped line.
    index: RowIndex,
    /// Indices of the user blocks, ascending, for the sticky header and
    /// prompt navigation to find the nearest prompt by binary search.
    users: Vec<usize>,
    /// The blocks holding a wrap, by id, in the order they took it, and the
    /// rows those wraps hold: what [`Self::settle_view`] holds to
    /// [`WRAP_BUDGET`]. A block wrapped again keeps its one entry.
    wraps: std::collections::VecDeque<u64>,
    wrapped_rows: usize,
    /// Rows across all blocks (sum of their heights), kept current by every
    /// height change.
    total: usize,
    width: u16,
    offset: usize,
    start_at_block: Option<usize>,
    /// Blocks appended while the view was scrolled up, so the chrome can
    /// offer "N new" next to the re-arm hint. Cleared whenever the view
    /// reaches the bottom again; a later scroll-up must start from zero, not
    /// resurrect a count the user already saw.
    unread: usize,
    selected: Option<usize>,
    text_selection: Option<Selection<TextPoint>>,
    /// Ids of the blocks holding their selectable text, which a text
    /// selection built; dropped with the selection.
    selectable_built: Vec<u64>,
    /// Rows and live-tail rows of the viewport the last frame settled.
    view: (usize, usize),
    /// Width changes, each of which re-measures every block. Oracle for the
    /// draw path's promise that steady-state frames never change the width.
    #[cfg(test)]
    pub(crate) rewraps: u64,
    /// Wrap every block as soon as it is pushed or the width changes: the
    /// eager shape, which tests hold the lazy one against.
    #[cfg(test)]
    pub(crate) eager: bool,
    /// A wrap budget in place of [`WRAP_BUDGET`], so tests drop wraps
    /// without a session's worth of rows, and the wraps dropped so far.
    #[cfg(test)]
    pub(crate) wrap_budget: Option<usize>,
    #[cfg(test)]
    pub(crate) dropped_wraps: usize,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append styled lines as a system/notice block.
    pub fn push(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::System, lines);
    }

    /// Open an appended block at its first line if it does not fit.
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
        if lines.is_empty() {
            return;
        }
        self.push_block(Block::new(kind, lines));
    }

    /// Index a new last block by its estimated height; it is wrapped when a
    /// frame shows it. While scrolled up the view holds still, so the offset
    /// grows by the rows the block adds below it. With the view's bottom
    /// edge inside the live tail, those rows move the tail under the edge,
    /// so they are counted exactly.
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

    /// Drop the most recent user block (e.g. a submit that was blocked by
    /// `user_prompt_submit` before it entered the core transcript). Returns
    /// true when a user block was removed.
    pub fn pop_last_user(&mut self) -> bool {
        let Some(&i) = self.users.last() else {
            return false;
        };
        // The view keeps its offset (the draw path clamps it once the view
        // is measured), so it moves by the rows removed.
        let held = self.held_block();
        self.wrap_held(i, held);
        self.wrap_across(i, held, -(self.blocks[i].height as isize));
        let removed = self.blocks.remove(i);
        self.users.pop();
        self.total -= removed.height;
        self.wraps.retain(|&id| id != removed.id);
        self.wrapped_rows -= removed.rows_held();
        // The blocks after it moved up one: index them again. No node
        // before `i` sums a block after it, so the rest of the tree holds.
        self.index.0.truncate(i);
        for block in &self.blocks[i..] {
            self.index.push(block.height);
        }
        // Selection / sticky indices past the removed block must retreat.
        if let Some(sel) = self.selected {
            if sel == i {
                self.selected = None;
            } else if sel > i {
                self.selected = Some(sel - 1);
            }
        }
        let retreat = |point: TextPoint| TextPoint {
            block: point.block.saturating_sub(usize::from(point.block > i)),
            offset: point.offset,
        };
        self.text_selection =
            self.text_selection.filter(|selection| !selection_contains_block(*selection, i)).map(|s| s.map(retreat));
        if self.text_selection.is_none() {
            self.drop_selectables();
        }
        true
    }

    pub fn push_assistant(&mut self, lines: Vec<Line<'static>>) {
        self.push_kind(BlockKind::Assistant, lines);
    }

    /// `ok` picks the initial fold state; see [`Block::tool`].
    pub fn push_tool(&mut self, compact: Vec<Line<'static>>, full_output: String, ok: bool) {
        self.push_block(Block::tool(compact, full_output, ok));
    }

    /// A tool block for a finished write or edit, which /diff lists.
    pub fn push_file_change(&mut self, compact: Vec<Line<'static>>, full_output: String, change: FileChange) {
        let mut block = Block::tool(compact, full_output, true);
        block.change = Some(change);
        self.push_block(block);
    }

    /// Each file change in the transcript, oldest first, with its diff
    /// where the block holds one: borrowed from the blocks, never copied.
    pub fn file_changes(&self) -> impl Iterator<Item = (&FileChange, Option<&str>)> {
        self.blocks.iter().filter_map(|block| {
            let change = block.change.as_ref()?;
            Some((change, block.full_output.as_deref().filter(|_| change.diff_kept)))
        })
    }

    /// Re-measure every block for a new width. Blocks keep whatever they
    /// last wrapped (a block wrapped at this width before needs no work);
    /// the rest count their estimates until a frame shows them.
    pub fn set_width(&mut self, width: u16) {
        if width != self.width {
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
            // The offset is left for the draw path to clamp against the
            // total once the view is measured: clamping to an estimate here
            // would move a view whose edge is in the live tail by however
            // far the estimate is off.
            let mut total = 0;
            self.index.0.clear();
            for block in &mut self.blocks {
                block.height = block.measure(width);
                total += block.height;
                self.index.push(block.height);
            }
            self.total = total;
        }
    }

    /// Capture the content at `lines_from_bottom` so it can be found again
    /// after a re-wrap. Wrapped-line indices are meaningless across widths;
    /// the block plus the distance into it survives, approximate across
    /// widths but bounded by one block's height. None when history is empty
    /// or the position is not above the bottom.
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

    /// Wrapped-line distance from the bottom of history to the anchored
    /// content, after any re-wraps since capture. The anchored block is
    /// wrapped first, so the distance into it is measured on the rows the
    /// frame will paint.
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

    /// Place the view at an absolute distance from the bottom; the draw
    /// path clamps it against the current total as usual.
    pub fn set_offset(&mut self, lines_from_bottom: usize) {
        self.offset = lines_from_bottom;
    }

    /// Wrap block `bi` at the current width unless it already is, and
    /// return the rows that added: never negative, since an estimate never
    /// exceeds the wrap.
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

    /// Wrap block `bi` at the current width unless it already is or there
    /// is no width yet, counting the rows its wrap holds in place of any
    /// wrap it replaces, at another width or fold (see [`Self::settle_view`]).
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

    /// Wrap chunk `at` of block `bi` unless it is, counting the rows it
    /// holds as [`Self::ensure_wrap`] does, and growing the offset with it
    /// when it sits at or below the `held` edge, so the view holds still.
    /// Returns the rows it added: never negative, as for a block.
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
        self.index.add(bi, height as isize - self.blocks[bi].height as isize);
        self.blocks[bi].height = height;
    }

    /// Fold or open block `bi`. It is wrapped at once: a fold is toggled on
    /// the block in view, and the view keeps its offset across the change,
    /// as it does for any content change, so it moves by the rows the fold
    /// adds or removes.
    fn refold(&mut self, bi: usize, folded: bool) {
        let held = self.held_block();
        self.wrap_held(bi, held);
        let before = self.blocks[bi].height;
        self.blocks[bi].set_folded(folded);
        if self
            .text_selection
            .is_some_and(|selection| selection_contains_block(selection, bi))
        {
            self.text_selection = None;
            self.drop_selectables();
        }
        self.ensure_wrap(bi);
        let width = self.width;
        let height = self.blocks[bi].measure(width);
        // Still indexed at its old height: the crossing is measured in the
        // layout the view moves from.
        self.wrap_across(bi, held, height as isize - before as isize);
        self.set_height(bi, height);
    }

    /// Wrap the rows the view is about to move across when block `bi`
    /// changes height by `delta` under an unchanged offset. Only a block at
    /// or below the `held` edge moves the view; it then moves by `delta`
    /// rows, which must be wrapped to land where wrapped rows would.
    fn wrap_across(&mut self, bi: usize, held: Option<(usize, usize)>, delta: isize) {
        if held.is_some_and(|(held, _)| bi >= held) {
            if delta < 0 {
                self.settle(delta.unsigned_abs(), 0);
            } else {
                self.settle(0, delta.unsigned_abs());
            }
        }
    }

    /// Wrap exactly the blocks a `rows`-row viewport shows over a live tail
    /// of `tail_len` rows, holding the content on screen still while their
    /// estimates turn exact. Remembers the geometry, so a scroll before the
    /// next frame knows which rows it crosses.
    ///
    /// Then it holds the wraps to [`WRAP_BUDGET`] rows: past it, the blocks
    /// wrapped longest ago drop theirs, except the ones in view, which go
    /// to the back. A block keeps its exact height without its wrap and
    /// wraps again when a frame shows it, so a frame frees about what it
    /// wrapped.
    pub fn settle_view(&mut self, rows: usize, tail_len: usize) {
        self.view = (rows, tail_len);
        if let Some(block) = self.start_at_block.take().filter(|&block| block < self.blocks.len()) {
            // The rows the view shows from the block's top, exact before the
            // offset is counted from them.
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
            match self.blocks.binary_search_by_key(&id, |block| block.id) {
                Ok(bi) if view.is_some_and(|(first, last)| (first..=last).contains(&bi)) => self.wraps.push_back(id),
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

    /// The first and last blocks of the last settled viewport extended by
    /// `above` rows over it and `below` rows under it; none when that range
    /// holds no history.
    fn window(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (from, to) = self.window_rows(above, below)?;
        Some((self.locate(from)?.0, self.locate(to - 1)?.0))
    }

    /// The history rows `from..to` of that range, none when it holds none.
    fn window_rows(&self, above: usize, below: usize) -> Option<(usize, usize)> {
        let (rows, tail_len) = self.view;
        if self.width == 0 || rows == 0 {
            return None;
        }
        let total = self.total + tail_len;
        let end = total - self.offset.min(total.saturating_sub(rows));
        let start = end.saturating_sub(rows);
        let (from, to) = (start.saturating_sub(above), end.saturating_add(below).min(self.total));
        (from < to).then_some((from, to))
    }

    /// Wrap the blocks covering the last settled viewport extended by
    /// `above` rows over it and `below` rows under it, holding the view
    /// still while their estimates turn exact. The offset names an edge,
    /// that many rows above the bottom: the bottom of the view, or, scrolled
    /// past the top, a row above it. A block that grows at or below that
    /// edge must grow the offset with it, and one that ends above it must
    /// not; a block straddling it keeps its rows above it, as a resize
    /// anchor counts them. So the view leaves the top only once the rows
    /// above the edge, all of them in the window by then, are exact.
    /// Following needs nothing (the bottom is held by construction), and
    /// neither does an edge in the live tail, which history above it cannot
    /// move.
    ///
    /// Estimates never exceed the wrap, so a growing block only pushes
    /// others out of the range: the loop wraps at most the blocks the first
    /// range covered, never the history beyond it. Only a height change
    /// moves the range (the total and the offset follow heights), so a pass
    /// that changes none has wrapped the range it covers, and is the last.
    fn settle(&mut self, above: usize, below: usize) {
        while let Some((from, to)) = self.window_rows(above, below) {
            let held = self.held_block();
            let ((first, _), (last, _)) = (self.index.locate(from), self.index.locate(to - 1));
            // Each block's rows in the range, from where the blocks stood
            // when the pass began.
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

    /// The first block at or below the edge the offset names (see
    /// [`Self::settle`]); none while following or with the edge in the live
    /// tail.
    fn held_block(&mut self) -> Option<(usize, usize)> {
        if self.offset == 0 {
            return None;
        }
        let edge = (self.total + self.view.1).saturating_sub(self.offset);
        self.locate(edge).map(|(bi, row)| (bi, self.blocks[bi].chunk_row(row).0))
    }

    /// Wrap block `bi` unless it already is, growing the offset with it when
    /// it sits at or below the `held` edge, so the view holds still.
    /// Returns whether its height changed.
    fn wrap_held(&mut self, bi: usize, held: Option<(usize, usize)>) -> bool {
        self.wrap_rows_held(bi, 0, usize::MAX, held)
    }

    /// Wrap the rows `from..to` of block `bi`, by its rows as they stand,
    /// as [`Self::wrap_held`] does: a block that is not chunked whole, a
    /// chunked one the chunks those rows reach, each moving the offset when
    /// it sits at or below the `held` edge. A chunk straddling the edge
    /// keeps its rows above it, as a block does. Returns whether the
    /// block's height changed.
    fn wrap_rows_held(&mut self, bi: usize, from: usize, to: usize, held: Option<(usize, usize)>) -> bool {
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

    /// Wrap the last chunks of block `bi` until they cover `rows` rows with
    /// its spacer, nothing held: the end of a block a jump shows.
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

    /// Rows in the whole transcript, exact whenever there are at most
    /// `limit` of them: the draw path asks whether history fits on screen.
    /// Estimates never exceed the wrap, so a total above `limit` is above
    /// it once wrapped too; at or below it, blocks are wrapped from the
    /// newest until the count is exact or passes `limit`. Every block is at
    /// least one row, so that wraps at most `limit + 1` blocks.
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

    /// Block owning wrapped line `idx`, and the line's offset into that
    /// block's cache.
    fn locate(&self, idx: usize) -> Option<(usize, usize)> {
        (idx < self.total).then(|| self.index.locate(idx))
    }

    /// Wrap every block at the current width. Test-support only: the draw
    /// path wraps what the viewport shows.
    #[cfg(test)]
    pub fn wrap_all(&mut self) {
        for bi in 0..self.blocks.len() {
            self.wrap_block(bi);
        }
    }

    /// Test-support oracle access: `draw_chat` paints via `paint_rows`.
    #[cfg(test)]
    pub fn lines(&mut self) -> Vec<Line<'static>> {
        let mut out = Vec::new();
        self.wrap_all();
        let total = self.total;
        self.fill_viewport(&mut out, 0, total, None);
        out
    }

    /// Borrow a single wrapped history line from its block's cache.
    /// Test-support oracle access.
    #[cfg(test)]
    pub fn line_at(&mut self, idx: usize) -> Option<&Line<'static>> {
        let (bi, li) = self.locate(idx)?;
        self.wrap_block(bi);
        let (at, row) = self.blocks[bi].chunk_row(li);
        Some(self.blocks[bi].wrapped_row(at, row, self.width)?.0)
    }

    /// Clone history lines `[start, end)` into `out` once each, straight
    /// from the per-block caches, after wrapping every block. Test-support
    /// oracle for what `paint_rows` paints.
    ///
    /// When `selected_bi` is `Some`, lines belonging to that block receive a
    /// quiet background. Text selection is painted later as a buffer overlay.
    #[cfg(test)]
    pub fn fill_viewport(
        &mut self,
        out: &mut Vec<Line<'static>>,
        start: usize,
        end: usize,
        selected_bi: Option<usize>,
    ) {
        self.wrap_all();
        // Prove the index covers every cache mutation instead of trusting
        // the call sites: a cache edited without re-measuring its block
        // would walk the loop below out of bounds.
        debug_assert!(
            self.total == self.blocks.iter().map(Block::wrapped_height).sum::<usize>(),
            "wrapped-line index went stale against the block caches",
        );
        let mut row = 0;
        for (bi, block) in self.blocks.iter().enumerate() {
            debug_assert_eq!(self.index.start(bi), row, "the row index went stale at block {bi}");
            row += block.height;
        }
        debug_assert!(
            self.users.iter().copied().eq((0..self.blocks.len()).filter(|&bi| self.blocks[bi].kind == BlockKind::User)),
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
            let mut line = self.blocks[bi].wrapped_row(at, row, self.width).expect("every block is wrapped").0.clone();
            if selected_bi == Some(bi) {
                line = surface_line(line, self.width, theme::BORDER);
            }
            out.push(line);
            li += 1;
        }
    }

    /// Paint history lines `[start, end)` into the rows of `area` from its
    /// top, straight from the per-block caches: nothing is cloned except
    /// the rows of `selected_bi`, which receive a quiet background. Text
    /// selection is painted later as a buffer overlay. Every block in the
    /// range must be wrapped, which [`Self::settle_view`] does for the
    /// viewport. Appends to `painted` what each row shows, in order, for
    /// pointer events to find it again.
    pub fn paint_rows(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        start: usize,
        end: usize,
        selected_bi: Option<usize>,
        painted: &mut Vec<Option<RowRef>>,
    ) {
        let end = end.min(self.total).min(start.saturating_add(usize::from(area.height)));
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
            let line = block.wrapped_row(at, into, self.width).map(|(line, _)| line);
            debug_assert!(line.is_some(), "painted an unwrapped row");
            if let Some(line) = line {
                let row = Rect { y, height: 1, ..area };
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

    /// The current index of a row a frame painted, or None once its block
    /// is gone or no longer wraps to that row. Pointer events address rows
    /// this way, so wrapping or a removal between the paint and the event
    /// cannot move what they hit.
    pub fn line_of(&mut self, at: RowRef) -> Option<usize> {
        let bi = match self.blocks.get(at.block) {
            Some(block) if block.id == at.id => at.block,
            _ => self.blocks.binary_search_by_key(&at.id, |block| block.id).ok()?,
        };
        let block = &self.blocks[bi];
        block.wrapped_row(at.chunk, at.row, self.width)?;
        Some(self.index.start(bi) + block.chunk_rows(at.chunk).0 + at.row)
    }

    pub fn len(&self) -> usize {
        self.total
    }

    /// The whole transcript as readable markdown: every block in order, a
    /// tool block with its full, uncapped output as an indented code block.
    /// This is the file-shaped escape hatch: the screen folds, clips, and
    /// caps; a file has none of those constraints, so nothing here reads
    /// fold state or the 80-line raw cap.
    pub fn export_text(&self) -> String {
        let mut out = String::from("# openmax transcript\n");
        for block in &self.blocks {
            out.push('\n');
            match block.kind {
                BlockKind::User => {
                    out.push_str("## user\n\n");
                    out.push_str(&lines_to_plain(&block.raw));
                    out.push('\n');
                }
                BlockKind::Assistant => {
                    out.push_str("## assistant\n\n");
                    out.push_str(&lines_to_plain(&block.raw));
                    out.push('\n');
                }
                BlockKind::Tool => {
                    let header = block
                        .compact
                        .as_ref()
                        .and_then(|compact| compact.first())
                        .map(|line| lines_to_plain(std::slice::from_ref(line)))
                        .unwrap_or_else(|| "tool".into());
                    out.push_str(header.trim_end());
                    out.push('\n');
                    if let Some(full) = &block.full_output {
                        // Indentation, not a fence: output containing its own
                        // backticks must not be able to break the document.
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

    /// Scroll toward older output by exactly `n` wrapped rows. The rows
    /// crossed are wrapped first: counted by estimate, a scroll past history
    /// no frame has shown would land on different content than the rows it
    /// claims to move.
    pub fn scroll_up(&mut self, n: usize) {
        self.settle(n, 0);
        self.offset = self.offset.saturating_add(n);
    }

    /// Scroll toward newer output by exactly `n` wrapped rows; see
    /// [`Self::scroll_up`].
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

    /// Blocks that arrived while scrolled up; 0 while at the bottom, where
    /// everything on screen is already the newest content.
    pub fn unread(&self) -> usize {
        if self.offset == 0 {
            0
        } else {
            self.unread
        }
    }

    /// Shift a scrolled-up offset by the live-tail line delta so the visible
    /// content stays stationary. The offset is measured from the bottom, so
    /// a growing tail would otherwise drag the view forward line by line
    /// while the reader is anchored on older content, and a collapsing tail
    /// (cancel, message done) would fling the view to the top once the stale
    /// offset hits the clamp. No-op while following.
    pub fn compensate_tail_delta(&mut self, delta: isize) {
        if self.offset == 0 || delta == 0 {
            return;
        }
        if delta > 0 {
            self.offset = self.offset.saturating_add(delta as usize);
        } else {
            self.offset = self.offset.saturating_sub(delta.unsigned_abs());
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

    pub fn select_next(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        let next = match self.selected {
            None => self.blocks.len() - 1,
            Some(i) if i + 1 < self.blocks.len() => i + 1,
            Some(i) => i,
        };
        self.selected = Some(next);
        self.scroll_to_block(next);
    }

    pub fn select_prev(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        let prev = match self.selected {
            None => self.blocks.len().saturating_sub(1),
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.selected = Some(prev);
        self.scroll_to_block(prev);
    }

    /// Jump to the next user-turn block after the current selection.
    pub fn select_next_user(&mut self) {
        let start = self.selected.map_or(0, |i| i + 1);
        if let Some(&i) = self.users.get(self.users.partition_point(|&u| u < start)) {
            self.selected = Some(i);
            self.scroll_to_block(i);
        }
    }

    /// Jump to the previous user-turn block before the current selection,
    /// or, with none before it, to the selected prompt itself.
    pub fn select_prev_user(&mut self) {
        let end = self
            .selected
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let upto = &self.users[..self.users.partition_point(|&u| u <= end)];
        let pick = upto.iter().rev().copied().find(|&u| Some(u) != self.selected);
        if let Some(i) = pick.or(upto.last().copied()) {
            self.selected = Some(i);
            self.scroll_to_block(i);
        }
    }

    /// Select the first block and scroll toward the top of history.
    /// Offset is lines-from-bottom; a large value is clamped to the top in draw.
    pub fn select_first(&mut self) {
        if self.blocks.is_empty() {
            return;
        }
        self.selected = Some(0);
        // With a live tail taller than the view, this offset puts the
        // bottom edge a tail's height below the top of history: wrap the
        // rows it counts through.
        self.wrap_rows_from(0, self.view.1);
        self.offset = self.total;
    }

    /// Follow the latest output and clear selection (bottom of scrollback).
    pub fn select_last_follow(&mut self) {
        self.follow();
    }

    /// Put the end of block `bi` a live tail's height above the bottom of
    /// the view. The block and the history rows that height reaches below
    /// it are wrapped first, so the frame paints the rows the offset counts.
    fn scroll_to_block(&mut self, bi: usize) {
        if bi >= self.blocks.len() {
            return;
        }
        self.wrap_tail_rows(bi, self.view.0);
        self.wrap_rows_from(bi + 1, self.view.1);
        let end = self.index.start(bi) + self.blocks[bi].height;
        self.offset = self.total.saturating_sub(end);
    }

    /// Wrap blocks from `first` on until they cover `rows` rows.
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
        let Some(i) = self.selected else {
            return false;
        };
        self.toggle_fold_at(i)
    }

    /// Ctrl+O: expand the last tool block (or toggle if already selected).
    pub fn expand_last_tool(&mut self) -> bool {
        let i = self
            .blocks
            .iter()
            .rposition(|b| b.kind == BlockKind::Tool && b.compact.is_some());
        let Some(i) = i else {
            return false;
        };
        self.selected = Some(i);
        if self.blocks[i].folded {
            self.refold(i, false);
            true
        } else {
            self.toggle_fold_at(i)
        }
    }

    fn toggle_fold_at(&mut self, i: usize) -> bool {
        let Some(block) = self.blocks.get(i) else {
            return false;
        };
        if block.compact.is_none() {
            return false;
        }
        let folded = !block.folded;
        self.refold(i, folded);
        true
    }

    pub fn selected_copy_text(&self) -> Option<String> {
        let i = self.selected?;
        let b = self.blocks.get(i)?;
        if let Some(out) = &b.full_output {
            // Tool output is already the exact bytes; never transform it.
            return Some(out.clone());
        }
        Some(copy_text_without_chrome(&b.raw))
    }

    /// Indices of blocks whose search text contains `query`,
    /// case-insensitive (as `to_lowercase` folds both); an empty query
    /// matches every block. One lowercase of the query and two buffers
    /// reused for every block: no block keeps a lowercase copy of its text,
    /// and a find keystroke allocates no more for a long session than for
    /// its longest block.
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

    /// Select a block by index and scroll it into view. Test-support only:
    /// the app drives selection through the focus/scroll key handlers.
    #[cfg(test)]
    pub fn select_block(&mut self, bi: usize) {
        if bi >= self.blocks.len() {
            return;
        }
        self.selected = Some(bi);
        self.scroll_to_block(bi);
    }

    /// Select a find match: expand folded tools so full output is visible,
    /// then scroll into view.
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
        self.selected = Some(bi);
        self.scroll_to_block(bi);
    }

    /// One-line preview for find UI. Prefer a line containing `query` when
    /// set. The match is located in the search text and only the one line
    /// it names is read back from the block: `to_lowercase` never maps a
    /// char to or from `\n`, so line indices agree between the lowercase
    /// text and the original.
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
        // Lowercasing keeps a char whitespace or not, so the first line with
        // content is the same line in either case.
        let first_content = find
            .text
            .split('\n')
            .position(|l| !l.trim().is_empty());
        let line = first_content
            .and_then(|idx| search_text_line(b, idx))
            .map(|l| preview_text(&l))
            .unwrap_or_default();
        Some(line)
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
            .find(|block| block.kind == BlockKind::Assistant)
            .map(|block| lines_to_plain(&block.raw))
    }

    pub fn has_text_selection(&self) -> bool {
        self.text_selection
            .is_some_and(|selection| !selection.is_empty())
    }

    pub fn clear_text_selection(&mut self) -> bool {
        self.drop_selectables();
        self.text_selection.take().is_some()
    }

    /// Drop the selectable text the last selection built.
    fn drop_selectables(&mut self) {
        for id in std::mem::take(&mut self.selectable_built) {
            if let Ok(bi) = self.blocks.binary_search_by_key(&id, |block| block.id) {
                self.blocks[bi].selectable = None;
            }
        }
    }

    /// Block `bi`'s selectable text, built and recorded on first use.
    fn selectable(&mut self, bi: usize) -> Option<&str> {
        let block = self.blocks.get_mut(bi)?;
        if block.selectable.is_none() {
            self.selectable_built.push(block.id);
        }
        Some(block.selectable())
    }

    pub fn begin_text_selection_at(&mut self, line_idx: usize, x: usize) -> bool {
        // A selection the press leaves in place builds its text again when
        // it is next read.
        self.drop_selectables();
        let Some(point) = self.hit_test(line_idx, x) else {
            return false;
        };
        self.text_selection = Some(Selection::press(point));
        true
    }

    /// Select the word under a double-click.
    pub fn select_word_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::word_bounds)
    }

    /// Select the logical line under a triple-click, even where it wraps.
    pub fn select_line_at(&mut self, line_idx: usize, x: usize) -> bool {
        self.select_range_at(line_idx, x, crate::ui::text::line_bounds)
    }

    fn select_range_at(
        &mut self,
        line_idx: usize,
        x: usize,
        bounds: fn(&str, usize) -> (usize, usize),
    ) -> bool {
        // A press replaces whatever was selected, including with nothing. An
        // empty line has no word and no line to take, and leaving the old
        // highlight standing would make it lie about what a copy carries.
        self.text_selection = None;
        self.drop_selectables();
        let Some(point) = self.hit_test(line_idx, x) else {
            return false;
        };
        // Fall back to what a plain press does, so the gesture still places an
        // anchor a drag can extend from.
        self.text_selection = Some(Selection::press(point));
        let Some(text) = self.selectable(point.block) else {
            return false;
        };
        let (start, end) = bounds(text, point.offset);
        if start >= end {
            return false;
        }
        // Endpoints are inclusive, matching what a copy carries.
        let (lo, hi) = (TextPoint { offset: start, ..point }, TextPoint { offset: end - 1, ..point });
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

    /// The button came up at `(line_idx, x)`: the same extension as a drag
    /// (release-inclusive, so a release whose motion the terminal coalesced
    /// away still reaches its cell), then the drag ends. The origin clamp in
    /// [`Self::update_text_selection_at`] is what keeps a gesture's own
    /// release, which lands back inside the picked range, from shrinking the
    /// word or line to a fragment.
    pub fn end_text_selection_at(&mut self, line_idx: usize, x: usize) {
        self.update_text_selection_at(line_idx, x);
        self.finish_text_selection();
    }

    pub fn finish_text_selection(&mut self) {
        // A click that never moved is not a selection; a word or line
        // gesture is one even at a single character.
        self.text_selection = self.text_selection.filter(|selection| !selection.is_empty());
        if self.text_selection.is_none() {
            self.drop_selectables();
        }
    }

    /// Block and column map of wrapped history line `line_idx`. Rows reach
    /// here from a painted frame, whose blocks are wrapped; the wrap below
    /// serves only callers that address a row no frame has shown.
    fn row(&mut self, line_idx: usize) -> Option<(usize, CachedLineMap)> {
        let (block, li) = self.locate(line_idx)?;
        let (at, row) = self.blocks[block].chunk_row(li);
        if !self.blocks[block].chunk_is_wrapped(at, self.width) {
            let held = self.held_block();
            self.wrap_rows_held(block, li, li + 1, held);
        }
        Some((block, self.blocks[block].wrapped_row(at, row, self.width)?.1?))
    }

    /// A row's text: its slice of the block's selectable text.
    fn row_text(&mut self, block: usize, map: CachedLineMap) -> Option<&str> {
        self.selectable(block)?.get(map.byte_start..map.byte_end)
    }

    fn hit_test(&mut self, line_idx: usize, x: usize) -> Option<TextPoint> {
        let (block, map) = self.row(line_idx)?;
        let text = self.row_text(block, map)?;
        let relative = x.saturating_sub(map.x_offset);
        let offset = map.start + display_column_to_char_offset(text, relative);
        Some(TextPoint {
            block,
            offset: offset.min(map.end),
        })
    }

    /// Highlight columns for an absolute wrapped history line.
    pub fn selection_columns(&mut self, line_idx: usize) -> Option<(usize, usize)> {
        let (start, end) = self.text_selection?.bounds()?;
        let (block, map) = self.row(line_idx)?;
        if block < start.block || block > end.block {
            return None;
        }
        // The same chars selected_text copies: the highlight must cover
        // exactly what a copy would carry.
        let (range_start, range_end) = covered_chars(start, end, block, self.blocks.get(block)?.selectable_chars);
        let text = self.row_text(block, map)?;
        let local_start = range_start.max(map.start).min(map.end);
        let local_end = range_end.min(map.end).max(map.start);
        if local_start >= local_end {
            return None;
        }
        let start_col =
            map.x_offset + char_offset_to_display_column(text, local_start - map.start);
        let end_col =
            map.x_offset + char_offset_to_display_column(text, local_end - map.start);
        Some((start_col, end_col.max(start_col + 1)))
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.text_selection?.bounds()?;
        if start.block >= self.blocks.len() || end.block >= self.blocks.len() {
            return None;
        }
        let mut parts = Vec::new();
        for block_index in start.block..=end.block {
            let block = &self.blocks[block_index];
            let (from, to) = covered_chars(start, end, block_index, block.selectable_chars);
            // A block the selection covers whole may never have been hit or
            // painted, so it has no text built.
            let text = match &block.selectable {
                Some(text) => std::borrow::Cow::Borrowed(text.as_str()),
                None => std::borrow::Cow::Owned(lines_to_plain(block.source_lines())),
            };
            parts.push(slice_block_chars(block, &text, from, to));
        }
        Some(parts.join("\n\n"))
    }

    /// Index of the nearest user block whose start is above `view_start_line`.
    fn sticky_user_block_idx(&mut self, view_start_line: usize) -> Option<usize> {
        let bi = self.locate(view_start_line).map(|(bi, _)| bi).unwrap_or(0);
        // The nearest prompt at or above block `bi` starts above the view
        // unless it is `bi` itself, starting on the view's top row; the one
        // before it then does. No block starts above row 0.
        let above = &self.users[..self.users.partition_point(|&u| u <= bi)];
        above.iter().rev().take(2).copied().find(|&u| self.index.start(u) < view_start_line)
    }

    /// Whether a sticky user header should render for this viewport start.
    pub fn has_sticky_user(&mut self, view_start_line: usize) -> bool {
        self.sticky_user_block_idx(view_start_line).is_some()
    }

    /// First line of the nearest user block above the viewport, borrowed:
    /// the frame paints it in place.
    pub fn sticky_user_line(&mut self, view_start_line: usize) -> Option<&Line<'static>> {
        let i = self.sticky_user_block_idx(view_start_line)?;
        self.blocks[i].source_lines().first()
    }

    /// Test-support oracle for the selection marker `paint_rows` paints.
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

/// A tool card open: its header over the first 80 lines of output. The
/// screen shows output without its escape sequences; the exact bytes stay
/// in `full_output` for copy and export.
fn open_view(compact: &[Line<'static>], output: &str) -> Vec<Line<'static>> {
    let dim = Style::default().fg(theme::DIM);
    let mut lines = vec![compact.first().cloned().unwrap_or_else(|| Line::from("tool"))];
    for line in output.lines().take(80) {
        lines.push(Line::from(Span::styled(format!("  {}", strip_escapes(line)), dim)));
    }
    let total = output.lines().count();
    if total > 80 {
        let more = format!("  … {} more lines", total - 80);
        lines.push(Line::from(Span::styled(more, dim.add_modifier(Modifier::ITALIC))));
    }
    lines
}

fn line_is_blank(l: &Line<'_>) -> bool {
    l.spans.iter().all(|s| s.content.trim().is_empty())
}

/// A renderer-added fence gutter is exactly a line whose FIRST span is the
/// two-character "│ " glyph followed by the code span (markdown::render_line
/// builds fence lines that way). Literal content that merely begins with the
/// same characters arrives as a single span and is never treated as chrome,
/// so the clipboard keeps it.
fn is_rail_line(line: &Line<'static>) -> bool {
    line.spans.len() >= 2 && line.spans[0].content.as_ref() == "│ "
}

/// A fenced block's language label: a gutter line whose one span after the
/// rail is in the label's style (code spans never are). It is chrome as a
/// whole, so the clipboard drops the line and its newline.
fn is_fence_label(line: &Line<'static>) -> bool {
    is_rail_line(line)
        && line.spans.len() == 2
        && line.spans[1].style == crate::ui::markdown::FENCE_LABEL
}

/// Character slice of a block's selectable text, identical to slicing the
/// joined text except that the two gutter characters at the start of a fence
/// line are dropped when the slice covers them. The clipboard carries the
/// code, never the chrome.
fn slice_block_chars(block: &Block, text: &str, from: usize, to: usize) -> String {
    let source = block.source_lines();
    let rails: Vec<bool> = source.iter().map(is_rail_line).collect();
    let labels: Vec<bool> = source.iter().map(is_fence_label).collect();
    let label = |i: usize| labels.get(i).copied().unwrap_or(false);
    let mut out = String::new();
    let mut pos = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            // The separating newline occupies one character position; the
            // one after a label goes with it.
            if pos >= from && pos < to && !label(i - 1) {
                out.push('\n');
            }
            pos += 1;
        }
        let rail = rails.get(i).copied().unwrap_or(false);
        let skip = if label(i) { usize::MAX } else if rail { 2 } else { 0 };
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

/// Full-content copy with renderer chrome (the fence gutter span and a
/// fence's language label) excluded. The clipboard must carry exact bytes:
/// pasting code with a rail character on every line makes the paste useless.
fn copy_text_without_chrome(lines: &[Line<'static>]) -> String {
    let text = |line: &Line<'static>| {
        let spans = line.spans.iter().skip(usize::from(is_rail_line(line)));
        spans.map(|span| span.content.as_ref()).collect::<String>()
    };
    let code = lines.iter().filter(|line| !is_fence_label(line));
    code.map(text).collect::<Vec<_>>().join("\n")
}

fn lines_to_plain(lines: &[Line<'static>]) -> String {
    let mut out = String::new();
    push_plain(&mut out, lines);
    out
}

/// Append the lines' text, a line each, as [`lines_to_plain`] joins it.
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

/// Characters in the text [`lines_to_plain`] joins, counted without
/// joining it.
fn plain_chars(lines: &[Line<'static>]) -> usize {
    let chars: usize = lines
        .iter()
        .flat_map(|line| &line.spans)
        .map(|span| span.content.chars().count())
        .sum();
    chars + lines.len().saturating_sub(1)
}

/// A find query, lowercased once, and the two buffers a scan reuses for
/// every block it reads: one for the block's search text and one for that
/// text lowercased, which only a query or a text that needs it builds.
struct Find {
    needle: String,
    ascii: bool,
    text: String,
    lowered: String,
}

impl Find {
    fn new(query: &str) -> Self {
        let needle = query.to_lowercase();
        Self { ascii: needle.is_ascii(), needle, text: String::new(), lowered: String::new() }
    }

    /// The line of block `b`'s search text where the query first occurs in
    /// it, both lowercased by `to_lowercase`. For an ASCII query, lowering
    /// only the text's ASCII letters, in place, finds the same matches: a
    /// match is then a run of ASCII characters, since lowercasing turns no
    /// other character into ASCII but the two [`lowers_into_ascii`] names.
    /// A text holding either of those, or any other query, is lowercased
    /// whole into the second buffer and searched there. Either way the
    /// first buffer keeps every character whitespace or not, as
    /// [`Transcript::block_preview`] reads it.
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
        Some(text.as_bytes()[..at].iter().filter(|&&byte| byte == b'\n').count())
    }
}

/// The characters outside ASCII that `to_lowercase` turns into ASCII ones:
/// the Kelvin sign into `k`, and a capital I with a dot above into `i`
/// followed by a combining dot.
fn lowers_into_ascii(ch: char) -> bool {
    matches!(ch, '\u{212A}' | '\u{130}')
}

/// Whether `text` holds a character [`lowers_into_ascii`] names. Each
/// one's encoding ends in a byte (`B0`, `AA`) that few other characters'
/// do, so the text is searched for those bytes first, a word at a time,
/// and nearly every text is ruled out at the speed of reading it.
fn lowers_any_into_ascii(text: &str) -> bool {
    let bytes = text.as_bytes();
    (bytes.contains(&0xB0) || bytes.contains(&0xAA)) && text.contains(lowers_into_ascii)
}

/// `text.make_ascii_lowercase()`, eight bytes at a time: the release
/// build optimizes for size, which leaves the standard one a byte at a
/// time, and that pass was the larger part of a find keystroke.
fn lowercase_ascii(text: &mut str) {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    // SAFETY: only the bytes `A` to `Z` change, each into its lowercase
    // letter, so the text stays UTF-8.
    let bytes = unsafe { text.as_bytes_mut() };
    // SAFETY: every bit pattern is a valid u64.
    let (head, words, tail) = unsafe { bytes.align_to_mut::<u64>() };
    head.make_ascii_lowercase();
    for word in words {
        // Per byte: the high bit of `above_z` is set past `Z`, the high bit
        // of `from_a` from `A` on, both counted on the low seven bits, which
        // cannot carry into the next byte; `!word` keeps only ASCII bytes.
        let low = *word & (ONES * 0x7F);
        let above_z = low + ONES * u64::from(0x7F - b'Z');
        let from_a = low + ONES * u64::from(0x80 - b'A');
        let upper = !*word & from_a & !above_z & (ONES * 0x80);
        // The high bit moved down two is the case bit, 0x20.
        *word |= upper >> 2;
    }
    tail.make_ascii_lowercase();
}

/// `text.to_lowercase()`, written into `out` so its buffer is reused.
/// Lowercasing is a character at a time except for a capital sigma, which
/// lowers by the letters around it, so a text holding one is lowercased
/// whole.
fn lowercase_into(text: &str, out: &mut String) {
    out.clear();
    if text.contains('Σ') {
        out.push_str(&text.to_lowercase());
        return;
    }
    out.reserve(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // A run of ASCII is copied and lowered at once, and the rest of the
        // text, if ASCII (`is_ascii` reads a word at a time), as one run.
        let ascii = if rest.is_ascii() {
            rest.len()
        } else {
            rest.bytes().position(|byte| !byte.is_ascii()).unwrap_or(rest.len())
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

/// Line `line_idx` of a block's search text in original case, without
/// rebuilding the whole text: the compact header is at most a couple of
/// lines and the full output is read by reference. Composed exactly like
/// the lowercase cache in `Block::new` / `Block::tool`, which is what
/// keeps line indices between the two in agreement. An output line comes
/// back with the escape sequences the cache left out; `preview_text`
/// drops them.
fn search_text_line(b: &Block, line_idx: usize) -> Option<String> {
    // `split('\n')`, not `.lines()`: indices come from counting `\n` bytes
    // in the cache, and `.lines()` would drop a trailing empty slot.
    match &b.full_output {
        Some(out) => {
            let header = b
                .compact
                .as_ref()
                .map(|c| lines_to_plain(c))
                .unwrap_or_default();
            if header.is_empty() {
                return out.split('\n').nth(line_idx).map(str::to_string);
            }
            // The composed text is `header\nout`, so the header occupies
            // its `\n` count plus one line slots before `out` begins.
            let header_slots = header.matches('\n').count() + 1;
            if line_idx < header_slots {
                header.split('\n').nth(line_idx).map(str::to_string)
            } else {
                out.split('\n').nth(line_idx - header_slots).map(str::to_string)
            }
        }
        None => lines_to_plain(&b.raw)
            .split('\n')
            .nth(line_idx)
            .map(str::to_string),
    }
}

/// A find preview is one clipped line painted without the wrapper (which is
/// what expands tabs): escape sequences go, and a tab reads as one space
/// instead of vanishing between the words it separates.
fn preview_text(line: &str) -> String {
    strip_escapes(line).replace('\t', " ").trim().to_string()
}

/// Span-preserving word wrap. Greedy, breaking at the last space that fits;
/// hard-breaks tokens longer than the width. A tab is drawn as
/// [`TAB_WIDTH`] spaces, since the renderer would drop the tab itself; the
/// column maps still point at the tab, so a copy carries it.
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

/// One grapheme of a line the wrapper splits: where it starts in the line,
/// in chars and bytes, the cells it paints, whether it is whitespace a row
/// may break after, and how it breaks beside another wide character.
#[derive(Clone, Copy)]
struct Unit {
    char_start: usize,
    byte_start: usize,
    width: usize,
    space: bool,
    wide: WideBreak,
}

/// Where the row that starts at unit `start` ends, cutting no further than
/// `limit`, in a row of `avail` cells: at the last break that fits, after a
/// space (not the row's first unit) or between two wide characters that may
/// break (see [`WideBreak`]), or, when none fits, after the last unit that
/// does, and after at least one.
fn next_cut(units: &[Unit], start: usize, limit: usize, avail: usize) -> usize {
    let mut used = 0usize;
    let mut end = start;
    let mut last_break: Option<usize> = None;
    while end < limit {
        let unit = units[end];
        if used + unit.width > avail {
            break;
        }
        if unit.space {
            if end > start {
                last_break = Some(end + 1);
            }
        } else if end + 1 < limit && unit.wide.between(units[end + 1].wide) {
            last_break = Some(end + 1);
        }
        used += unit.width;
        end += 1;
    }
    if end == limit {
        limit
    } else {
        last_break.unwrap_or(end.max(start + 1))
    }
}

/// Call `f` with the graphemes of `text` in order and the byte offset of
/// each, exactly as `text.graphemes(true)` splits it, but a run of ASCII
/// whose every byte is a grapheme of its own handed over whole, so it never
/// meets the segmenter. Between two ASCII bytes there is always a grapheme
/// boundary except inside CR LF: no ASCII character extends, prepends to,
/// or joins another character, and every rule that looks back past one
/// character (emoji sequences, regional indicator pairs, Indic conjuncts)
/// looks back only through non-ASCII characters. So such a boundary splits
/// the text into pieces the segmenter splits the same way on their own, and
/// an ASCII byte with an ASCII byte (or the end) after it is a grapheme by
/// itself.
fn for_each_grapheme(text: &str, mut f: impl FnMut(usize, Grapheme<'_>)) {
    let bytes = text.as_bytes();
    // Whether the boundary between bytes `at - 1` and `at` holds whatever
    // surrounds them.
    let splits = |at: usize| {
        at == bytes.len() || (bytes[at - 1].is_ascii() && bytes[at].is_ascii() && bytes[at - 1..=at] != *b"\r\n")
    };
    let mut at = 0;
    while at < bytes.len() {
        // The ASCII from `at` on, less its last byte where a non-ASCII one
        // follows (it may join it), and cut before a CR LF.
        let ascii = at + ascii_prefix(&bytes[at..]);
        let mut end = if ascii == bytes.len() { ascii } else { ascii.saturating_sub(1).max(at) };
        if let Some(cr) = bytes[at..end].iter().position(|&byte| byte == b'\r').map(|cr| at + cr) {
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

/// Length of the ASCII at the start of `bytes`, found eight bytes at a time.
fn ascii_prefix(bytes: &[u8]) -> usize {
    let mut at = 0;
    for word in bytes.chunks_exact(8) {
        if u64::from_ne_bytes(word.try_into().unwrap_or_default()) & 0x8080_8080_8080_8080 != 0 {
            break;
        }
        at += 8;
    }
    at + bytes[at..].iter().take_while(|byte| byte.is_ascii()).count()
}

/// What [`for_each_grapheme`] hands over.
enum Grapheme<'a> {
    /// ASCII bytes, each a grapheme of its own.
    Ascii(&'a [u8]),
    /// One grapheme.
    Cluster(&'a str),
}

/// [`ascii_cells`] summed over the ASCII `bytes`, eight at a time: the
/// measurement of a long message's lines as it becomes a block spends most
/// of its time here, and byte by byte, in the size-optimized release build,
/// that took about a nanosecond a byte.
fn ascii_run_cells(bytes: &[u8]) -> usize {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH: u64 = ONES << 7;
    // Bytes of `word` (each under 0x80) equal to `byte`: adding 0x7f sets a
    // byte's high bit unless it was zero, and no sum carries into the next.
    let equal = |word: u64, byte: u8| 8 - (((word ^ (ONES * u64::from(byte))) + ONES * 0x7f) & HIGH).count_ones();
    let mut words = bytes.chunks_exact(8);
    let mut cells = 0u32;
    for word in &mut words {
        let word = u64::from_ne_bytes(word.try_into().unwrap_or_default());
        // A byte of 0x20 or more paints one cell, but DEL paints none and a
        // tab paints `TAB_WIDTH`.
        let printable = ((word + ONES * 0x60) & HIGH).count_ones();
        cells += printable - equal(word, 0x7f) + equal(word, b'\t') * TAB_WIDTH as u32;
    }
    let rest: u32 = words.remainder().iter().map(|&byte| ascii_cells(byte) as u32).sum();
    (cells + rest) as usize
}

/// Cells an ASCII character paints: a tab as [`TAB_WIDTH`], a control as
/// none, anything else as one.
fn ascii_cells(byte: u8) -> usize {
    match byte {
        b'\t' => TAB_WIDTH,
        0x20..=0x7e => 1,
        _ => 0,
    }
}

/// Wrap `lines` onto the end of `out` and `maps`, their text starting at
/// `start` (chars, bytes) in the block's selectable text. Each line wraps
/// on its own, so a block can be wrapped a run of lines at a time.
fn wrap_lines_into(
    lines: &[Line<'static>],
    width: u16,
    start: (usize, usize),
    out: &mut Vec<Line<'static>>,
    maps: &mut Vec<Option<CachedLineMap>>,
) {
    let width = width.max(8) as usize;
    // Where this line starts in the joined plain text, in chars and bytes.
    let (mut logical_start, mut logical_byte) = start;
    // Reused across lines: the text of a line of several spans, and the
    // graphemes of a line that is not all ASCII.
    let mut joined = String::new();
    let mut units: Vec<Unit> = Vec::new();
    // The labels of the table being wrapped, where it is wider than the
    // row; none outside a table and where the table fits.
    let mut narrow: Option<Vec<String>> = None;
    for (index, line) in lines.iter().enumerate() {
        let role = table_role(line);
        match role {
            Some(TableRole::Header) => narrow = narrow_table(lines, index, width),
            Some(_) => {}
            None => narrow = None,
        }
        if let (Some(role), Some(labels)) = (role, &narrow) {
            joined.clear();
            for span in &line.spans {
                joined.push_str(&span.content);
            }
            let chars = joined.chars().count();
            let start = (logical_start, logical_byte);
            // A table with no body yet (one still streaming its first row)
            // shows its header's cells, as an unlabeled row.
            let bodiless = || lines.get(index + 2).and_then(|line| table_role(line)) != Some(TableRole::Row);
            if role == TableRole::Row {
                wrap_table_row(line, &joined, labels, width, start, &mut units, out, maps);
            } else if role == TableRole::Header && bodiless() {
                wrap_table_row(line, &joined, &[], width, start, &mut units, out, maps);
            }
            logical_start += chars + 1;
            logical_byte += joined.len() + 1;
            continue;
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
            maps.push(Some(CachedLineMap {
                start: logical_start,
                end: logical_start,
                byte_start: logical_byte,
                byte_end: logical_byte,
                x_offset: 0,
            }));
            logical_start += 1;
            logical_byte += 1;
            continue;
        }
        let indent = hanging_indent(plain, width);
        // A fence line's continuation keeps the rail glyph itself, in the
        // rail's own style, so a wrapped code block still reads as one block
        // at narrow widths instead of dissolving into prose. Rail detection
        // is structural (the renderer's dedicated gutter span), the same
        // rule the copy paths use: literal content that merely begins with
        // the rail characters arrives as a single span and gets the plain
        // space indent like any other line. The rail is non-ASCII, so only
        // the Unicode path below ever sees one.
        let rail = is_rail_line(line);
        let mut cursor = SpanCursor::default();
        let line_chars;
        if plain.is_ascii() {
            // Coding-agent transcripts are overwhelmingly ASCII: a char is
            // a byte, and is measured alone.
            let bytes = plain.as_bytes();
            line_chars = bytes.len();
            let mut start = 0usize;
            let mut first_row = true;
            while start < bytes.len() {
                let avail = if first_row { width } else { width - indent };
                let mut used = 0usize;
                let mut end = start;
                let mut last_space: Option<usize> = None;
                while end < bytes.len() {
                    let byte = bytes[end];
                    let width_here = ascii_cells(byte);
                    if used + width_here > avail {
                        break;
                    }
                    if byte == b' ' || byte == b'\t' {
                        last_space = Some(end);
                    }
                    used += width_here;
                    end += 1;
                }
                let cut = if end == bytes.len() {
                    end
                } else {
                    match last_space {
                        Some(space) if space > start => space + 1,
                        _ => end.max(start + 1),
                    }
                };
                let mut row = rebuild(line, start, cut, &mut cursor);
                if !first_row && indent > 0 {
                    row.spans.insert(0, Span::raw(" ".repeat(indent)));
                }
                out.push(row);
                maps.push(Some(CachedLineMap {
                    start: logical_start + start,
                    end: logical_start + cut,
                    byte_start: logical_byte + start,
                    byte_end: logical_byte + cut,
                    x_offset: if first_row { 0 } else { indent },
                }));
                start = cut;
                first_row = false;
            }
        } else {
            line_chars = line_units(plain, &mut units);
            let chars = line_chars;
            let mut start = 0usize;
            let mut first_row = true;
            while start < units.len() {
                let avail = if first_row { width } else { width - indent };
                let cut = next_cut(&units, start, units.len(), avail);
                let (from_char, from_byte) = (units[start].char_start, units[start].byte_start);
                let (to_char, to_byte) = match units.get(cut) {
                    Some(unit) => (unit.char_start, unit.byte_start),
                    None => (chars, plain.len()),
                };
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
                maps.push(Some(CachedLineMap {
                    start: logical_start + from_char,
                    end: logical_start + to_char,
                    byte_start: logical_byte + from_byte,
                    byte_end: logical_byte + to_byte,
                    x_offset: if first_row { 0 } else { indent },
                }));
                start = cut;
                first_row = false;
            }
        }
        logical_start += line_chars + 1;
        logical_byte += plain.len() + 1;
    }
}

/// The labels of the table whose header is `lines[header]`, its header's
/// cells, when the table is wider than `width`; none when it fits, and it
/// is then wrapped as any other lines are, each in one row.
fn narrow_table(lines: &[Line<'static>], header: usize, width: usize) -> Option<Vec<String>> {
    let rule = lines.get(header + 1).filter(|next| table_role(next) == Some(TableRole::Rule))?;
    let cells = line_cells_seen(rule, &mut SpanCells::default());
    if cells <= width && cells <= TABLE_MAX_CELLS {
        return None;
    }
    let text = lines_to_plain(std::slice::from_ref(&lines[header]));
    Some(table_cells(&lines[header]).into_iter().map(|cell| text[cell].to_string()).collect())
}

/// Wrap a table's body row `line`, whose text is `plain`, as labeled lines
/// for a table wider than `width`: each cell with text on a line of its
/// own after its column's header, the first behind a bullet, a long cell
/// wrapping under its own text. The bullet and labels are chrome, like an
/// indent: each row maps to its cell's text alone, so a selection and a
/// copy carry the row's text as the table holds it.
#[allow(clippy::too_many_arguments)]
fn wrap_table_row(
    line: &Line<'static>,
    plain: &str,
    labels: &[String],
    width: usize,
    (logical_start, logical_byte): (usize, usize),
    units: &mut Vec<Unit>,
    out: &mut Vec<Line<'static>>,
    maps: &mut Vec<Option<CachedLineMap>>,
) {
    let chars = line_units(plain, units);
    let char_at = |unit: usize| units.get(unit).map_or(chars, |unit| unit.char_start);
    let byte_at = |unit: usize| units.get(unit).map_or(plain.len(), |unit| unit.byte_start);
    let map = |from: usize, to: usize, x_offset: usize| {
        Some(CachedLineMap {
            start: logical_start + char_at(from),
            end: logical_start + char_at(to),
            byte_start: logical_byte + byte_at(from),
            byte_end: logical_byte + byte_at(to),
            x_offset,
        })
    };
    let bullet_style = Style::default().fg(theme::ACCENT);
    let label_style = Style::default().fg(theme::DIM);
    let mut cursor = SpanCursor::default();
    let mut first = true;
    for (column, cell) in table_cells(line).into_iter().enumerate() {
        if cell.is_empty() {
            continue;
        }
        let from = units.partition_point(|unit| unit.byte_start < cell.start);
        let to = units.partition_point(|unit| unit.byte_start < cell.end);
        let label = match labels.get(column).filter(|label| !label.is_empty()) {
            Some(label) => format!("{}: ", crate::ui::text::clip(label, width.saturating_sub(4).max(1))),
            None => String::new(),
        };
        let lead = Span::styled(if first { "• " } else { "  " }, bullet_style);
        let prefix = 2 + crate::ui::text::width(&label);
        // A label that would leave a cell that does not fit beside it less
        // than half the row takes a row of its own, and the cell's text
        // goes under the bullet.
        let cell_cells: usize = units[from..to].iter().map(|unit| unit.width).sum();
        let own_row = prefix >= width / 2 && prefix + cell_cells > width;
        let hang = if own_row { 2 } else { prefix };
        let mut chrome = Some(vec![lead, Span::styled(label, label_style)]);
        if own_row {
            out.push(Line::from(chrome.take().unwrap_or_default()));
            maps.push(map(from, from, prefix));
        }
        let mut start = from;
        while start < to {
            let cut = next_cut(units, start, to, width - hang);
            let mut row = rebuild(line, byte_at(start), byte_at(cut), &mut cursor);
            let lead = chrome.take().unwrap_or_else(|| vec![Span::raw(" ".repeat(hang))]);
            row.spans.splice(0..0, lead);
            out.push(row);
            maps.push(map(start, cut, hang));
            start = cut;
        }
        first = false;
    }
    if first {
        // A row whose every cell is empty still shows as one.
        out.push(Line::from(Span::styled("•", bullet_style)));
        maps.push(map(0, 0, 2));
    }
}

/// Fill `units` with the graphemes of `plain`, and return its chars.
fn line_units(plain: &str, units: &mut Vec<Unit>) -> usize {
    units.clear();
    let mut chars = 0usize;
    for_each_grapheme(plain, |byte_start, grapheme| match grapheme {
        Grapheme::Ascii(bytes) => {
            units.extend(bytes.iter().enumerate().map(|(i, &byte)| Unit {
                char_start: chars + i,
                byte_start: byte_start + i,
                width: ascii_cells(byte),
                space: (byte as char).is_whitespace(),
                wide: WideBreak::No,
            }));
            chars += bytes.len();
        }
        Grapheme::Cluster(cluster) => {
            let width = cell_width(cluster);
            units.push(Unit {
                char_start: chars,
                byte_start,
                width,
                space: cluster.chars().all(char::is_whitespace),
                wide: WideBreak::of(cluster, width),
            });
            chars += cluster.chars().count();
        }
    });
    chars
}

/// Continuation indent for a wrapped line: its leading whitespace plus any
/// list marker. Without it the second row of a long bullet starts in the
/// marker column and reads as a separate item. Measured in cells, so a
/// tab-indented line hangs as deep as it is drawn.
fn hanging_indent(text: &str, width: usize) -> usize {
    let rest = text.trim_start_matches([' ', '\t']);
    let leading: usize = text.as_bytes()[..text.len() - rest.len()]
        .iter()
        .map(|&byte| if byte == b'\t' { TAB_WIDTH } else { 1 })
        .sum();
    let mut chars = rest.chars();
    let marker = match (chars.next(), chars.next()) {
        (Some('•' | '-' | '*'), Some(' ')) => 2,
        // The code-fence rail: continuations stay inside the fence column,
        // under the code's own indent, or just inside the rail when that
        // indent would swallow half the line.
        (Some('│'), Some(' ')) => {
            let code: usize = chars
                .as_str()
                .bytes()
                .take_while(|byte| matches!(byte, b' ' | b'\t'))
                .map(|byte| if byte == b'\t' { TAB_WIDTH } else { 1 })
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
    // An indent that swallows half the line would wrap worse than none.
    if indent >= width / 2 {
        0
    } else {
        indent
    }
}

fn decorate_line(kind: BlockKind, mut line: Line<'static>, first: bool) -> (Line<'static>, usize) {
    match kind {
        BlockKind::User => {
            let prefix = if first { "❯ " } else { "  " };
            line.spans.insert(
                0,
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(theme::USER)
                        .add_modifier(Modifier::BOLD),
                ),
            );
            (line, 2)
        }
        BlockKind::Assistant | BlockKind::Tool | BlockKind::System => (line, 0),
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
            Style::default().bg(background),
        ));
    }
    line
}

/// The chars `from..to` of block `block`, `len` chars long, that the
/// selection `start..=end` covers. Inclusive of the character under the
/// release cell: a drag that ends ON the closing brace must copy the brace.
fn covered_chars(start: TextPoint, end: TextPoint, block: usize, len: usize) -> (usize, usize) {
    let from = if block == start.block { start.offset.min(len) } else { 0 };
    let to = if block == end.block { end.offset.saturating_add(1).min(len) } else { len };
    (from, to)
}

fn selection_contains_block(selection: Selection<TextPoint>, block: usize) -> bool {
    let (start, end) = selection.ordered();
    block >= start.block && block <= end.block
}

// Both directions measure a row the way the wrapper drew it (`cell_width`),
// so a tab maps to the cells its spaces fill.
fn display_column_to_char_offset(text: &str, column: usize) -> usize {
    let mut used = 0usize;
    let mut chars = 0usize;
    for grapheme in text.graphemes(true) {
        let width = cell_width(grapheme);
        if used + width > column {
            return chars;
        }
        used += width;
        chars += grapheme.chars().count();
    }
    chars
}

fn char_offset_to_display_column(text: &str, offset: usize) -> usize {
    let byte = text
        .char_indices()
        .nth(offset)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len());
    text[..byte].graphemes(true).map(cell_width).sum()
}

/// Where a line's rows have reached in its spans: the first span that may
/// hold the next row's text, and the byte that span starts at. A line's rows
/// are cut in order, so each starts where the one before stopped, and the
/// spans before it are never read again.
#[derive(Default)]
struct SpanCursor {
    span: usize,
    start: usize,
}

/// The row holding bytes `from..to` of `line`'s text: its spans cut to that
/// range, neighbors of one style joined into one span, and each tab drawn
/// as the spaces it occupies, since the renderer would drop it. `cursor`
/// moves past the spans that end by `from`, so the rows of a line of many
/// spans read each span about once instead of every span before them.
fn rebuild(line: &Line<'static>, from: usize, to: usize, cursor: &mut SpanCursor) -> Line<'static> {
    while line.spans.get(cursor.span).is_some_and(|span| cursor.start + span.content.len() <= from) {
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
            if style.is_some_and(|current| current != span.style) {
                spans.push(Span::styled(std::mem::take(&mut buf), style.unwrap_or_default()));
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
    if let Some(current) = style.filter(|_| !buf.is_empty()) {
        spans.push(Span::styled(buf, current));
    }
    Line::from(spans)
}

#[cfg(test)]
mod wrap_reference;

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic generator, so a failing input can be rebuilt
    /// from its seed.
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

    /// Pieces of text the wrapper must split as the segmenter does: ASCII
    /// words, spaces, tabs and list markers; wide characters; combining
    /// marks after ASCII and after wide characters; emoji with modifiers,
    /// variation selectors and joiners; regional indicator pairs; Hangul
    /// syllables built from jamo; an Arabic prepended mark before ASCII; an
    /// Indic conjunct; controls, CR LF and non-breaking spaces.
    const PIECES: &[&str] = &[
        "a", "word", "x1", " ", " ", "\t", "- ", "* ", "• ", "│ ", "12. ", "3) ", ".", ")", "`", "漢", "かな", "e\u{301}",
        "\u{308}", "漢\u{301}", "\u{200d}", "🦀", "👩\u{200d}💻", "👍\u{1f3fd}", "❤\u{fe0f}", "🇺🇸", "🇫", "\u{1100}\u{1161}\u{11a8}",
        "\u{600}1", "\u{915}\u{94d}\u{937}", "\u{903}", "\r", "\n", "\r\n", "\u{1b}", "\u{0}", "\u{7f}", "\u{a0}", "\u{85}",
        "\u{3000}", "path/to/file.rs:214",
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
            // A fence line, whose rail the wrapper repeats on every row.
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
            let mut lines: Vec<Line<'static>> = (0..1 + rng.below(4)).map(|_| random_line(&mut rng)).collect();
            // Spans seen again, as markdown repeats its bullet and rail.
            lines.extend(lines.clone());
            let measured = LineCells::measure(&lines);
            for (line, &cells) in lines.iter().zip(&measured.cells) {
                assert_eq!(line_cells(line), wrap_reference::line_cells(line), "case {case}: {line:?}");
                assert_eq!(cells as usize, wrap_reference::line_cells(line), "case {case}, measured at push: {line:?}");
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

        // Wider wrap: every block collapses to fewer lines, all indices
        // shift, but the anchor still resolves into the same block.
        t.set_width(120);
        let from_bottom = t.resolve_anchor(anchor);
        assert!(from_bottom >= 1);
        let index = t.len() - from_bottom;
        assert_eq!(t.locate(index).unwrap().0, block);

        // And back: still the same block after a narrow re-wrap.
        t.set_width(24);
        let index = t.len() - t.resolve_anchor(anchor);
        assert_eq!(t.locate(index).unwrap().0, block);
    }

    #[test]
    fn literal_rail_content_wraps_without_fabricated_fence_chrome() {
        let mut t = Transcript::new();
        t.set_width(24);
        // A single-span line that merely begins with the rail characters is
        // content: its continuations get the plain space indent, never an
        // injected rail that would present prose as fenced code.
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
        // A single-span line that merely begins with the same characters as
        // the fence gutter is content, not renderer chrome; the clipboard
        // must keep it intact on both copy paths.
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
        // The language label is chrome too: shown, never copied.
        assert!(text(&t.lines()).iter().any(|row| row == "│ rust"));
        assert_eq!(copied, "Intro.\n\nfn a() -> u32 { 1 }\nfn b() -> u32 { 2 }\n\nOutro.");
    }

    /// A wrapped code line continues under its own indent, inside the rail,
    /// tab or spaces, and falls back to just inside the rail when that indent
    /// would take half the row.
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
        t.push_assistant(crate::ui::markdown::render("```rust\nfn a() -> u32 { 1 }\n```"));
        let li = text(&t.lines())
            .iter()
            .position(|l| l.contains("fn a"))
            .unwrap();

        // Drag from the first code character to the closing brace: the
        // character under the release cell is part of the selection.
        assert!(t.begin_text_selection_at(li, 2));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");

        // Drag from column zero: the fence rail is display chrome and must
        // not reach the clipboard.
        assert!(t.begin_text_selection_at(li, 0));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");

        // Drag from the language label above it: the label is chrome too,
        // and its line goes with it.
        assert!(t.begin_text_selection_at(li - 1, 0));
        assert!(t.update_text_selection_at(li, 20));
        t.finish_text_selection();
        assert_eq!(t.selected_text().unwrap(), "fn a() -> u32 { 1 }");
    }

    /// A terminal double- or triple-click is Down, Up, Down, Up: the second
    /// Down picks the word or line, and the second Up lands back on the
    /// pressed cell. That release must not drag the head to the click point,
    /// or the copy carries a fragment of what the highlight promised.
    #[test]
    fn a_gesture_survives_its_own_release() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        // Double-click on the middle of "beta", release on the same cell.
        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "beta");

        // Triple-click mid-line, release on the same cell.
        assert!(t.select_line_at(0, 7));
        t.end_text_selection_at(0, 7);
        assert_eq!(t.selected_text().unwrap(), "alpha beta gamma");
    }

    /// A selection builds the plain text of the blocks it reaches, which
    /// its highlight and copy read, and frees it when it ends: no block
    /// keeps a copy of its text for a selection that is not there. A
    /// selection that covers a block it never touched copies it just the
    /// same.
    #[test]
    fn a_selection_builds_the_text_it_reads_and_frees_it_when_it_ends() {
        let built = |t: &Transcript| t.blocks.iter().filter(|block| block.selectable.is_some()).count();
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

        // From the first block's last word to the third block's first: the
        // second block, never hit or painted, is copied whole.
        assert!(t.begin_text_selection_at(0, 11));
        t.end_text_selection_at(4, 3);
        assert_eq!(t.selected_text().unwrap(), "gamma\n\ndelta epsilon\n\nzeta");
        assert_eq!(built(&t), 2, "the press dropped the word's text and built the ends' own");

        assert!(t.clear_text_selection());
        assert_eq!(built(&t), 0, "a cleared selection kept the text it built");
        assert!(t.begin_text_selection_at(0, 3));
        t.end_text_selection_at(0, 3);
        assert!(!t.has_text_selection());
        assert_eq!(built(&t), 0, "a click that selected nothing kept the text it built");
    }

    /// A gesture the user then actually drags is a drag: the release cell
    /// joins the selection, exactly like any other drag.
    #[test]
    fn a_dragged_gesture_still_takes_the_release_cell() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        assert!(t.select_word_at(0, 7));
        assert!(t.update_text_selection_at(0, 12));
        t.end_text_selection_at(0, 12);
        // Endpoints are inclusive: the release cell's character comes along.
        assert_eq!(t.selected_text().unwrap(), "beta ga");
    }

    /// A gesture pressed on one cell and released on another is motion even
    /// when the terminal coalesced away every Drag event in between: the
    /// release cell joins the selection exactly as if the drag had been
    /// delivered.
    #[test]
    fn a_coalesced_gesture_drag_still_reaches_the_release_cell() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_assistant(vec![Line::from("alpha beta gamma")]);

        // Word gesture on "beta", release over "gamma" with no Drag events.
        assert!(t.select_word_at(0, 7));
        t.end_text_selection_at(0, 12);
        assert_eq!(t.selected_text().unwrap(), "beta ga");
    }

    /// A drag that wanders away and comes back to the pressed cell releases
    /// into the word the gesture picked, not a fragment of it.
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

    /// A plain press whose motion the terminal coalesced away still selects
    /// press-to-release: with no gesture in play the release cell always
    /// carries the head.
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
        // Dropping the injected indent recovers the original text exactly.
        let rejoined: String = std::iter::once(wrapped[0].clone())
            .chain(wrapped[1..].iter().map(|r| r[2..].to_string()))
            .collect();
        assert_eq!(rejoined, "• alpha beta gamma delta");

        let numbered = text(&wrap_lines(&[Line::from("12. alpha beta gamma delta")], 16));
        assert!(numbered[1].starts_with("    "), "{:?}", numbered[1]);

        // Plain prose keeps flush continuations.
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

    /// The indent shifts continuation rows on screen, so the column map that
    /// drives mouse selection has to shift with them. Without this, clicking
    /// the start of the indented row selects two characters too far in.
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

    /// Double-click in the transcript is how a developer lifts a path out of
    /// tool output; it has to come back whole.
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
        // The highlight covers exactly those columns.
        let (from, to) = t.selection_columns(row).expect("highlight");
        assert_eq!(to - from, "crates/tui/src/app.rs:42".chars().count());
    }

    /// A one-character word survives the release-cell-inclusive endpoint,
    /// which on its own cannot tell it from a click that never moved.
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

    /// Triple-click means the logical line, even where it wraps on screen.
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

    /// Same rule in the transcript: a gesture with nothing to take clears.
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
        assert_eq!(t.selected_text(), None, "stale selection after a blank line");
        assert!(!t.has_text_selection());
    }

    /// A plain click still selects nothing, or every click would copy.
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

    /// What the terminal shows for one wrapped row: the line painted into a
    /// real buffer, trailing blanks trimmed. The renderer drops every control
    /// character it is handed, so this is the oracle for what a span's raw
    /// text cannot tell.
    fn painted(line: &Line<'static>, width: u16) -> String {
        let area = ratatui::layout::Rect::new(0, 0, width, 1);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        buf.set_line(0, 0, line, width);
        let row: String = (0..width).map(|x| buf[(x, 0)].symbol()).collect();
        row.trim_end().to_string()
    }

    /// Tab-indented code in tool output (a Makefile, Go, a `cat` of any
    /// tab-indented file) must keep its indentation on screen, while every
    /// copy path still carries the tab the file holds.
    #[test]
    fn tab_indented_tool_output_renders_indented_and_copies_with_its_tab() {
        let mut t = Transcript::new();
        t.set_width(60);
        let output = "build:\n\tcargo build --release\n";
        t.push_tool(vec![Line::from("✓ Read Makefile")], output.to_string(), true);
        assert!(t.expand_last_tool());
        let lines = t.lines();
        let row = text(&lines)
            .iter()
            .position(|r| r.contains("cargo build"))
            .expect("the recipe line");
        // The two-cell output gutter, then one tab of four cells.
        assert_eq!(painted(&lines[row], 60), "      cargo build --release");

        // A drag from the first cell of the tab (column 2) through the "o"
        // of "cargo" (column 10) copies the tab itself, not the spaces that
        // drew it.
        assert!(t.begin_text_selection_at(row, 2));
        assert!(t.update_text_selection_at(row, 10));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("\tcargo"));
        // And the highlight sits on exactly the cells that were painted.
        assert_eq!(t.selection_columns(row), Some((2, 11)));
        // A press anywhere inside the tab's cells lands on the tab.
        assert!(t.begin_text_selection_at(row, 5));
        assert!(t.update_text_selection_at(row, 6));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("\tc"));

        // The block copy is the exact bytes.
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

    /// A tab-indented line that wraps hangs its continuation under the
    /// code, exactly as a space-indented one does.
    #[test]
    fn a_wrapped_tab_indented_line_hangs_under_its_code() {
        let tabbed = wrap_lines(&[Line::from("\tlet value = first + second + third")], 24);
        let spaced = wrap_lines(&[Line::from("    let value = first + second + third")], 24);
        let painted_rows =
            |rows: &[Line<'static>]| rows.iter().map(|r| painted(r, 24)).collect::<Vec<_>>();
        assert!(tabbed.len() > 1, "expected a wrap");
        assert_eq!(painted_rows(&tabbed), painted_rows(&spaced));
    }

    /// Program output colored for a terminal arrives with its escape
    /// sequences. The renderer drops the ESC byte but paints the rest, so a
    /// red `error` read `[31merror[0m` on screen; the screen shows the text,
    /// and the exact bytes stay available to copy.
    #[test]
    fn colored_tool_output_renders_without_escape_fragments() {
        let mut t = Transcript::new();
        t.set_width(60);
        let output = "\u{1b}[1m\u{1b}[31merror\u{1b}[0m: mismatched types\n\
                      see \u{1b}]8;;https://example.com/e0308\u{7}E0308\u{1b}]8;;\u{1b}\\ for more";
        let compact = crate::ui::tool_card::tool_block("bash", "cargo build", false, output, None);
        // A failure opens on its output.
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
        assert_eq!(rows[1..3], ["  error: mismatched types", "  see E0308 for more"]);
        no_fragments(&rows);

        // Folded, the card keeps the same line as its diagnostic.
        t.select_block(0);
        assert!(t.toggle_fold_selected());
        let rows: Vec<String> = t.lines().iter().map(|l| painted(l, 60)).collect();
        assert_eq!(rows[1], "  error: mismatched types", "{rows:#?}");
        no_fragments(&rows);

        // The find preview paints a line of the output too.
        assert_eq!(
            t.block_preview(0, "for more").as_deref(),
            Some("see E0308 for more")
        );

        // The bytes themselves are untouched: the block copy is exact.
        assert_eq!(t.selected_copy_text().as_deref(), Some(output));
    }

    /// Find matches tool output as the screen shows it. A color code inside
    /// a phrase hid that phrase from find, a query for the hidden `[31m`
    /// matched a block whose preview did not hold it, and an output opening
    /// on a bare color reset previewed as a blank row.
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
        assert_eq!(t.block_preview(0, "fatal").as_deref(), Some("a fatal warning"));

        // Without a header the output's first visible line is the preview.
        let mut bare = Transcript::new();
        bare.set_width(60);
        bare.push_tool(Vec::new(), output.into(), false);
        assert_eq!(bare.block_preview(0, "").as_deref(), Some("error: mismatched types"));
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

    /// Lines that wrap, fit, hang under a marker, carry tabs, wide and
    /// combining graphemes, a cluster split across spans, controls, and
    /// nothing at all.
    fn awkward_lines() -> Vec<Line<'static>> {
        vec![
            Line::from("plain prose that runs well past any narrow width you could pick"),
            Line::from("short"),
            Line::from(""),
            Line::from("• a bullet whose continuation rows hang under the marker text"),
            Line::from("12. a numbered item that also hangs once it wraps around"),
            Line::from("\tindented\twith\ttabs between words that wrap"),
            Line::from("漢字テキストと english mixed 漢字テキスト wraps on wide cells"),
            Line::from(vec![Span::raw("joined e"), Span::raw("\u{301} across spans é é é")]),
            Line::from("e\u{301}e\u{301} 👩\u{200d}💻👩\u{200d}💻 emoji 👩\u{200d}💻 and marks"),
            Line::from("a_single_unbroken_token_far_longer_than_the_row_it_lands_in"),
            Line::from("bell\u{7} and esc\u{1b} controls"),
        ]
    }

    /// Every row of a block, wrapped whole, with its column map.
    fn rows_and_maps(block: &mut Block, width: u16) -> Vec<(Line<'static>, Option<CachedLineMap>)> {
        block.ensure_cache(width);
        block.height = block.wrapped_height();
        (0..block.height)
            .map(|row| {
                let (at, into) = block.chunk_row(row);
                let (line, map) = block.wrapped_row(at, into, width).expect("a block wrapped whole has every row");
                (line.clone(), map)
            })
            .collect()
    }

    /// A long block wrapped a chunk at a time holds exactly the rows and
    /// column maps it holds wrapped whole, at every chunk size and width,
    /// for a prompt (whose first row alone takes the prompt marker) and a
    /// reply, and each chunk's estimate stays at or under its wrap.
    #[test]
    fn a_long_block_wrapped_by_the_chunk_holds_the_rows_a_whole_wrap_makes() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut lines = awkward_lines();
        lines.extend((0..60).map(|_| random_line(&mut rng)));
        lines.extend(awkward_lines());
        for kind in [BlockKind::User, BlockKind::Assistant] {
            set_chunk_lines(None);
            let mut whole = Block::new(kind, lines.clone());
            assert!(whole.chunks.is_none(), "{} lines of under 16 KiB make one chunk", lines.len());
            for size in [1, 2, 3, 7, 40] {
                set_chunk_lines(Some(size));
                for width in [9, 17, 40, 83] {
                    let mut chunked = Block::new(kind, lines.clone());
                    assert_eq!(chunked.chunk_count(), lines.len().div_ceil(size), "{size}-line chunks");
                    let estimate = chunked.measure(width);
                    for chunk in chunked.chunks.as_deref().unwrap_or_default() {
                        assert!(!chunk.is_wrapped_at(width));
                    }
                    let rows = rows_and_maps(&mut chunked, width);
                    assert!(estimate <= rows.len(), "{kind:?} in {size}-line chunks at {width}: {estimate} > {}", rows.len());
                    assert_eq!(rows, rows_and_maps(&mut whole, width), "{kind:?} in {size}-line chunks at {width}");
                    assert_eq!(chunked.measure(width), rows.len(), "a wrapped chunk counts its rows");
                }
            }
        }
        set_chunk_lines(None);
    }

    /// Text written without spaces, such as Japanese, may break between any
    /// two wide characters, though never before a closing mark or a small
    /// kana nor after an opening mark; where a row holds a run of them
    /// after a label, the run starts on that row instead of leaving it
    /// nearly empty. ASCII and mixed text still break only at spaces.
    #[test]
    fn a_run_of_wide_characters_breaks_between_them_and_not_only_before_it() {
        let rows = |source: &str, width: u16| text(&wrap_lines(&[Line::from(source.to_string())], width));
        assert_eq!(
            rows("要約: キャッシュのキーは正規化されたパスから一度だけ作られます。", 20),
            ["要約: キャッシュの", "キーは正規化されたパ", "スから一度だけ作られ", "ます。"],
        );
        // No row starts with a closing mark or a small kana, and none ends
        // with an opening mark.
        assert_eq!(rows("あいうえおかきくけ、こ", 18), ["あいうえおかきく", "け、こ"]);
        assert_eq!(rows("あいうえおかきく「け」", 18), ["あいうえおかきく", "「け」"]);
        assert_eq!(rows("あいうえおかきくっこ", 16), ["あいうえおかき", "くっこ"]);
        // A wide space breaks as a space does: never at a row's start.
        assert_eq!(rows("あいうえおか\u{3000}きく", 12), ["あいうえお", "か\u{3000}きく"]);
        // Mixed and ASCII text break where they did.
        assert_eq!(rows("cache キー builder", 12), ["cache キー ", "builder"]);
        assert_eq!(rows("alpha beta gamma delta", 12), ["alpha beta ", "gamma delta"]);
    }

    /// A rendered table in the transcript: sized never above its wrap and
    /// exactly where it fits, kept whole in one chunk however short the
    /// chunks, and every row's map slicing the text it counts, at widths
    /// where it is drawn as a table and where it reads as labeled lines.
    #[test]
    fn a_table_is_sized_chunked_and_mapped_as_it_wraps() {
        let reply = concat!(
            "Before the table.\n",
            "| File | Size | What changed |\n",
            "|------|-----:|--------------|\n",
            "| `src/cache/key.rs` | 12 KiB | builds the key from the path once |\n",
            "| store.rs | | |\n",
            "| 漢字のファイル名 | 1 KiB | 正規化されたパスから一度だけ作られます |\n",
            "After it.\n",
        );
        let lines = crate::ui::markdown::render(reply);
        set_chunk_lines(None);
        let mut whole = Block::new(BlockKind::Assistant, lines.clone());
        for width in 1..=120 {
            let mut block = Block::new(BlockKind::Assistant, lines.clone());
            let estimate = block.measure(width);
            block.ensure_cache(width);
            let exact = block.wrapped_height();
            assert!(estimate <= exact, "at {width}: {estimate} > {exact}");
            if block.raw_cells.widest as usize <= usize::from(width) {
                assert_eq!(estimate, exact, "at {width}");
            }
            let selectable = lines_to_plain(block.source_lines());
            let chars: Vec<char> = selectable.chars().collect();
            for map in block.cache_maps.iter().flatten() {
                let counted: String = chars[map.start..map.end].iter().collect();
                assert_eq!(&selectable[map.byte_start..map.byte_end], counted, "at {width}");
            }
        }
        for size in [1, 2, 3] {
            set_chunk_lines(Some(size));
            let mut chunked = Block::new(BlockKind::Assistant, lines.clone());
            for chunk in chunked.chunks.as_deref().unwrap_or_default() {
                let role = crate::ui::markdown::table_role(&lines[chunk.line]);
                assert!(!matches!(role, Some(TableRole::Rule | TableRole::Row)), "a chunk starts inside the table");
            }
            for width in [24, 40, 60, 120] {
                assert_eq!(rows_and_maps(&mut chunked, width), rows_and_maps(&mut whole, width), "{size}-line chunks at {width}");
            }
        }
        set_chunk_lines(None);
        // A table wider than the cap is sized below its wrap even at widths
        // past the cap, where it still reads as labeled lines.
        let wide = format!("| a | b |\n|---|---|\n| {} | c |\n| d | e |\n", "x".repeat(TABLE_MAX_CELLS));
        for width in [80, 2_000, u16::MAX] {
            let mut block = Block::new(BlockKind::Assistant, crate::ui::markdown::render(&wide));
            let estimate = block.measure(width);
            block.ensure_cache(width);
            assert!(estimate <= block.wrapped_height(), "at {width}: {estimate} > {}", block.wrapped_height());
            assert!(text(&block.cache).contains(&"• a: d".to_string()), "at {width}");
        }
    }

    /// What each copy path gives for a table and a link: the block's copy,
    /// export and the exit summary's text carry the table as drawn where it
    /// fits (aligned columns under a rule) and a link as its text then its
    /// URL; find matches the cells' text; and a selection over the labeled
    /// lines a narrow table reads as carries the cells' text without the
    /// labels.
    #[test]
    fn a_table_and_a_link_copy_export_and_select_as_their_text() {
        let reply = concat!(
            "See [the notes](https://example.com/notes).\n",
            "| File | Size |\n",
            "|------|-----:|\n",
            "| key.rs | 12 KiB |\n",
            "| store.rs | 4 KiB |\n",
        );
        let table = "File        Size\n────────  ──────\nkey.rs    12 KiB\nstore.rs   4 KiB";
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_assistant(crate::ui::markdown::render(reply));
        let copied = format!("See the notes (https://example.com/notes).\n{table}");
        t.select_block(0);
        assert_eq!(t.selected_copy_text().as_deref(), Some(copied.as_str()));
        assert!(t.export_text().contains(&format!("## assistant\n\n{copied}\n")));
        assert_eq!(t.last_assistant_text().as_deref(), Some(copied.as_str()));
        assert_eq!(t.filter_matches("key.rs    12"), [0]);

        // At 14 columns the table reads as labeled lines.
        t.set_width(14);
        let rows: Vec<String> = text(&t.lines());
        let at = rows.iter().position(|row| row == "• File: key.rs").unwrap_or_else(|| panic!("labeled lines: {rows:?}"));
        // A cell too long to sit beside its label goes under it.
        assert_eq!(rows[at..at + 5], ["• File: key.rs", "  Size: 12 KiB", "• File: ", "  store.rs", "  Size: 4 KiB"]);
        // A drag from the first cell's text to the end of the second's.
        assert!(t.begin_text_selection_at(at, 8));
        assert!(t.update_text_selection_at(at + 1, 13));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("key.rs    12 KiB"));
        // A word under the pointer in a labeled line is the cell's word.
        assert!(t.select_word_at(at + 4, 11));
        assert_eq!(t.selected_text().as_deref(), Some("KiB"));
    }

    /// A long reply in 4-line chunks, the transcript following it.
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

    /// The source line a history row shows, read from the row's own text.
    fn source_line_at(t: &mut Transcript, row: usize) -> Option<usize> {
        let (block, map) = t.row(row)?;
        let text = t.row_text(block, map)?.to_string();
        let full = lines_to_plain(t.blocks[block].source_lines());
        (!text.is_empty()).then(|| full[..map.byte_start].matches('\n').count())
    }

    /// The frame that first shows a long block, and each resize over it,
    /// wrap only the chunks the view reaches, so their cost no longer grows
    /// with the block. The resize anchor finds its chunk again, so a reader
    /// scrolled into the block keeps the same text at the bottom of the
    /// view, where a whole block's anchor landed as many rows into it at the
    /// new width, other text.
    #[test]
    fn a_frame_over_a_long_block_wraps_the_chunks_in_view_and_a_resize_keeps_its_text() {
        // Each line is 80 cells, so a 4-line chunk is 4 rows at 80 columns
        // and 12 at 33: a frame wraps the view's rows and at most two chunks
        // it reaches past them, of a block 2,000 rows long at 80 columns.
        let most = |width: u16| 20 + 2 * 4 * 80usize.div_ceil(usize::from(width));
        let mut t = chunked_transcript(2_000, 80);
        let wrapped = rows_wrapped();
        t.settle_view(20, 0);
        assert!(rows_wrapped() - wrapped <= most(80), "the first frame wrapped {} rows", rows_wrapped() - wrapped);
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
            assert!(frame <= most(width), "a resize to {width} columns wrapped {frame} rows");
            let bottom = t.len() - t.offset();
            let now = source_line_at(&mut t, bottom - 1).expect("the bottom row shows reply text");
            assert!(now.abs_diff(shown) < 4, "at {width} columns the bottom row shows line {now}, not near {shown}");
        }
    }

    /// A painted row names its text by its chunk, so wrapping a chunk above
    /// it in the same block, as a scroll up does, leaves every painted row
    /// naming the text it painted.
    #[test]
    fn painted_rows_keep_their_text_when_a_chunk_above_them_wraps() {
        let mut t = chunked_transcript(400, 50);
        t.scroll_up(300);
        t.settle_view(12, 0);
        let start = t.len() - t.offset() - 12;
        let area = Rect::new(0, 0, 50, 12);
        let mut rows = Vec::new();
        t.paint_rows(&mut Buffer::empty(area), area, start, start + 12, None, &mut rows);
        let text_at = |t: &mut Transcript, row: usize| {
            let (block, map) = t.row(row)?;
            t.row_text(block, map).map(str::to_string)
        };
        let text_of = |t: &mut Transcript, at: Option<RowRef>| {
            let row = t.line_of(at?)?;
            text_at(t, row)
        };
        // What each row painted, read by the row it was painted at.
        let painted: Vec<_> = (start..start + 12).map(|row| text_at(&mut t, row)).collect();
        assert!(painted.iter().all(Option::is_some), "every painted row shows text: {painted:?}");
        let named: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        assert_eq!(named, painted, "a painted row names the text it painted");
        let wrapped = rows_wrapped();
        t.scroll_up(40);
        assert!(rows_wrapped() > wrapped, "the scroll wrapped the chunks above the view");
        let found: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        assert_eq!(found, painted);
    }

    /// A block's estimate never exceeds the rows its wrap produces (the
    /// draw path relies on it to wrap only the blocks in view), and equals
    /// them whenever every line fits.
    #[test]
    fn estimates_never_exceed_the_wrap_and_are_exact_when_lines_fit() {
        for kind in [BlockKind::User, BlockKind::Assistant] {
            for width in 1..=90 {
                let mut block = Block::new(kind, awkward_lines());
                let estimate = block.measure(width);
                block.ensure_cache(width);
                let exact = block.wrapped_height();
                assert!(estimate <= exact, "{kind:?} at {width}: {estimate} > {exact}");
                if block.raw_cells.widest as usize <= usize::from(content_width(kind, width)) {
                    assert_eq!(estimate, exact, "{kind:?} at {width}");
                }
            }
        }
        // Wide enough for every line: the estimate is the wrap.
        let mut block = Block::new(BlockKind::Assistant, awkward_lines());
        let estimate = block.measure(200);
        block.ensure_cache(200);
        assert_eq!(estimate, block.wrapped_height());
    }

    /// Each wrapped row's map names its text as a byte range of the block's
    /// selectable text instead of carrying a copy; that range must hold
    /// exactly the characters its char range counts.
    #[test]
    fn row_maps_slice_exactly_the_text_they_count() {
        for width in [9u16, 13, 24, 40, 200] {
            let mut t = Transcript::new();
            t.set_width(width);
            t.push_user(awkward_lines());
            t.push_assistant(awkward_lines());
            t.push_tool(vec![Line::from("✓ cat notes")], "first\n\tsecond 漢字\n".into(), false);
            t.wrap_all();
            for block in &t.blocks {
                let selectable = lines_to_plain(block.source_lines());
                assert_eq!(selectable.chars().count(), block.selectable_chars, "width {width}");
                let chars: Vec<char> = selectable.chars().collect();
                for map in block.cache_maps.iter().flatten() {
                    let sliced = &selectable[map.byte_start..map.byte_end];
                    let counted: String = chars[map.start..map.end].iter().collect();
                    assert_eq!(sliced, counted, "width {width}");
                }
            }
        }
    }

    /// `paint_rows` paints, row for row, what the cloned viewport lines
    /// paint through a paragraph, the selected block's surface included.
    #[test]
    fn paint_rows_paints_what_the_cloned_lines_paint() {
        use ratatui::widgets::{Paragraph, Widget};
        let mut t = Transcript::new();
        t.set_width(30);
        t.push_user(awkward_lines());
        t.push_assistant(crate::ui::markdown::render("A reply.\n\n```rust\nfn a() {}\n```"));
        t.push_tool(vec![Line::from("✗ bash cargo test")], "error: one\nnote: two".into(), false);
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
                assert_eq!(painted, expected, "rows {start}..{end}, selected {selected:?}");
                // Each painted row is found again at the line it painted.
                let found: Vec<_> =
                    rows.iter().map(|at| at.and_then(|at| t.line_of(at))).collect();
                assert_eq!(found, (start..end).map(Some).collect::<Vec<_>>());
            }
        }
    }

    /// A prompt rejected by a hook is removed from above the notices the
    /// hook already put on screen. Rows painted before the removal must
    /// still name those notices: a row named by the block's index would
    /// name the block that slid into it, so a selection before the next
    /// paint would copy a different notice than the one under the pointer.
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
            t.line_at(line).map(|line| lines_to_plain(std::slice::from_ref(line)))
        };
        let painted: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        let prompt = t.index.start(1)..t.index.start(2);
        assert!(t.pop_last_user());
        let found: Vec<_> = rows.iter().map(|&at| text_of(&mut t, at)).collect();
        // The removed prompt's rows name nothing; every other row still
        // names the text it painted.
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

    /// `[` and `]` jump to the prompt before and after the selection, and the
    /// sticky header names the nearest prompt that starts above the view's
    /// top row, as a walk back through every block would find them: checked
    /// against that walk at every row, with a prompt that starts on the top
    /// row and a view that starts below the history.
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
        let starts: Vec<usize> = (0..t.blocks.len()).map(|i| t.blocks[..i].iter().map(|b| b.height).sum()).collect();
        let total = t.len();
        // Each jump also puts the prompt's last row at the bottom of the view.
        let jump = |t: &mut Transcript, next: bool| {
            if next { t.select_next_user() } else { t.select_prev_user() }
            let i = t.selected().unwrap();
            assert_eq!(t.offset(), total - starts[i] - t.blocks[i].height, "the jump to block {i} left the view");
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
        assert_eq!(t.selected(), Some(7), "with nothing selected, the last prompt");

        for top in 0..total + 3 {
            let block = if top < total { starts.iter().rposition(|&start| start <= top).unwrap() } else { 0 };
            let walked = (0..=block).rev().find(|&i| t.blocks[i].kind == BlockKind::User && starts[i] < top);
            let walked = walked.filter(|_| top > 0);
            assert_eq!(t.has_sticky_user(top), walked.is_some(), "top row {top}");
            let shown = t.sticky_user_line(top).map(|line| line.spans[0].content.to_string());
            let expected = walked.map(|i| t.blocks[i].raw[0].spans[0].content.to_string());
            assert_eq!(shown, expected, "top row {top}");
        }
    }

    /// A resize anchors the content at the view's bottom edge only when
    /// there is history above that edge: none in an empty history, which has
    /// no row to name, and none at the bottom itself.
    #[test]
    fn a_resize_anchor_needs_history_above_the_edge() {
        let mut t = Transcript::new();
        t.set_width(40);
        assert!(t.anchor_at(5).is_none(), "an empty history anchored a row");
        t.push_assistant(vec![Line::from("one")]);
        assert!(t.anchor_at(0).is_none(), "the bottom edge anchored a row");
        assert!(t.anchor_at(1).is_some());
    }

    /// A scroll before any frame has laid out a view wraps nothing: there are
    /// no rows on screen yet to cross.
    #[test]
    fn a_scroll_before_any_frame_wraps_nothing() {
        let mut t = Transcript::new();
        t.set_width(40);
        for i in 0..6 {
            t.push_assistant(vec![Line::from(format!("reply {i}, long enough to wrap onto a second row"))]);
        }
        t.scroll_up(3);
        t.scroll_down(1);
        assert!(t.blocks.iter().all(|block| block.cache.is_empty()), "a scroll with no view wrapped a block");
        assert_eq!(t.offset(), 2);
    }

    /// Nothing wraps before a frame gives the transcript a width, not even
    /// in the eager shape or on a fold: a wrap at no width holds rows no
    /// frame paints, and its count would spend the wrap budget.
    #[test]
    fn nothing_wraps_before_a_frame_gives_the_transcript_a_width() {
        let mut t = Transcript::new();
        t.eager = true;
        t.push_assistant(vec![Line::from("a reply long enough to wrap at any narrow width")]);
        t.push_tool(vec![Line::from("✓ bash")], "line one\nline two".into(), true);
        assert!(t.toggle_fold_at(1));
        assert!(t.blocks.iter().all(|block| block.cache.is_empty()), "a block wrapped with no width");
        assert_eq!(t.wrapped_rows, 0);
    }

    /// The wraps a frame keeps: all of them up to the budget, then the
    /// oldest go first, as few as bring the count back to the budget, and a
    /// block in view goes to the back of the line instead.
    #[test]
    fn wraps_past_the_budget_drop_oldest_first_but_never_in_view() {
        let mut t = Transcript::new();
        t.wrap_budget = Some(10);
        t.set_width(40);
        for i in 0..20 {
            t.push_assistant(vec![Line::from(format!("reply {i}"))]);
        }
        // Twenty blocks of two rows; a view of four rows shows two blocks.
        let show = |t: &mut Transcript, first_block: usize| {
            t.set_offset(40 - 2 * first_block - 4);
            t.settle_view(4, 0);
            (0..20).filter(|&bi| t.blocks[bi].is_wrapped_at(40)).collect::<Vec<_>>()
        };
        assert_eq!(show(&mut t, 0), [0, 1]);
        assert_eq!(show(&mut t, 2), [0, 1, 2, 3]);
        assert_eq!(show(&mut t, 3), [0, 1, 2, 3, 4], "ten rows of wraps, the budget, drop none");
        assert_eq!(show(&mut t, 4), [1, 2, 3, 4, 5], "twelve drop the oldest, and only it");
        assert_eq!(show(&mut t, 0), [0, 1, 3, 4, 5], "block 1 in view stays; block 2 goes");
        assert_eq!(t.dropped_wraps, 2);
        assert_eq!(t.wrapped_rows, 10);
    }

    /// Reading a whole session holds a window of wraps rather than a second
    /// copy of the session: past the budget, the blocks wrapped longest ago
    /// drop their wraps, never a block in view, and keep the heights their
    /// wraps measured, so the total stays exact.
    #[test]
    fn paging_through_history_holds_wraps_to_their_budget() {
        const BUDGET: usize = 120;
        const ROWS: usize = 30;
        // Three 21-column words: estimated at two rows, wrapped at three,
        // so a height that left with its wrap would show in the total.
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
            assert!(t.blocks[first..=last].iter().all(|b| b.is_wrapped_at(40)), "a block in view lost its wrap");
            let in_view: usize = t.blocks[first..=last].iter().map(|b| b.height).sum();
            let held: usize = t.blocks.iter().map(|b| b.cache.len()).sum();
            assert!(held <= BUDGET + in_view, "{held} rows of wraps held at offset {}, budget {BUDGET}", t.offset());
            if t.offset() == 0 {
                break;
            }
            t.scroll_down(ROWS);
        }
        assert!(t.wrapped_rows <= BUDGET, "{} rows of wraps counted, budget {BUDGET}", t.wrapped_rows);
        assert!(t.len() > t.blocks.len() * 5 / 2, "the replies did not wrap past their estimates");
        assert_eq!(t.len(), eager.len(), "a dropped wrap took its exact height with it");
    }

    /// The wrap budget counts exactly the rows the blocks hold, with one
    /// entry a block, however often the blocks in view wrap again: a resize
    /// wraps them again at the new width and a fold toggle wraps its card
    /// again, each in place of the wrap it had, and a removed prompt takes
    /// its wrap with it. Counting the replaced wraps too grew the count by a
    /// view's worth at each resize with the view held still: past the
    /// budget, every frame walked the entries left behind, and every block
    /// leaving the view lost its wrap at once, to be wrapped again on the
    /// way back. The budget here sits just over the 40-row view, so opening
    /// the card, which pushes replies out of the view, drops some of theirs.
    #[test]
    fn wraps_taken_again_in_place_count_only_the_rows_held() {
        let history = || {
            let mut t = Transcript::new();
            t.wrap_budget = Some(50);
            t.set_width(40);
            for i in 0..200 {
                t.push_assistant(vec![Line::from(format!("reply {i}, long enough to wrap onto a second row at forty columns"))]);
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
            assert_eq!(t.wrapped_rows, held, "rows counted against the rows held {when}");
            assert_eq!(t.wraps.len(), holding, "entries against the blocks holding a wrap {when}");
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
        // Two rows up and back, ten times, wraps what it wraps in a history
        // never resized or toggled.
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
        assert_eq!(scroll(&mut t), scroll(&mut history()), "the resizes and toggles cost the scroll its wraps");
        assert!(t.pop_last_user());
        exact(&t, "after the prompt is removed");
    }

    // Release-only diagnostic for the synchronous resize path: re-measuring
    // every block and wrapping the ones a 40-row view shows. It is ignored
    // in normal CI because elapsed-time assertions are machine-dependent.
    // Run with:
    //   cargo test -p openmax --release -- --ignored --nocapture measure_transcript_resize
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
                Line::from("Resize changes wrapping width while preserving the styled source spans."),
                Line::from("Normal streaming and typing should never rebuild this finished prefix."),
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
        // No user left at the end: second pop still finds the first user.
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
        // Folded height is smaller than expanded.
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

        // Folding is a screen concern; the file must not change with it.
        t.selected = Some(2);
        assert!(t.toggle_fold_selected());
        assert_eq!(t.export_text(), exported);
    }

    /// An open tool card shows the first 80 lines of output and counts the
    /// rest on a line after them; exactly 80 lines leave nothing to count.
    #[test]
    fn an_open_tool_card_shows_80_output_lines_and_counts_the_rest() {
        for (lines, tail) in [(80, "  line 80"), (81, "  … 1 more lines"), (95, "  … 15 more lines")] {
            let output: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
            let mut t = Transcript::new();
            t.set_width(80);
            t.push_tool(vec![Line::from("✗ bash cargo test")], output, false);
            let shown = text(&t.lines());
            assert_eq!(shown.len(), 1 + 80 + usize::from(lines > 80) + 1, "{lines} lines of output");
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

    /// Find matches exactly the blocks whose search text, lowercased whole
    /// by `to_lowercase`, contains the lowercased query: what it matched
    /// when every block kept that lowercase copy. The texts hold the
    /// characters that lowercase into ASCII, a capital sigma that lowers
    /// by its neighbours, and characters whose lowercase is longer.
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
        t.push_tool(vec![Line::from("✓ bash")], "\x1b[31mred\x1b[0m K\u{212A}\nnext Line".into(), true);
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
            "k", "K", "kk", "kelvin", "300 k", "i", "is", "İs", "i\u{307}", "\u{307}s", "σ", "ς", "οδος", "οδοσ",
            "σοφια", "Σ ", "ς,", "bς", "bσ", "dσe", "dςe", "σk", "ςk", "ss", "strasse", "ß", "ǆ", "Ǆemal",
            "ledger", "LEDGER", "red", "[31m", "k\nnext", "header\nonly", "output, no", "zzz", " ", "\n",
        ] {
            assert_eq!(t.filter_matches(query), reference(query), "query {query:?}");
        }
    }

    /// Lowercasing ASCII a word at a time changes exactly the bytes the
    /// standard library's byte-at-a-time pass changes, at any alignment.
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

    /// Exactly two characters outside ASCII lowercase into ASCII ones,
    /// which is what lets an ASCII query skip lowercasing every other text;
    /// and lowercasing keeps every character whitespace or not, which is
    /// what lets a preview find the first line with content in the
    /// original text.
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
            assert_eq!(ch.is_whitespace(), lowered.clone().all(char::is_whitespace), "{ch:?}");
        }
        assert_eq!(into_ascii, ['\u{130}', '\u{212A}']);
    }

    /// Find keystroke cost at session scale. Not a correctness test; run with:
    ///   cargo test -p openmax --bin openmax --release -- --ignored --nocapture measure_find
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

        // A naive shape: build and lowercase a new string of every block's
        // text per call.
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

    /// The whole find keystroke at marathon scale: the filter scan plus the
    /// previews the popup rebuilds for its visible rows on every new query.
    /// Not a correctness test; run with:
    ///   cargo test -p openmax --bin openmax --release -- --ignored --nocapture measure_find_keystroke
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

            // A keystroke extending "ledge" to "ledger": filter every block,
            // then rebuild the previews for the popup's visible rows on the
            // fresh query. The popup caps visible rows at 6
            // (scroll_search_lines), so the measure must too.
            let n = 50;
            let t0 = Instant::now();
            for _ in 0..n {
                let matches = std::hint::black_box(t.filter_matches("ledger"));
                for &bi in matches.iter().take(6) {
                    std::hint::black_box(t.block_preview(bi, "ledger"));
                }
            }
            let hit_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            // The no-match keystroke ("zzzq"): the scan still walks every
            // block's text end to end, with no previews after.
            let t0 = Instant::now();
            for _ in 0..n {
                std::hint::black_box(t.filter_matches("zzzq"));
            }
            let miss_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            // A query outside ASCII lowercases every block's text first.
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

    /// The preview must return exactly what the reference implementation
    /// returns: rebuild the full text, lowercase per line,
    /// prefer the first line containing the query, else the first non-empty
    /// line. Includes unicode whose lowercase changes byte lengths.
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
        t.push_assistant(vec![Line::from("first"), Line::from(""), Line::from("  Second Line  ")]);
        t.push_tool(
            vec![Line::from("✓ read_file notes.md")],
            "Header MATCH here\n\n漢字テスト row\ntail line".into(),
            true,
        );
        let texts = [
            TestBlockText("İstanbul Σ ΟΔΟΣ mixed".into()),
            TestBlockText("first\n\n  Second Line  ".into()),
            TestBlockText("✓ read_file notes.md\nHeader MATCH here\n\n漢字テスト row\ntail line".into()),
        ];
        for (bi, text) in texts.iter().enumerate() {
            for query in ["", "istanbul", "σ", "second", "match", "漢字", "tail", "zzz", "  match  "] {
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

            // Oracle: push with width 0 (blocks only), then set_width builds everything.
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

        // Also exercise push_tool against rebuild oracle.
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
        // Viewport starts past the first few blocks.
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

        // More appends (with scroll offset so history stays put) must not break maps.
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
        // Absolute line maps for earlier history stay valid after appends.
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
        // Last history line belongs to a later block.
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
        // User block lines receive the block-selection surface without
        // shifting text geometry.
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
        // Release ON the final 'o': the cell under the cursor is included.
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

        // The offset grew with the arrivals (the scrolled view holds still),
        // so returning to the bottom takes the whole current offset.
        let offset = t.offset();
        assert!(offset > 5, "arrivals below push the offset out");
        t.scroll_down(offset);
        assert_eq!(t.offset(), 0);
        assert_eq!(t.unread(), 0, "reaching the bottom clears the count");

        // A later scroll-up starts from zero; the old count must not
        // resurrect for content the user already saw.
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
        // Release ON the final 'a' of gamma; the release cell is included.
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

    /// A press that has not moved yet selects nothing: no cell is
    /// highlighted and a copy carries nothing, while the anchor waits for a
    /// drag to extend it.
    #[test]
    fn a_plain_press_highlights_and_copies_nothing() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_assistant(vec![Line::from("alpha beta")]);
        assert!(t.begin_text_selection_at(0, 3));
        assert_eq!(t.selection_columns(0), None);
        assert_eq!(t.selected_text(), None);
        // Inclusive of the cell the pointer is on.
        assert!(t.update_text_selection_at(0, 6));
        assert_eq!(t.selected_text().as_deref(), Some("ha b"));
    }

    /// A removal above a word gesture moves the range the gesture picked
    /// with its text, so a drag after it still extends from that word.
    #[test]
    fn a_removal_above_a_word_gesture_moves_the_range_it_extends_from() {
        let mut t = Transcript::new();
        t.set_width(40);
        t.push_user(vec![Line::from("alpha")]);
        t.push_assistant(vec![Line::from("beta")]);
        t.push_user(vec![Line::from("gamma")]);
        t.push_assistant(vec![Line::from("delta epsilon")]);
        let row_of = |t: &mut Transcript, block: usize| {
            (0..t.len()).find(|&row| t.row(row).is_some_and(|(at, _)| at == block)).unwrap()
        };
        let delta = row_of(&mut t, 3);
        assert!(t.select_word_at(delta, 2));
        assert!(t.pop_last_user());
        let delta = row_of(&mut t, 2);
        // A drag that stays inside the word keeps exactly the word.
        assert!(t.update_text_selection_at(delta, 4));
        t.finish_text_selection();
        assert_eq!(t.selected_text().as_deref(), Some("delta"));
    }

    #[test]
    fn folding_a_selected_tool_clears_text_selection() {
        let mut t = Transcript::new();
        t.set_width(60);
        t.push_tool(vec![Line::from("✓ Read file")], "line one\nline two".into(), true);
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

    /// The index owns no lines: what a viewport read returns for an
    /// untouched block IS that block's cached allocation. A fold toggle
    /// elsewhere re-wraps only the toggled block and never re-clones the
    /// session; two live copies of the same text cannot share a heap
    /// address, so any flat-table clone pass fails this deterministically.
    #[test]
    fn fold_toggle_reads_untouched_blocks_from_their_own_cache() {
        let mut t = Transcript::new();
        t.set_width(80);
        t.push_assistant(vec![Line::from(String::from(
            "stable prose that stays where it was put",
        ))]);
        t.push_tool(vec![Line::from("✓ bash")], "line one\nline two".into(), true);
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

    /// Fold-toggle, resize, and append cost at session scale. Not a
    /// correctness test; run with:
    ///   cargo test -p openmax --bin openmax --release -- --ignored --nocapture measure_fold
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

            // Each call alternates unfold/fold on the last tool block; only
            // that block re-wraps, so this isolates the flat-table rebuild.
            let n = 40;
            let t0 = Instant::now();
            for _ in 0..n {
                assert!(t.expand_last_tool());
            }
            let fold_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;

            // A settled resize: every block is re-measured, the view's
            // blocks re-wrap, and the tables rebuild.
            let t0 = Instant::now();
            for w in [110u16, 120, 110, 120] {
                t.set_width(w);
                t.settle_view(40, 0);
            }
            let resize_ms = t0.elapsed().as_secs_f64() * 1e3 / 4.0;

            // Append while clean: the incremental path.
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

