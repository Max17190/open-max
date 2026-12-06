use std::io::{self, Write};

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier};

pub const NO_SCROLL_REGION: &str = "OPENMAX_NO_SCROLL_REGION";

const MIN_CHANGED_ROWS: usize = 2;
// Overhead of SGR reset + DECSTBM + SU/SD + DECSTBM reset, in equivalent cell bytes.
const SCROLL_COST_CELLS: usize = 18;
const SAMPLES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    top: u16,
    bottom: u16,
    rows: u16,
    up: bool,
}

#[derive(Clone, Copy)]
struct Bucket {
    key: u64,
    head: u32,
    epoch: u32,
}

impl Bucket {
    const EMPTY: Self = Self {
        key: 0,
        head: u32::MAX,
        epoch: 0,
    };
}

pub struct ShadowBackend<W: Write> {
    inner: CrosstermBackend<W>,
    shown: Buffer,
    next: Buffer,
    updated: Vec<(u16, u16, u8, bool)>,
    held: Vec<Cell>,
    emit: Vec<(u16, u16)>,
    changed: Vec<u16>,
    verified: Vec<bool>,
    // Rows with multi-codepoint wide graphemes stay unshifted (terminal width ambiguity).
    uncertain: Vec<bool>,
    shown_print: Vec<Option<u64>>,
    next_print: Vec<Option<u64>>,
    votes: Vec<u16>,
    buckets: Vec<Bucket>,
    chain: Vec<u32>,
    plan_epoch: u32,
    blank_print: u64,
    special: bool,
    trusted: bool,
    scrolls: bool,
    #[cfg(unix)]
    tty: Option<std::fs::File>,
    fixed: Option<Size>,
    scrolled: u64,
}

fn refill<T: Clone>(vec: &mut Vec<T>, len: usize, val: T) {
    vec.clear();
    vec.resize(len, val);
}

impl<W: Write> ShadowBackend<W> {
    pub fn new(writer: W) -> Self {
        let scrolls = std::env::var(NO_SCROLL_REGION).map_or(true, |v| v.is_empty() || v == "0");
        let mut backend = Self::bare(writer, None, scrolls);
        #[cfg(unix)]
        {
            backend.tty = std::fs::File::open("/dev/tty").ok();
        }
        let size = backend.size().unwrap_or_default();
        backend.reset(size);
        backend
    }

    #[cfg(test)]
    pub fn fixed(writer: W, size: Size, scrolls: bool) -> Self {
        let mut backend = Self::bare(writer, Some(size), scrolls);
        backend.reset(size);
        backend
    }

    fn bare(writer: W, fixed: Option<Size>, scrolls: bool) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            shown: Buffer::empty(Rect::default()),
            next: Buffer::empty(Rect::default()),
            updated: Vec::new(),
            held: Vec::new(),
            emit: Vec::new(),
            changed: Vec::new(),
            verified: Vec::new(),
            uncertain: Vec::new(),
            shown_print: Vec::new(),
            next_print: Vec::new(),
            votes: Vec::new(),
            buckets: Vec::new(),
            chain: Vec::new(),
            plan_epoch: 0,
            blank_print: 0,
            special: false,
            trusted: false,
            scrolls,
            #[cfg(unix)]
            tty: None,
            fixed,
            scrolled: 0,
        }
    }

    #[cfg(test)]
    pub fn set_size(&mut self, size: Size) {
        self.fixed = Some(size);
    }

    #[cfg(test)]
    pub fn scrolled(&self) -> u64 {
        self.scrolled
    }

    fn reset(&mut self, size: Size) {
        if !self.scrolls {
            return;
        }
        let area = Rect::new(0, 0, size.width, size.height);
        for buffer in [&mut self.shown, &mut self.next] {
            buffer.resize(area);
            buffer.reset();
        }
        let rows = usize::from(size.height);
        refill(&mut self.changed, rows, 0);
        refill(&mut self.verified, rows, false);
        refill(&mut self.uncertain, rows, false);
        refill(&mut self.shown_print, rows, None);
        refill(&mut self.next_print, rows, None);
        refill(&mut self.votes, 2 * rows, 0);
        let cap = (rows * 2).next_power_of_two().max(8);
        refill(&mut self.buckets, cap, Bucket::EMPTY);
        refill(&mut self.chain, rows, u32::MAX);
        self.plan_epoch = 0;
        let blank = vec![Cell::EMPTY; usize::from(size.width)];
        self.blank_print = fingerprint(&blank);
        self.trusted = true;
    }

    #[cfg(unix)]
    fn terminal_size(&self) -> io::Result<Size> {
        use std::os::fd::AsRawFd;
        let fd = self
            .tty
            .as_ref()
            .map_or(libc::STDOUT_FILENO, |tty| tty.as_raw_fd());
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer.
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != -1 {
            return Ok(Size {
                width: size.ws_col,
                height: size.ws_row,
            });
        }
        let (width, height) = crossterm::terminal::size()?;
        Ok(Size { width, height })
    }

    #[cfg(not(unix))]
    fn terminal_size(&self) -> io::Result<Size> {
        let (width, height) = crossterm::terminal::size()?;
        Ok(Size { width, height })
    }

    fn write(&mut self, shifted: bool) -> io::Result<()> {
        let (next, width) = (&self.next, usize::from(self.next.area.width));
        let mut held = self.held.iter();
        let cell = |x: u16, y: u16| &next.content[usize::from(y) * width + usize::from(x)];
        if shifted {
            return self
                .inner
                .draw(self.emit.iter().map(|&(x, y)| (x, y, cell(x, y))));
        }
        self.inner
            .draw(self.updated.iter().filter_map(|&(x, y, _, kept)| {
                if kept {
                    held.next().map(|kept| (x, y, kept))
                } else {
                    Some((x, y, cell(x, y)))
                }
            }))
    }

    fn plan(&mut self) -> Option<Shift> {
        let rows = self.changed.len();
        if self.special || self.changed.iter().filter(|&&c| c > 0).count() < MIN_CHANGED_ROWS {
            return None;
        }
        for r in 0..rows {
            if self.changed[r] > 0 {
                self.next_print[r] = Some(fingerprint(row(&self.next, r)));
            }
            if self.shown_print[r].is_none() {
                self.shown_print[r] = Some(fingerprint(row(&self.shown, r)));
            }
        }
        // Index non-blank `shown` rows by fingerprint in an epoch-stamped open-addressed table so
        // voting runs in O(rows) instead of O(rows^2), preserving exact counts for duplicate rows.
        self.plan_epoch = self.plan_epoch.wrapping_add(1);
        if self.plan_epoch == 0 {
            self.plan_epoch = 1;
            for bucket in &mut self.buckets {
                bucket.epoch = 0;
            }
        }
        let epoch = self.plan_epoch;
        let mask = self.buckets.len() - 1;
        let hash = |p: u64| ((p ^ (p >> 32)) as usize) & mask;
        for s in 0..rows {
            let Some(p) = self.shown_print[s] else {
                continue;
            };
            if p == self.blank_print {
                continue;
            }
            let mut slot = hash(p);
            loop {
                let bucket = &mut self.buckets[slot];
                if bucket.epoch != epoch {
                    bucket.epoch = epoch;
                    bucket.key = p;
                    bucket.head = s as u32;
                    self.chain[s] = u32::MAX;
                    break;
                }
                if bucket.key == p {
                    self.chain[s] = bucket.head;
                    bucket.head = s as u32;
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        // votes[rows + d] counts changed non-blank rows where shown[r + d] matches next[r].
        self.votes.fill(0);
        for r in 0..rows {
            if self.changed[r] == 0 {
                continue;
            }
            let Some(p) = self.next_print[r] else {
                continue;
            };
            if p == self.blank_print {
                continue;
            }
            let mut slot = hash(p);
            loop {
                let bucket = &self.buckets[slot];
                if bucket.epoch != epoch {
                    break;
                }
                if bucket.key == p {
                    let mut cur = bucket.head;
                    while cur != u32::MAX {
                        let s = cur as usize;
                        if s != r {
                            self.votes[rows + s - r] += 1;
                        }
                        cur = self.chain[s];
                    }
                    break;
                }
                slot = (slot + 1) & mask;
            }
        }
        // Match max_by_key((votes, Reverse(|d|))) where later -d wins ties against +d.
        let mut best_votes = 1u16;
        let mut distance = 0isize;
        for d in 1..rows {
            let pos = self.votes[rows + d];
            let neg = self.votes[rows - d];
            if neg >= pos {
                if neg > best_votes {
                    best_votes = neg;
                    distance = -(d as isize);
                }
            } else if pos > best_votes {
                best_votes = pos;
                distance = d as isize;
            }
        }
        if distance == 0 {
            return None;
        }

        let print_of = |r: usize| {
            if self.changed[r] > 0 {
                self.next_print[r]
            } else {
                self.shown_print[r]
            }
        };
        let targets = if distance > 0 {
            0..rows - distance as usize
        } else {
            distance.unsigned_abs()..rows
        };
        let (mut best, mut run, mut run_from, mut band) = (0i32, 0i32, targets.start, None);
        for r in targets {
            let source = (r as isize + distance) as usize;
            if self.uncertain[source] {
                run = 0;
                continue;
            }
            let matched = print_of(r) == self.shown_print[source];
            let score = match (matched, self.changed[r] > 0) {
                (true, true) => 1,
                (false, false) => -1,
                _ => 0,
            };
            if run <= 0 {
                (run, run_from) = (0, r);
            }
            run += score;
            if run > best {
                (best, band) = (run, Some((run_from, r)));
            }
        }
        let (first, last) = band?;
        let moved = distance.unsigned_abs();
        let (top, bottom) = if distance > 0 {
            (first, last + moved)
        } else {
            (first - moved, last)
        };
        let without: usize = self.changed[top..=bottom]
            .iter()
            .map(|&c| usize::from(c))
            .sum();
        if without <= SCROLL_COST_CELLS {
            return None;
        }

        let blank = Cell::EMPTY;
        let mut with = 0;
        for r in top..=bottom {
            let target = row(&self.next, r);
            let source = r as isize + distance;
            let differing = if (top as isize..=bottom as isize).contains(&source) {
                target
                    .iter()
                    .zip(row(&self.shown, source as usize))
                    .filter(|(a, b)| !same(a, b))
                    .count()
            } else {
                target.iter().filter(|cell| !same(cell, &blank)).count()
            };
            self.verified[r] = differing == 0;
            if differing > 0 && target.iter().any(ambiguous) {
                return None;
            }
            with += differing;
        }
        (with + SCROLL_COST_CELLS < without).then_some(Shift {
            top: top as u16,
            bottom: bottom as u16,
            rows: moved as u16,
            up: distance > 0,
        })
    }

    fn scroll(&mut self, shift: Shift) -> io::Result<()> {
        let Shift {
            top,
            bottom,
            rows,
            up,
        } = shift;
        // Reset SGR before scroll so cleared rows inherit default bg; reset margins after.
        write!(
            self.inner,
            "\x1b[0m\x1b[{};{}r\x1b[{}{}\x1b[r",
            top + 1,
            bottom + 1,
            rows,
            if up { 'S' } else { 'T' }
        )?;
        let width = usize::from(self.shown.area.width);
        let band =
            &mut self.shown.content[usize::from(top) * width..(usize::from(bottom) + 1) * width];
        let moved = usize::from(rows) * width;
        let cleared = if up {
            band.rotate_left(moved);
            band.len() - moved..band.len()
        } else {
            band.rotate_right(moved);
            0..moved
        };
        band[cleared].fill(Cell::EMPTY);
        self.scrolled += 1;
        self.emit.clear();
        let split = |y: u16| self.updated.partition_point(|&(_, at, _, _)| at < y);
        let (above, below) = (split(top), split(bottom + 1));
        self.emit
            .extend(self.updated[..above].iter().map(|&(x, y, _, _)| (x, y)));
        for r in usize::from(top)..=usize::from(bottom) {
            if !self.verified[r] {
                diff_row(
                    row(&self.shown, r),
                    row(&self.next, r),
                    r as u16,
                    &mut self.emit,
                );
            }
        }
        self.emit
            .extend(self.updated[below..].iter().map(|&(x, y, _, _)| (x, y)));
        Ok(())
    }

    fn settle(&mut self, shift: Option<Shift>) {
        let width = usize::from(self.next.area.width);
        let banded = |r: usize| {
            shift.is_some_and(|s| (usize::from(s.top)..=usize::from(s.bottom)).contains(&r))
        };
        if !self.special {
            let (mut pending_start, mut pending_end) = (0usize, 0usize);
            for &(x, y, cells, _) in &self.updated {
                let (x, r) = (usize::from(x), usize::from(y));
                if banded(r) {
                    continue;
                }
                let at = r * width;
                let cells = usize::from(cells).max(1);
                let start = at + x.saturating_sub(1);
                let end = at + (x + cells + 1).min(width);
                if pending_start < pending_end && start <= pending_end && end >= pending_start {
                    pending_start = pending_start.min(start);
                    pending_end = pending_end.max(end);
                } else {
                    if pending_start < pending_end {
                        self.shown.content[pending_start..pending_end]
                            .clone_from_slice(&self.next.content[pending_start..pending_end]);
                    }
                    pending_start = start;
                    pending_end = end;
                }
            }
            if pending_start < pending_end {
                self.shown.content[pending_start..pending_end]
                    .clone_from_slice(&self.next.content[pending_start..pending_end]);
            }
        }
        for r in 0..self.changed.len() {
            if (banded(r) && !self.verified[r]) || (self.special && self.changed[r] > 0) {
                let row = r * width..(r + 1) * width;
                self.shown.content[row.clone()].clone_from_slice(&self.next.content[row]);
            }
            if banded(r) {
                self.uncertain[r] = false;
            }
            if self.changed[r] > 0 {
                self.shown_print[r] = self.next_print[r].take();
                self.changed[r] = 0;
            }
            self.verified[r] = false;
        }
        self.special = false;
    }
}

#[inline(always)]
fn same(a: &Cell, b: &Cell) -> bool {
    #[allow(deprecated)]
    let flags = a.skip == b.skip && a.diff_option == b.diff_option;
    a.fg == b.fg
        && a.bg == b.bg
        && a.modifier == b.modifier
        && a.underline_color == b.underline_color
        && flags
        && same_symbol(a.symbol().as_bytes(), b.symbol().as_bytes())
}

#[inline(always)]
fn same_symbol(a: &[u8], b: &[u8]) -> bool {
    match (a, b) {
        ([a], [b]) => a == b,
        _ => a == b,
    }
}

fn ambiguous(cell: &Cell) -> bool {
    let symbol = cell.symbol();
    symbol.len() > 4 && symbol.chars().nth(1).is_some() && cell_width(cell) > 1
}

fn cell_width(cell: &Cell) -> u16 {
    if cell.symbol().len() > 1 {
        cell.cell_width()
    } else {
        1
    }
}

fn write_cell(row: &mut [Cell], x: usize, cells: usize, cell: &Cell) {
    for at in x..x + cells {
        if at > 0 && cell_width(&row[at - 1]) > 1 {
            row[at - 1] = Cell::EMPTY;
        }
        if at + 1 < row.len() && cell_width(&row[at]) > 1 {
            row[at + 1] = Cell::EMPTY;
        }
    }
    row[x].clone_from(cell);
    row[x + 1..x + cells].fill(Cell::EMPTY);
}

fn row(buffer: &Buffer, r: usize) -> &[Cell] {
    let width = usize::from(buffer.area.width);
    &buffer.content[r * width..(r + 1) * width]
}

const VISIBLE_ON_BLANK: Modifier = Modifier::REVERSED
    .union(Modifier::UNDERLINED)
    .union(Modifier::SLOW_BLINK)
    .union(Modifier::RAPID_BLINK)
    .union(Modifier::CROSSED_OUT);

// Matches ratatui BufferDiff trailing-cell rules for variation selectors and erased wide chars.
fn diff_row(prev: &[Cell], next: &[Cell], y: u16, out: &mut Vec<(u16, u16)>) {
    let len = next.len();
    let mut pos = 0;
    while pos < len {
        let i = pos;
        pos += 1;
        let (current, previous) = (&next[i], &prev[i]);
        if same(current, previous) {
            pos += usize::from(cell_width(current)).saturating_sub(1);
            continue;
        }
        out.push((i as u16, y));
        let width = usize::from(cell_width(current));
        let previous_width = usize::from(cell_width(previous));
        let (end, force) = if width > 1 && current.symbol().contains('\u{FE0F}') {
            ((i + width).min(len), false)
        } else if width > 1 {
            pos += width - 1;
            continue;
        } else if previous_width > width
            && (previous.bg != Color::Reset || previous.modifier.intersects(VISIBLE_ON_BLANK))
        {
            ((i + previous_width).min(len), true)
        } else {
            continue;
        };
        let (mut j, mut end) = (i + 1, end);
        while j < end {
            let at = j;
            j += usize::from(cell_width(&next[at]).max(1));
            end = end.max(j).min(len);
            if force || prev[at].symbol() != next[at].symbol() {
                out.push((at as u16, y));
            }
        }
        pos = end;
    }
}

fn fingerprint(row: &[Cell]) -> u64 {
    let mut print = row.len() as u64;
    let step = row.len().div_ceil(SAMPLES).max(1);
    for cell in row.iter().step_by(step) {
        let symbol = cell.symbol().as_bytes();
        let mut head = symbol.len() as u64;
        for &byte in symbol.iter().take(7) {
            head = head << 8 | u64::from(byte);
        }
        print = print.rotate_left(23) ^ head;
        let style = color_bits(cell.fg)
            ^ color_bits(cell.bg).rotate_left(26)
            ^ color_bits(cell.underline_color).rotate_left(52);
        print = print.rotate_left(23) ^ (style ^ u64::from(cell.modifier.bits()) << 40);
    }
    print.wrapping_mul(0x51_7c_c1_b7_27_22_0a_95)
}

#[inline(always)]
fn color_bits(color: Color) -> u64 {
    match color {
        Color::Rgb(r, g, b) => 1 << 25 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b),
        Color::Indexed(n) => 1 << 24 | u64::from(n),
        named => {
            let code = match named {
                Color::Reset => 0,
                Color::Black => 1,
                Color::Red => 2,
                Color::Green => 3,
                Color::Yellow => 4,
                Color::Blue => 5,
                Color::Magenta => 6,
                Color::Cyan => 7,
                Color::Gray => 8,
                Color::DarkGray => 9,
                Color::LightRed => 10,
                Color::LightGreen => 11,
                Color::LightYellow => 12,
                Color::LightBlue => 13,
                Color::LightMagenta => 14,
                Color::LightCyan => 15,
                Color::White => 16,
                Color::Rgb(..) | Color::Indexed(_) => unreachable!(),
            };
            1 << 23 | code
        }
    }
}

impl<W: Write> Write for ShadowBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.inner)
    }
}

impl<W: Write> Backend for ShadowBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        if !self.scrolls || !self.trusted {
            return self.inner.draw(content);
        }
        let (width, height) = (self.next.area.width, self.next.area.height);
        self.updated.clear();
        self.held.clear();
        // Track crossterm's implicit cursor advance across adjacent wide cells.
        let mut cursor: Option<(u16, u16, u16)> = None;
        let (mut lost, mut drifted) = (false, false);
        for (x, y, cell) in content {
            if x >= width || y >= height {
                self.updated.push((x, y, 1, true));
                self.held.push(cell.clone());
                lost = true;
                continue;
            }
            #[allow(deprecated)]
            let special = cell.skip || cell.diff_option != CellDiffOption::None;
            let column = match cursor {
                Some((last_x, last_y, at)) if x == last_x + 1 && y == last_y => at,
                _ => x,
            };
            let symbol = cell.symbol();
            let cells = if symbol.len() > 1 {
                cell.cell_width().max(1)
            } else {
                1
            };
            cursor = Some((x, y, column.saturating_add(cells)));
            drifted |= column != x;
            self.special |= special || drifted;
            if drifted || (symbol.len() > 4 && cells > 1 && ambiguous(cell)) {
                self.uncertain[usize::from(y)] = true;
            }
            self.updated
                .push((x, y, cells.min(u16::from(u8::MAX)) as u8, drifted));
            if drifted {
                self.held.push(cell.clone());
            }
            if column + cells > width {
                lost = true;
                continue;
            }
            let row = usize::from(y) * usize::from(width);
            write_cell(
                &mut self.next.content[row..row + usize::from(width)],
                usize::from(column),
                usize::from(cells),
                cell,
            );
            self.changed[usize::from(y)] += 1;
        }
        if lost {
            self.trusted = false;
            return self.write(false);
        }
        let shift = self.plan();
        if let Some(shift) = shift {
            self.scroll(shift)?;
        }
        self.write(shift.is_some())?;
        self.settle(shift);
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.trusted = false;
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)?;
        match clear_type {
            ClearType::All => match self.size() {
                Ok(size) => self.reset(size),
                Err(_) => self.trusted = false,
            },
            _ => self.trusted = false,
        }
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        match self.fixed {
            Some(size) => Ok(size),
            None => self.terminal_size(),
        }
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Rect, Size};
    use ratatui::style::{Color, Modifier, Style};
    use ratatui::text::{Line, Span};
    use ratatui::widgets::{Block, Borders, Clear, Widget};

    use super::ShadowBackend;
    use crate::ui::screen_model::{Rig, Sink};

    #[derive(Clone)]
    struct Convo {
        lines: Vec<Line<'static>>,
        offset: usize,
        popup: bool,
        selection: Option<(u16, u16)>,
        tick: usize,
        emoji: bool,
    }

    fn line(n: usize, emoji: bool) -> Line<'static> {
        match n % 6 {
            0 => Line::from(vec![
                Span::styled("❯ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("prompt {n}: fix the refund path"),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ]),
            1 => Line::from(format!(
                "  Step {n}: the refund path subtracts each refund twice when the ledger closes."
            )),
            2 => Line::from(vec![
                Span::raw("  - "),
                Span::styled("reconcile_day", Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(" returns the gross amount {n}"),
                    Style::default().add_modifier(Modifier::ITALIC),
                ),
            ]),
            3 => Line::from(Span::styled(
                format!("    let value_{n} = compute(input).unwrap_or_default();"),
                Style::default()
                    .bg(Color::Rgb(30, 30, 40))
                    .fg(Color::Indexed(180)),
            )),
            4 if emoji => Line::from(format!(
                "  Wide: 漢字かな交じり文 {n} and 🦀🦀, ❤️ and 👩‍💻 then a path crates/ledger/src/close.rs:{n}"
            )),
            4 => Line::from(format!(
                "  Wide: 漢字かな交じり文 {n} and 🦀🦀 then a path crates/ledger/src/close.rs:{n}"
            )),
            _ => Line::from(Span::styled(
                format!("  ✓ test refund_{n} ... ok"),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::DIM),
            )),
        }
    }

    impl Convo {
        fn new(lines: usize) -> Self {
            Self::with_emoji(lines, false)
        }

        fn with_emoji(lines: usize, emoji: bool) -> Self {
            let lines = (0..lines).map(|n| line(n, emoji)).collect();
            Convo {
                lines,
                offset: 0,
                popup: false,
                selection: None,
                tick: 0,
                emoji,
            }
        }

        fn band(area: Rect) -> std::ops::Range<u16> {
            1..area.height.saturating_sub(4)
        }

        fn append(&mut self, rows: usize) {
            for _ in 0..rows {
                self.lines.push(line(self.lines.len(), self.emoji));
            }
            if self.offset > 0 {
                self.offset += rows;
            }
        }

        fn scroll(&mut self, rows: isize, area: Rect) {
            let visible = Self::band(area).len();
            let most = self.lines.len().saturating_sub(visible);
            self.offset = (self.offset as isize + rows).clamp(0, most as isize) as usize;
        }

        fn paint(&self, buf: &mut Buffer) {
            let area = buf.area;
            let (w, h) = (area.width, area.height);
            buf.set_string(
                0,
                0,
                "~/work/ledger · openmax",
                Style::default().fg(Color::DarkGray),
            );
            let band = Self::band(area);
            let visible = band.len();
            let end = self.lines.len() - self.offset.min(self.lines.len());
            let start = end.saturating_sub(visible);
            let pad = visible - (end - start);
            for (i, line) in self.lines[start..end].iter().enumerate() {
                let y = band.start + (pad + i) as u16;
                buf.set_line(0, y, line, w - 1);
                if let Some((from, to)) = self.selection {
                    if (from..=to).contains(&(y - band.start)) {
                        buf.set_style(
                            Rect::new(0, y, w - 1, 1),
                            Style::default().bg(Color::DarkGray),
                        );
                    }
                }
            }
            if self.lines.len() > visible {
                let most = self.lines.len() - visible;
                let marker = (most - self.offset.min(most)) * (visible - 1) / most;
                buf.set_string(
                    w - 1,
                    band.start + marker as u16,
                    "▐",
                    Style::default().fg(Color::DarkGray),
                );
            }
            let status = format!(
                "⠋ streaming {}s · {} tok/s  esc to stop",
                self.tick / 10,
                480 + self.tick % 40
            );
            buf.set_string(0, h - 4, status, Style::default().fg(Color::Yellow));
            let composer = Rect::new(0, h - 3, w, 3);
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .render(composer, buf);
            buf.set_string(2, h - 2, "draft", Style::default());
            if self.popup {
                let popup = Rect::new(2, h.saturating_sub(12), w.min(40) - 4, 8);
                Clear.render(popup, buf);
                Block::default()
                    .borders(Borders::ALL)
                    .title("/commands")
                    .render(popup, buf);
                for (i, item) in ["/help", "/model", "/resume", "/usage", "/new", "/gate"]
                    .iter()
                    .enumerate()
                {
                    buf.set_string(
                        popup.x + 2,
                        popup.y + 1 + i as u16,
                        item,
                        Style::default().add_modifier(Modifier::REVERSED),
                    );
                }
            }
        }
    }

    #[test]
    fn the_screen_equals_the_frame_after_every_kind_of_frame() {
        let mut rig = Rig::new(Size::new(120, 40), true);
        let mut convo = Convo::new(200);
        let area = |rig: &Rig| Rect::new(0, 0, rig.size.width, rig.size.height);
        rig.frame("the first frame", |f| convo.paint(f.buffer_mut()));
        for step in 0..30 {
            convo.tick += 1;
            let last = convo.lines.len() - 1;
            if step % 3 == 2 {
                convo.append(1);
            } else {
                convo.lines[last].spans.push(Span::raw(" tok"));
            }
            rig.frame("a streamed token", |f| convo.paint(f.buffer_mut()));
        }
        let before = rig.scrolled_frames;
        for _ in 0..10 {
            convo.append(1);
            let bytes = rig.frame("an appended row", |f| convo.paint(f.buffer_mut()));
            assert!(bytes < 600, "an appended row wrote {bytes} bytes");
        }
        assert_eq!(
            rig.scrolled_frames - before,
            10,
            "every appended row scrolls"
        );
        let frame = String::from_utf8_lossy(&rig.last).into_owned();
        assert!(
            frame.starts_with("\x1b[0m\x1b[2;36r\x1b[1S\x1b[r\x1b["),
            "an appended row's frame: {frame:?}"
        );
        for (rows, what) in [
            (3, "a wheel step up"),
            (-3, "a wheel step down"),
            (1, "a row up"),
            (-1, "a row down"),
        ] {
            for _ in 0..8 {
                let before = rig.scrolled_frames;
                convo.scroll(rows, area(&rig));
                rig.frame(what, |f| convo.paint(f.buffer_mut()));
                assert_eq!(rig.scrolled_frames - before, 1, "{what} scrolls");
            }
        }
        for rows in [17, 17, -17, -34, 17] {
            convo.scroll(rows, area(&rig));
            rig.frame("a page jump", |f| convo.paint(f.buffer_mut()));
        }
        convo.popup = true;
        rig.frame("a popup opening", |f| convo.paint(f.buffer_mut()));
        convo.scroll(3, area(&rig));
        rig.frame("a wheel step under the popup", |f| {
            convo.paint(f.buffer_mut())
        });
        convo.append(2);
        rig.frame("rows appended under the popup", |f| {
            convo.paint(f.buffer_mut())
        });
        convo.popup = false;
        rig.frame("the popup closing", |f| convo.paint(f.buffer_mut()));
        for selection in [Some((4, 9)), Some((5, 10)), None] {
            convo.selection = selection;
            rig.frame("a selection", |f| convo.paint(f.buffer_mut()));
            convo.scroll(-1, area(&rig));
            rig.frame("a wheel step under a selection", |f| {
                convo.paint(f.buffer_mut())
            });
        }
        for size in [Size::new(80, 24), Size::new(60, 24), Size::new(120, 40)] {
            rig.resize(size);
            rig.frame("a resize", |f| convo.paint(f.buffer_mut()));
            convo.append(1);
            rig.frame("an appended row after a resize", |f| {
                convo.paint(f.buffer_mut())
            });
            convo.scroll(3, area(&rig));
            rig.frame("a wheel step after a resize", |f| {
                convo.paint(f.buffer_mut())
            });
        }
        assert!(
            rig.shadow_bytes * 3 < rig.plain_bytes,
            "{} bytes with scrolls, {} without",
            rig.shadow_bytes,
            rig.plain_bytes
        );
    }

    #[test]
    fn the_screen_equals_the_frame_over_random_frames() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let sizes = [Size::new(60, 24), Size::new(80, 24), Size::new(120, 40)];
        for (scrolls, emoji, steps) in [(true, false, 400), (false, false, 150), (true, true, 300)]
        {
            for run in 0..3 {
                let mut rig = Rig::new(sizes[run], scrolls);
                rig.inexact_allowed = true;
                let mut convo = Convo::with_emoji(next(120) as usize, emoji);
                for step in 0..steps {
                    let area = Rect::new(0, 0, rig.size.width, rig.size.height);
                    let what = match next(16) {
                        0..=4 => {
                            convo.append(1 + next(3) as usize);
                            "rows appended"
                        }
                        5..=6 => {
                            if let Some(last) = convo.lines.last_mut() {
                                last.spans.push(Span::styled(
                                    " token",
                                    Style::default().fg(Color::Magenta),
                                ));
                            }
                            "a token"
                        }
                        7..=8 => {
                            convo.scroll(1 + next(3) as isize, area);
                            "a wheel step up"
                        }
                        9..=10 => {
                            convo.scroll(-1 - next(3) as isize, area);
                            "a wheel step down"
                        }
                        11 => {
                            convo.scroll(if next(2) == 0 { 15 } else { -15 }, area);
                            "a page jump"
                        }
                        12 => {
                            convo.popup = !convo.popup;
                            "a popup"
                        }
                        13 => {
                            let from = next(8) as u16;
                            convo.selection =
                                convo.selection.xor(Some((from, from + next(6) as u16)));
                            "a selection"
                        }
                        14 => {
                            convo.tick += 1;
                            "a status tick"
                        }
                        _ => {
                            if next(4) == 0 {
                                rig.resize(sizes[next(3) as usize]);
                                "a resize"
                            } else {
                                convo
                                    .lines
                                    .truncate(convo.lines.len().saturating_sub(next(4) as usize));
                                "rows removed"
                            }
                        }
                    };
                    rig.frame(
                        &format!(
                            "{what} (step {step}, run {run}, scrolls {scrolls}, emoji {emoji})"
                        ),
                        |f| convo.paint(f.buffer_mut()),
                    );
                }
                if emoji {
                    continue;
                }
                assert!(
                    rig.exact_frames * 4 > steps * 3,
                    "{} of {steps} frames left the frame on the screen",
                    rig.exact_frames
                );
                if scrolls {
                    assert!(
                        rig.scrolled_frames > 50,
                        "{} of {steps} frames scrolled",
                        rig.scrolled_frames
                    );
                    assert!(
                        rig.shadow_bytes < rig.plain_bytes,
                        "{} bytes with scrolls, {} without",
                        rig.shadow_bytes,
                        rig.plain_bytes
                    );
                } else {
                    assert_eq!(rig.scrolled_frames, 0);
                    assert_eq!(
                        rig.identical_frames, steps,
                        "with scrolls off every frame is the plain backend's"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn tmux_shows_the_frame_the_backend_writes() {
        use std::io::Write;
        use std::process::Command;
        if !Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            println!("tmux is not installed; the check through tmux did not run");
            return;
        }
        let dir = crate::test_temp_dir("openmax-screen-tmux");
        std::fs::create_dir_all(&dir).unwrap();
        struct Server(String);
        impl Server {
            fn run(&self, args: &[&str]) -> std::process::Output {
                Command::new("tmux")
                    .args(["-L", &self.0, "-f", "/dev/null"])
                    .args(args)
                    .output()
                    .unwrap()
            }
        }
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.run(&["kill-server"]);
            }
        }
        let server = Server(format!("openmax-screen-{}", std::process::id()));
        let size = Size::new(120, 40);
        let mut panes = Vec::new();
        for name in ["shadow", "plain"] {
            let fifo = dir.join(name);
            let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: NUL-terminated path outlives the call.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
            let reader = format!("cat '{}'; exec sleep 60", fifo.display());
            let started = server.run(&[
                "new-session",
                "-d",
                "-x",
                "120",
                "-y",
                "40",
                "-s",
                name,
                &reader,
            ]);
            assert!(
                started.status.success(),
                "tmux new-session: {}",
                String::from_utf8_lossy(&started.stderr)
            );
            server.run(&["set-option", "-g", "status", "off"]);
            panes.push((
                name,
                std::fs::OpenOptions::new().write(true).open(&fifo).unwrap(),
            ));
        }
        let mut rig = Rig::new(size, true);
        let capture = |name: &str| -> Vec<String> {
            let shown = server.run(&["capture-pane", "-p", "-t", name]);
            String::from_utf8_lossy(&shown.stdout)
                .lines()
                .map(|l| l.trim_end().to_string())
                .collect()
        };
        let area = Rect::new(0, 0, size.width, size.height);
        let mut convo = Convo::new(150);
        let mut checkpoint = |what: &str, convo: &Convo| {
            rig.inexact_allowed = convo.emoji;
            rig.frame(what, |f| convo.paint(f.buffer_mut()));
            for (name, pane) in panes.iter_mut() {
                let bytes = if *name == "shadow" {
                    &rig.last
                } else {
                    &rig.last_plain
                };
                pane.write_all(bytes).unwrap();
                pane.flush().unwrap();
            }
            let want: Vec<Option<String>> = (0..size.height)
                .map(|y| {
                    let cells: Vec<&str> = (0..size.width)
                        .map(|x| rig.shadow_vt.cell(x, y).symbol.as_str())
                        .collect();
                    (rig.inexact_frames == 0).then(|| cells.concat().trim_end().to_string())
                })
                .collect();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let (shadow, plain) = (capture("shadow"), capture("plain"));
                let rows_match = want
                    .iter()
                    .enumerate()
                    .all(|(y, w)| w.as_ref().is_none_or(|w| shadow.get(y) == Some(w)));
                if shadow == plain && rows_match {
                    break;
                }
                if std::time::Instant::now() > deadline {
                    let first = (0..want.len())
                        .find(|&y| shadow.get(y) != plain.get(y))
                        .unwrap_or(0);
                    panic!(
                        "after {what}, tmux shows {:?} on row {first} from the shadow backend's bytes and {:?} from the plain backend's; the frame's screen has {:?}",
                        shadow.get(first),
                        plain.get(first),
                        want[first]
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        checkpoint("the first frame", &convo);
        for step in 0..12 {
            convo.append(1 + step % 2);
            checkpoint("rows appended", &convo);
        }
        for rows in [3, 3, -3, 17, -17, 1, -1] {
            convo.scroll(rows, area);
            checkpoint("a wheel step or a page jump", &convo);
        }
        convo.popup = true;
        convo.scroll(3, area);
        checkpoint("a wheel step under a popup", &convo);
        convo.popup = false;
        convo.scroll(-3, area);
        checkpoint("a wheel step after the popup", &convo);
        convo.emoji = true;
        for step in 0..10 {
            convo.append(1 + step % 2);
            checkpoint("rows with emoji appended", &convo);
        }
        for rows in [3, -3, 17] {
            convo.scroll(rows, area);
            checkpoint("a wheel step over rows with emoji", &convo);
        }
        assert!(
            rig.scrolled_frames >= 15,
            "{} frames scrolled",
            rig.scrolled_frames
        );
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_size_is_the_terminals_from_one_descriptor() {
        use std::os::fd::FromRawFd;
        let (mut leader, mut follower) = (-1, -1);
        // SAFETY: openpty writes two fds through the pointers.
        let opened = unsafe {
            libc::openpty(
                &mut leader,
                &mut follower,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0, "openpty");
        let set = |cols: u16, rows: u16| {
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: TIOCSWINSZ reads one winsize through the pointer.
            assert_ne!(unsafe { libc::ioctl(leader, libc::TIOCSWINSZ, &size) }, -1);
        };
        set(101, 37);
        let mut backend = ShadowBackend::bare(Sink::default(), None, true);
        // SAFETY: openpty returned an owned fd.
        backend.tty = Some(unsafe { std::fs::File::from_raw_fd(follower) });
        assert_eq!(
            ratatui::backend::Backend::size(&backend).unwrap(),
            Size::new(101, 37)
        );
        set(80, 24);
        assert_eq!(
            ratatui::backend::Backend::size(&backend).unwrap(),
            Size::new(80, 24)
        );
        // SAFETY: leader fd is open and closed once.
        unsafe { libc::close(leader) };
        let backend = ShadowBackend::new(Sink::default());
        let crossterm = crossterm::terminal::size().map(|(width, height)| Size::new(width, height));
        assert_eq!(
            ratatui::backend::Backend::size(&backend).ok(),
            crossterm.ok(),
            "with or without a terminal, crossterm's answer"
        );
    }

    #[test]
    fn plan_votes_and_settle_match_quadratic_reference_with_duplicates_and_ties() {
        let mut backend = ShadowBackend::fixed(Sink::default(), Size::new(40, 24), true);
        let rows = 24usize;
        let fill_row = |buf: &mut Buffer, r: usize, text: &str| {
            let w = usize::from(buf.area.width);
            buf.content[r * w..(r + 1) * w].fill(ratatui::buffer::Cell::EMPTY);
            buf.set_string(0, r as u16, text, Style::default());
        };
        // Populate repeated non-blank divider rows and symmetric +/-2 shift candidates to test
        // duplicate-fingerprint chaining and exact -d over +d tie-breaking.
        for r in 0..rows {
            let label = match r {
                2 | 6 | 10 | 14 | 18 => "------------------------------------".to_string(),
                _ => format!("row-{r:02}-content-unique-payload"),
            };
            fill_row(&mut backend.shown, r, &label);
            backend.shown_print[r] = Some(super::fingerprint(super::row(&backend.shown, r)));
        }
        backend.next.content.clone_from(&backend.shown.content);
        // Shift top half up by 2 and bottom half down by 2 (equal votes -> -2 must beat +2).
        for r in 1..=5 {
            let src = super::row(&backend.shown, r + 2).to_vec();
            let w = usize::from(backend.next.area.width);
            backend.next.content[r * w..(r + 1) * w].clone_from_slice(&src);
            backend.changed[r] = 30;
        }
        for r in 15..=19 {
            let src = super::row(&backend.shown, r - 2).to_vec();
            let w = usize::from(backend.next.area.width);
            backend.next.content[r * w..(r + 1) * w].clone_from_slice(&src);
            backend.changed[r] = 30;
        }
        let got = backend.plan();
        // Verify exact vote counts against O(rows^2) reference.
        let mut ref_votes = vec![0u16; 2 * rows];
        for r in 0..rows {
            if backend.changed[r] == 0 {
                continue;
            }
            let p = backend.next_print[r];
            if p == Some(backend.blank_print) {
                continue;
            }
            for s in 0..rows {
                if s != r && backend.shown_print[s] == p {
                    ref_votes[rows + s - r] += 1;
                }
            }
        }
        assert_eq!(backend.votes, ref_votes);
        let ref_d = (1..rows)
            .flat_map(|d| [d as isize, -(d as isize)])
            .max_by_key(|&d| {
                (
                    ref_votes[(rows as isize + d) as usize],
                    std::cmp::Reverse(d.unsigned_abs()),
                )
            })
            .unwrap();
        assert_eq!(got.map(|s| if s.up { s.rows as isize } else { -(s.rows as isize) }), Some(ref_d));

        // Verify coalesced settle matches per-cell reference even with gaps and out-of-order x.
        let mut ref_shown = backend.shown.clone();
        backend.updated = vec![
            (0, 0, 1, false),
            (1, 0, 1, false),
            (2, 0, 1, false),
            (3, 0, 1, false),
            (10, 0, 1, false),
            (7, 0, 1, false),
            (39, 0, 1, false),
            (0, 1, 1, false),
        ];
        fill_row(&mut backend.next, 0, "0123456789abcdefghijklmnopqrstuvwxyzABCD");
        fill_row(&mut backend.next, 1, "next row content");
        let w = usize::from(backend.next.area.width);
        for &(x, y, _, _) in &backend.updated {
            let (x, r) = (usize::from(x), usize::from(y));
            let at = r * w;
            let cells = usize::from(super::cell_width(&backend.next.content[at + x]).max(1));
            let span = at + x.saturating_sub(1)..at + (x + cells + 1).min(w);
            ref_shown.content[span.clone()].clone_from_slice(&backend.next.content[span]);
        }
        backend.changed.fill(0);
        backend.changed[0] = 7;
        backend.changed[1] = 1;
        backend.settle(None);
        assert_eq!(backend.shown, ref_shown);
    }
}
