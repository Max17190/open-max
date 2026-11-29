//! The backend every frame reaches the terminal through: crossterm's, behind
//! a shadow of the screen.
//!
//! ratatui hands a backend only the cells that changed since the last frame.
//! When the conversation gains a row, or a wheel step moves it, every row in
//! view moves by one or more, so every cell of the conversation changes and
//! the frame rewrites all of them: about 4 KB a frame at 120x40. The terminal
//! can move those rows itself: a scroll region (DECSTBM) and a scroll within
//! it (SU or SD) take under 20 bytes, which every terminal in use and tmux
//! implement.
//!
//! So the backend keeps `shown`, the screen the cells it has written leave
//! (by the terminal's rules for wide characters), and writes each frame's
//! cells into a copy, `next`: the screen the plain diff would leave. It then
//! looks for a shift, a band of rows of `next` that `shown` holds k rows
//! below or above: row fingerprints nominate the distance, and each row of
//! the band is then compared with its source cell for cell. The shift is
//! taken only when fewer cells differ from `next` with it than without it,
//! by more than the scroll's own bytes. The frame then writes the scroll
//! (attributes reset first, so the rows it clears take the default
//! background, and the margins reset after), moves `shown` the same way,
//! and writes ratatui's own cells outside the band and, inside it, the cells
//! of each row its source did not bring in whole, by ratatui's diff rule.
//! Any other frame goes out as the cells ratatui passed, byte for byte what
//! the crossterm backend alone writes. Either way the output stays inside
//! the frame's synchronized update and its one write, so a terminal that
//! applies the update whole shows no step between, and one that does not
//! shows the rows move and then the new ones, as it would see a full-screen
//! editor scroll.
//!
//! A terminal may count the cells of a wide grapheme of several code points
//! (an emoji with a variation selector, joined emoji) otherwise than
//! ratatui, and the cells after it then print elsewhere than ratatui names.
//! A row where one was written stays as the frames ratatui passed leave it:
//! no shift moves it or writes into it, until a shift clears it or a full
//! repaint does.
//!
//! A full repaint (a resize, or anything that clears the screen) resets the
//! shadow, and a clear this cannot follow stops scrolls until the next full
//! repaint. `OPENMAX_NO_SCROLL_REGION=1` turns scrolls off, for a terminal
//! that mishandles scroll regions.
//!
//! The terminal's size is asked of a descriptor opened on the terminal once,
//! where crossterm opens `/dev/tty` for each frame's question.

use std::io::{self, Write};

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier};

/// The environment variable that turns scroll regions off.
pub const NO_SCROLL_REGION: &str = "OPENMAX_NO_SCROLL_REGION";

/// A shift needs two changed rows that its source brings in (`plan` counts
/// them as votes), so a frame that changes fewer rows is not searched.
const MIN_CHANGED_ROWS: usize = 2;

/// What the scroll's own bytes cost, in cells a shift must save: about 18
/// bytes for the reset, the margins, the scroll and the margins' reset,
/// where a rewritten cell costs at least one.
const SCROLL_COST_CELLS: usize = 18;

/// Columns a row's fingerprint reads. It only nominates a shift, which the
/// band's rows then confirm cell for cell, so it reads a sample of the row:
/// fingerprints of every cell took more of a scrolling frame's time than
/// the comparison that confirms the band.
const SAMPLES: usize = 24;

/// A band of rows the terminal moves: rows `top..=bottom`, by `rows`, up
/// (toward row 0, as new rows arrive at the bottom) or down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    top: u16,
    bottom: u16,
    rows: u16,
    up: bool,
}

/// Crossterm's backend with a shadow of the screen; see the module.
pub struct ShadowBackend<W: Write> {
    inner: CrosstermBackend<W>,
    /// The screen as the cells written to the terminal leave it.
    shown: Buffer,
    /// `shown` with this frame's cells written.
    next: Buffer,
    /// The cells this frame changed, in ratatui's order, and whether `held`
    /// keeps the cell instead of `next`.
    updated: Vec<(u16, u16, bool)>,
    /// Changed cells `next` does not hold where ratatui names them, which
    /// the frame writes as given: those outside the shadow, and those that
    /// print past the column ratatui names, and every one after them.
    held: Vec<Cell>,
    /// The cells a frame with a shift writes after it, in order.
    emit: Vec<(u16, u16)>,
    /// How many cells of each row this frame changed.
    changed: Vec<u16>,
    /// Whether each row of the band equals its source after the shift.
    verified: Vec<bool>,
    /// Rows whose cells on the terminal depend on how it measures a
    /// grapheme of several code points (an emoji with a variation selector
    /// or joined emoji): where the terminal and ratatui disagree, the cells
    /// after one print further on (see `draw`). Such a row is never moved or
    /// diffed by a shift, which may only discard or clear it; it stays as
    /// the frames ratatui passed left it until a full repaint.
    uncertain: Vec<bool>,
    /// A fingerprint of each row of `shown`, where one has been taken.
    shown_print: Vec<Option<u64>>,
    /// A fingerprint of each changed row of `next`, where one has been taken.
    next_print: Vec<Option<u64>>,
    /// Changed rows of `next` whose fingerprint `shown` holds at each distance.
    votes: Vec<u16>,
    /// The fingerprint of a blank row at this width.
    blank_print: u64,
    /// Whether a cell of this frame asks ratatui's diff for more than its
    /// value (always written, skipped, or a width of its own), which a
    /// shift's own diff would not honor: such a frame is written as given.
    special: bool,
    /// Whether `shown` is what the terminal shows.
    trusted: bool,
    /// Whether scroll regions are on.
    scrolls: bool,
    /// The terminal, open once to answer `size`.
    #[cfg(unix)]
    tty: Option<std::fs::File>,
    /// A size this backend answers instead of the terminal's (tests).
    fixed: Option<Size>,
    /// Scrolls written, for the tests.
    scrolled: u64,
}

impl<W: Write> ShadowBackend<W> {
    /// The backend over `writer`, sized to the terminal, with scroll regions
    /// on unless the environment turns them off.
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

    /// The backend over `writer` for a screen of `size`, which it answers
    /// for the terminal's.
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

    /// Answer `size` for a terminal resized to `size`.
    #[cfg(test)]
    pub fn set_size(&mut self, size: Size) {
        self.fixed = Some(size);
    }

    /// How many scrolls this backend has written.
    #[cfg(test)]
    pub fn scrolled(&self) -> u64 {
        self.scrolled
    }

    /// A blank shadow of `size`: what the terminal shows once it is cleared.
    /// With scroll regions off there is no shadow.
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
        self.changed.clear();
        self.changed.resize(rows, 0);
        self.verified.clear();
        self.verified.resize(rows, false);
        self.uncertain.clear();
        self.uncertain.resize(rows, false);
        self.shown_print.clear();
        self.shown_print.resize(rows, None);
        self.next_print.clear();
        self.next_print.resize(rows, None);
        self.votes.clear();
        self.votes.resize(2 * rows, 0);
        let blank = vec![Cell::EMPTY; usize::from(size.width)];
        self.blank_print = fingerprint(&blank);
        self.trusted = true;
    }

    /// The terminal's size from its descriptor: crossterm's question, which
    /// opens `/dev/tty` each time, asked of the one this backend holds. Where
    /// there is none, crossterm asks stdout's, as here; where the question
    /// fails, crossterm's own answer, with its fallbacks.
    #[cfg(unix)]
    fn terminal_size(&self) -> io::Result<Size> {
        use std::os::fd::AsRawFd;
        let fd = self.tty.as_ref().map_or(libc::STDOUT_FILENO, |tty| tty.as_raw_fd());
        let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCGWINSZ writes one `winsize` through the pointer, which
        // points at one.
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != -1 {
            return Ok(Size { width: size.ws_col, height: size.ws_row });
        }
        let (width, height) = crossterm::terminal::size()?;
        Ok(Size { width, height })
    }

    #[cfg(not(unix))]
    fn terminal_size(&self) -> io::Result<Size> {
        let (width, height) = crossterm::terminal::size()?;
        Ok(Size { width, height })
    }

    /// Write the cells ratatui passed, or with a shift the cells listed
    /// after it, from `next` or, where `next` does not hold one, `held`.
    fn write(&mut self, shifted: bool) -> io::Result<()> {
        let (next, width) = (&self.next, usize::from(self.next.area.width));
        let mut held = self.held.iter();
        let cell = |x: u16, y: u16| &next.content[usize::from(y) * width + usize::from(x)];
        if shifted {
            return self.inner.draw(self.emit.iter().map(|&(x, y)| (x, y, cell(x, y))));
        }
        self.inner.draw(self.updated.iter().filter_map(|&(x, y, kept)| {
            if kept {
                held.next().map(|kept| (x, y, kept))
            } else {
                Some((x, y, cell(x, y)))
            }
        }))
    }

    /// The shift that saves the most cells this frame, if one saves more
    /// than its own bytes.
    fn plan(&mut self) -> Option<Shift> {
        let rows = self.changed.len();
        if self.special || self.changed.iter().filter(|&&changed| changed > 0).count() < MIN_CHANGED_ROWS {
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
        // Each changed, non-blank row votes for every distance at which
        // `shown` holds its fingerprint: votes[rows + d] counts rows r with
        // shown[r + d] like next[r].
        self.votes.fill(0);
        for r in (0..rows).filter(|&r| self.changed[r] > 0) {
            let print = self.next_print[r];
            if print == Some(self.blank_print) {
                continue;
            }
            for s in (0..rows).filter(|&s| s != r) {
                if self.shown_print[s] == print {
                    self.votes[rows + s - r] += 1;
                }
            }
        }
        let distance = (1..rows)
            .flat_map(|d| [d as isize, -(d as isize)])
            .max_by_key(|&d| (self.votes[(rows as isize + d) as usize], std::cmp::Reverse(d.unsigned_abs())))?;
        if self.votes[(rows as isize + distance) as usize] < 2 {
            return None;
        }
        // Rows of `next`, top to bottom, scored as the band would treat them:
        // a changed row the shift brings in saves its cells, an unchanged one
        // it would disturb costs them, and the rest cost what they cost
        // without it. The band is the run that scores most.
        let print_of = |r: usize| if self.changed[r] > 0 { self.next_print[r] } else { self.shown_print[r] };
        let targets = if distance > 0 { 0..rows - distance as usize } else { distance.unsigned_abs()..rows };
        let (mut best, mut run, mut run_from, mut band) = (0i32, 0i32, targets.start, None);
        for r in targets {
            let source = (r as isize + distance) as usize;
            if self.uncertain[source] {
                // No band moves a row whose cells are uncertain.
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
        let (top, bottom) = if distance > 0 { (first, last + moved) } else { (first - moved, last) };
        // Without the shift the band writes the cells ratatui changed in
        // it; a shift cannot save more than those.
        let without: usize = self.changed[top..=bottom].iter().map(|&changed| usize::from(changed)).sum();
        if without <= SCROLL_COST_CELLS {
            return None;
        }
        // Cell for cell over the band: what differs from `next` with the
        // shift. A row equal to its source needs nothing written.
        let blank = Cell::EMPTY;
        let mut with = 0;
        for r in top..=bottom {
            let target = row(&self.next, r);
            let source = r as isize + distance;
            let differing = if (top as isize..=bottom as isize).contains(&source) {
                let source = row(&self.shown, source as usize);
                if same_row(target, source) { 0 } else { target.iter().zip(source).filter(|(a, b)| !same(a, b)).count() }
            } else {
                target.iter().filter(|cell| !same(cell, &blank)).count()
            };
            self.verified[r] = differing == 0;
            // A row this backend diffs itself holds no grapheme whose cells
            // the terminal may measure otherwise.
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

    /// Write `shift` and move `shown` with it, as the terminal moves its
    /// rows, then list the cells the frame writes after it: ratatui's own
    /// outside the band, and inside it the cells of each row that its source
    /// does not bring in, by ratatui's diff.
    fn scroll(&mut self, shift: Shift) -> io::Result<()> {
        let Shift { top, bottom, rows, up } = shift;
        // Reset attributes first: the rows the scroll clears take the
        // current background. The margins' reset leaves the cursor at the
        // origin, and the cells after it begin with a move.
        write!(
            self.inner,
            "\x1b[0m\x1b[{};{}r\x1b[{}{}\x1b[r",
            top + 1,
            bottom + 1,
            rows,
            if up { 'S' } else { 'T' }
        )?;
        let width = usize::from(self.shown.area.width);
        let band = &mut self.shown.content[usize::from(top) * width..(usize::from(bottom) + 1) * width];
        let moved = usize::from(rows) * width;
        let cleared = if up {
            band.rotate_left(moved);
            band.len() - moved..band.len()
        } else {
            band.rotate_right(moved);
            0..moved
        };
        for cell in &mut band[cleared] {
            *cell = Cell::EMPTY;
        }
        self.scrolled += 1;
        self.emit.clear();
        let split = |y: u16| self.updated.partition_point(|&(_, at, _)| at < y);
        let (above, below) = (split(top), split(bottom + 1));
        self.emit.extend(self.updated[..above].iter().map(|&(x, y, _)| (x, y)));
        for r in usize::from(top)..=usize::from(bottom) {
            if !self.verified[r] {
                diff_row(row(&self.shown, r), row(&self.next, r), r as u16, &mut self.emit);
            }
        }
        self.emit.extend(self.updated[below..].iter().map(|&(x, y, _)| (x, y)));
        Ok(())
    }

    /// After the frame: `shown` is `next`. A row outside the band differs
    /// from `next` only where the frame wrote, and the cells beside them a
    /// wide character's erasure reached; a band row its source brought in
    /// whole is `next`'s already.
    fn settle(&mut self, shift: Option<Shift>) {
        let width = usize::from(self.next.area.width);
        let banded = |r: usize| shift.is_some_and(|s| (usize::from(s.top)..=usize::from(s.bottom)).contains(&r));
        for &(x, y, _) in &self.updated {
            let (x, r) = (usize::from(x), usize::from(y));
            if banded(r) || self.special {
                continue;
            }
            let at = r * width;
            let cells = usize::from(cell_width(&self.next.content[at + x]).max(1));
            let span = at + x.saturating_sub(1)..at + (x + cells + 1).min(width);
            self.shown.content[span.clone()].clone_from_slice(&self.next.content[span]);
        }
        for r in 0..self.changed.len() {
            if (banded(r) && !self.verified[r]) || (self.special && self.changed[r] > 0) {
                let row = r * width..(r + 1) * width;
                self.shown.content[row.clone()].clone_from_slice(&self.next.content[row]);
            }
            if banded(r) {
                // Brought in from a certain row, or cleared and written.
                self.uncertain[r] = false;
            }
            if self.changed[r] > 0 {
                // An unchanged row in the band is back where it was, under
                // the fingerprint it had.
                self.shown_print[r] = self.next_print[r].take();
                self.changed[r] = 0;
            }
            self.verified[r] = false;
        }
        self.special = false;
    }
}

/// Whether two cells are the same, as `Cell::eq` decides: the style first,
/// which is a few compares, then the symbol.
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

/// Whether two symbols are the same; most are one byte, which a call to
/// `memcmp` would cost more than.
#[inline(always)]
fn same_symbol(a: &[u8], b: &[u8]) -> bool {
    match (a, b) {
        ([a], [b]) => a == b,
        _ => a == b,
    }
}

/// Whether a terminal may give `cell` other cells than ratatui does: a
/// wide grapheme of several code points, such as an emoji with a variation
/// selector, joined emoji, or an emoji with a skin tone. A wide character
/// takes at least three bytes and a second code point at least two, so a
/// shorter symbol is none.
fn ambiguous(cell: &Cell) -> bool {
    let symbol = cell.symbol();
    symbol.len() > 4 && symbol.chars().nth(1).is_some() && cell_width(cell) > 1
}

/// Whether two rows are the same, cell for cell.
fn same_row(a: &[Cell], b: &[Cell]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
}

/// How many cells `cell` takes: its symbol's width, 1 for ASCII.
fn cell_width(cell: &Cell) -> u16 {
    if cell.symbol().len() > 1 {
        cell.cell_width()
    } else {
        1
    }
}

/// Write `cell`, `cells` wide, at column `x` of `row`, as a terminal does:
/// writing over half of a wide character erases its other half, and a wide
/// character's own second cell holds a blank, as ratatui's frame does.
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
    for covered in &mut row[x + 1..x + cells] {
        *covered = Cell::EMPTY;
    }
}

/// Row `r` of `buffer`.
fn row(buffer: &Buffer, r: usize) -> &[Cell] {
    let width = usize::from(buffer.area.width);
    &buffer.content[r * width..(r + 1) * width]
}

/// The modifiers that show on a blank cell; ratatui's diff refreshes the
/// cells a wide character left when it had one of them or a background.
const VISIBLE_ON_BLANK: Modifier = Modifier::REVERSED
    .union(Modifier::UNDERLINED)
    .union(Modifier::SLOW_BLINK)
    .union(Modifier::RAPID_BLINK)
    .union(Modifier::CROSSED_OUT);

/// The cells of row `y` that ratatui's diff (`BufferDiff`) writes to turn
/// `prev` into `next`, appended to `out`: the same rule, for one row of
/// cells without a width or skip of their own (`special` frames are not
/// shifted).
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
        // Trailing cells ratatui writes after the cell: those of an emoji
        // with a variation selector whose symbol changed, or all of those a
        // wider character left, where its style shows on a blank.
        let (end, force) = if width > 1 && current.symbol().contains('\u{FE0F}') {
            ((i + width).min(len), false)
        } else if width > 1 {
            pos += width - 1;
            continue;
        } else if previous_width > width && (previous.bg != Color::Reset || previous.modifier.intersects(VISIBLE_ON_BLANK)) {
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

/// A fingerprint of a row, read from `SAMPLES` of its cells: equal rows
/// have equal ones.
fn fingerprint(row: &[Cell]) -> u64 {
    let mut print = row.len() as u64;
    let step = row.len().div_ceil(SAMPLES).max(1);
    for cell in row.iter().step_by(step) {
        let symbol = cell.symbol().as_bytes();
        let mut head = symbol.len() as u64;
        for &byte in symbol.iter().take(7) {
            head = head << 8 | u64::from(byte);
        }
        mix(&mut print, head);
        let style = color_bits(cell.fg) ^ color_bits(cell.bg).rotate_left(26) ^ color_bits(cell.underline_color).rotate_left(52);
        mix(&mut print, style ^ u64::from(cell.modifier.bits()) << 40);
    }
    print.wrapping_mul(0x51_7c_c1_b7_27_22_0a_95)
}

/// A rotate-xor step; `fingerprint` multiplies once at the end.
#[inline(always)]
fn mix(print: &mut u64, word: u64) {
    *print = print.rotate_left(23) ^ word;
}

/// A color as 26 bits, one value for each color.
#[inline(always)]
fn color_bits(color: Color) -> u64 {
    match color {
        Color::Rgb(r, g, b) => 1 << 25 | u64::from(r) << 16 | u64::from(g) << 8 | u64::from(b),
        Color::Indexed(n) => 1 << 24 | u64::from(n),
        named => 1 << 23 | named_color(named),
    }
}

/// The named colors, numbered.
#[inline(always)]
fn named_color(color: Color) -> u64 {
    match color {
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
        Color::Rgb(..) | Color::Indexed(_) => 17,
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
        // Where the terminal prints each cell: crossterm moves the cursor to
        // a cell unless it follows the one before, so a cell that follows a
        // wide one prints where the wide one left the cursor, which is past
        // the column ratatui names when ratatui writes the second cell of an
        // emoji with a variation selector.
        let mut cursor: Option<(u16, u16, u16)> = None;
        let (mut lost, mut drifted) = (false, false);
        for (x, y, cell) in content {
            if x >= width || y >= height {
                self.updated.push((x, y, true));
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
            let cells = if symbol.len() > 1 { cell.cell_width().max(1) } else { 1 };
            cursor = Some((x, y, column.saturating_add(cells)));
            // Such a frame is written as given, and its rows settle whole.
            drifted |= column != x;
            self.special |= special || drifted;
            if drifted || (symbol.len() > 4 && cells > 1 && ambiguous(cell)) {
                self.uncertain[usize::from(y)] = true;
            }
            self.updated.push((x, y, drifted));
            if drifted {
                self.held.push(cell.clone());
            }
            if column + cells > width {
                // Past the edge the terminal wraps, which the shadow does not follow.
                lost = true;
                continue;
            }
            let row = usize::from(y) * usize::from(width);
            write_cell(&mut self.next.content[row..row + usize::from(width)], usize::from(column), usize::from(cells), cell);
            self.changed[usize::from(y)] += 1;
        }
        if lost {
            // What the terminal shows past the shadow, or past a row's end,
            // is unknown, so no scroll until the next full repaint.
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
            // A full clear blanks every cell: ratatui's next frame repaints
            // whole, at the size the terminal has now.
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

    /// A conversation as the app lays one out: a header, a band of
    /// transcript rows with a scroll marker on the right, a status row and
    /// a bordered composer, and over the band a popup or a selection.
    #[derive(Clone)]
    struct Convo {
        lines: Vec<Line<'static>>,
        /// Rows from the bottom the view is scrolled up.
        offset: usize,
        popup: bool,
        /// Rows of the band under a selection highlight.
        selection: Option<(u16, u16)>,
        tick: usize,
        emoji: bool,
    }

    /// Line `n` of a conversation: prose, styled runs, a code row on its
    /// own background, wide characters, and with `emoji` an emoji with a
    /// variation selector and joined emoji.
    fn line(n: usize, emoji: bool) -> Line<'static> {
        match n % 6 {
            0 => Line::from(vec![
                Span::styled("❯ ", Style::default().fg(Color::DarkGray)),
                Span::styled(format!("prompt {n}: fix the refund path"), Style::default().add_modifier(Modifier::BOLD)),
            ]),
            1 => Line::from(format!("  Step {n}: the refund path subtracts each refund twice when the ledger closes.")),
            2 => Line::from(vec![
                Span::raw("  - "),
                Span::styled("reconcile_day", Style::default().fg(Color::Cyan)),
                Span::styled(format!(" returns the gross amount {n}"), Style::default().add_modifier(Modifier::ITALIC)),
            ]),
            3 => Line::from(Span::styled(
                format!("    let value_{n} = compute(input).unwrap_or_default();"),
                Style::default().bg(Color::Rgb(30, 30, 40)).fg(Color::Indexed(180)),
            )),
            4 if emoji => Line::from(format!("  Wide: 漢字かな交じり文 {n} and 🦀🦀, ❤️ and 👩‍💻 then a path crates/ledger/src/close.rs:{n}")),
            4 => Line::from(format!("  Wide: 漢字かな交じり文 {n} and 🦀🦀 then a path crates/ledger/src/close.rs:{n}")),
            _ => Line::from(Span::styled(format!("  ✓ test refund_{n} ... ok"), Style::default().fg(Color::Green).add_modifier(Modifier::DIM))),
        }
    }

    impl Convo {
        fn new(lines: usize) -> Self {
            Self::with_emoji(lines, false)
        }

        fn with_emoji(lines: usize, emoji: bool) -> Self {
            let lines = (0..lines).map(|n| line(n, emoji)).collect();
            Convo { lines, offset: 0, popup: false, selection: None, tick: 0, emoji }
        }

        fn band(area: Rect) -> std::ops::Range<u16> {
            1..area.height.saturating_sub(4)
        }

        fn append(&mut self, rows: usize) {
            for _ in 0..rows {
                self.lines.push(line(self.lines.len(), self.emoji));
            }
            // A reader scrolled up stays where they are.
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
            buf.set_string(0, 0, "~/work/ledger · openmax", Style::default().fg(Color::DarkGray));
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
                        buf.set_style(Rect::new(0, y, w - 1, 1), Style::default().bg(Color::DarkGray));
                    }
                }
            }
            if self.lines.len() > visible {
                let most = self.lines.len() - visible;
                let marker = (most - self.offset.min(most)) * (visible - 1) / most;
                buf.set_string(w - 1, band.start + marker as u16, "▐", Style::default().fg(Color::DarkGray));
            }
            let status = format!("⠋ streaming {}s · {} tok/s  esc to stop", self.tick / 10, 480 + self.tick % 40);
            buf.set_string(0, h - 4, status, Style::default().fg(Color::Yellow));
            let composer = Rect::new(0, h - 3, w, 3);
            Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray)).render(composer, buf);
            buf.set_string(2, h - 2, "draft", Style::default());
            if self.popup {
                let popup = Rect::new(2, h.saturating_sub(12), w.min(40) - 4, 8);
                Clear.render(popup, buf);
                Block::default().borders(Borders::ALL).title("/commands").render(popup, buf);
                for (i, item) in ["/help", "/model", "/resume", "/usage", "/new", "/gate"].iter().enumerate() {
                    buf.set_string(popup.x + 2, popup.y + 1 + i as u16, item, Style::default().add_modifier(Modifier::REVERSED));
                }
            }
        }
    }

    /// Every kind of frame a session draws, in turn: a reply streaming in
    /// tokens and rows, wheel steps both ways, page jumps, a popup opening
    /// over the band, a selection highlight, and resizes. After each frame
    /// the screen the backend's bytes leave in the model is the frame, cell
    /// for cell; a frame written without a scroll is byte for byte the plain
    /// crossterm backend's; and the shifts are taken.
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
        assert_eq!(rig.scrolled_frames - before, 10, "every appended row scrolls");
        // The band is the conversation, rows 1 to 35 of 40 (`Convo::band`):
        // attributes reset, the margins set, one row up, the margins reset,
        // and then the new row's cells.
        let frame = String::from_utf8_lossy(&rig.last).into_owned();
        assert!(frame.starts_with("\x1b[0m\x1b[2;36r\x1b[1S\x1b[r\x1b["), "an appended row's frame: {frame:?}");
        for (rows, what) in [(3, "a wheel step up"), (-3, "a wheel step down"), (1, "a row up"), (-1, "a row down")] {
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
        rig.frame("a wheel step under the popup", |f| convo.paint(f.buffer_mut()));
        convo.append(2);
        rig.frame("rows appended under the popup", |f| convo.paint(f.buffer_mut()));
        convo.popup = false;
        rig.frame("the popup closing", |f| convo.paint(f.buffer_mut()));
        for selection in [Some((4, 9)), Some((5, 10)), None] {
            convo.selection = selection;
            rig.frame("a selection", |f| convo.paint(f.buffer_mut()));
            convo.scroll(-1, area(&rig));
            rig.frame("a wheel step under a selection", |f| convo.paint(f.buffer_mut()));
        }
        for size in [Size::new(80, 24), Size::new(60, 24), Size::new(120, 40)] {
            rig.resize(size);
            rig.frame("a resize", |f| convo.paint(f.buffer_mut()));
            convo.append(1);
            rig.frame("an appended row after a resize", |f| convo.paint(f.buffer_mut()));
            convo.scroll(3, area(&rig));
            rig.frame("a wheel step after a resize", |f| convo.paint(f.buffer_mut()));
        }
        assert!(rig.shadow_bytes * 3 < rig.plain_bytes, "{} bytes with scrolls, {} without", rig.shadow_bytes, rig.plain_bytes);
    }

    /// A randomized run of the same frames, at 60, 80 and 120 columns, with
    /// scroll regions on and off: after each frame the screen is the plain
    /// backend's, and the frame. Then with emoji whose cells a terminal may
    /// count otherwise than ratatui (see `ambiguous`), where ratatui's own
    /// diff leaves cells off the frame: the screen is still the plain
    /// backend's, cell for cell.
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
        // With scrolls off every frame is the plain backend's by
        // construction, which fewer frames show as well.
        for (scrolls, emoji, steps) in [(true, false, 400), (false, false, 150), (true, true, 300)] {
            for run in 0..3 {
                let mut rig = Rig::new(sizes[run], scrolls);
                // A selection restyles the second cell of a wide character,
                // which ratatui may not send when it is later uncovered.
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
                                last.spans.push(Span::styled(" token", Style::default().fg(Color::Magenta)));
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
                            convo.selection = convo.selection.xor(Some((from, from + next(6) as u16)));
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
                                convo.lines.truncate(convo.lines.len().saturating_sub(next(4) as usize));
                                "rows removed"
                            }
                        }
                    };
                    rig.frame(&format!("{what} (step {step}, run {run}, scrolls {scrolls}, emoji {emoji})"), |f| convo.paint(f.buffer_mut()));
                }
                if emoji {
                    continue;
                }
                assert!(rig.exact_frames * 4 > steps * 3, "{} of {steps} frames left the frame on the screen", rig.exact_frames);
                if scrolls {
                    assert!(rig.scrolled_frames > 50, "{} of {steps} frames scrolled", rig.scrolled_frames);
                    assert!(rig.shadow_bytes < rig.plain_bytes, "{} bytes with scrolls, {} without", rig.shadow_bytes, rig.plain_bytes);
                } else {
                    assert_eq!(rig.scrolled_frames, 0);
                    assert_eq!(rig.identical_frames, steps, "with scrolls off every frame is the plain backend's");
                }
            }
        }
    }

    /// The same bytes through tmux: one pane reads what the shadow backend
    /// writes for a streamed reply, wheel steps both ways, page jumps and a
    /// popup, another what the plain crossterm backend writes for the same
    /// frames, and after each checkpoint `tmux capture-pane` shows the same
    /// text in both, and the frame's text while the plain backend leaves the
    /// frame. Then rows with emoji whose cells a terminal may count
    /// otherwise than ratatui follow, which tmux counts by its own rules,
    /// and the two panes still match. Where tmux is not installed the test
    /// says so and passes.
    #[cfg(unix)]
    #[test]
    fn tmux_shows_the_frame_the_backend_writes() {
        use std::io::Write;
        use std::process::Command;
        if !Command::new("tmux").arg("-V").output().is_ok_and(|out| out.status.success()) {
            println!("tmux is not installed; the check through tmux did not run");
            return;
        }
        let dir = crate::test_temp_dir("openmax-screen-tmux");
        std::fs::create_dir_all(&dir).unwrap();
        /// The tmux server on a socket of the test's own, stopped however the test ends.
        struct Server(String);
        impl Server {
            fn run(&self, args: &[&str]) -> std::process::Output {
                Command::new("tmux").args(["-L", &self.0, "-f", "/dev/null"]).args(args).output().unwrap()
            }
        }
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.run(&["kill-server"]);
            }
        }
        let server = Server(format!("openmax-screen-{}", std::process::id()));
        let size = Size::new(120, 40);
        // A pane for each backend, reading the bytes it writes from a fifo.
        let mut panes = Vec::new();
        for name in ["shadow", "plain"] {
            let fifo = dir.join(name);
            let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: the path is a NUL-terminated string that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");
            let reader = format!("cat '{}'; exec sleep 60", fifo.display());
            let started = server.run(&["new-session", "-d", "-x", "120", "-y", "40", "-s", name, &reader]);
            assert!(started.status.success(), "tmux new-session: {}", String::from_utf8_lossy(&started.stderr));
            server.run(&["set-option", "-g", "status", "off"]);
            panes.push((name, std::fs::OpenOptions::new().write(true).open(&fifo).unwrap()));
        }
        let mut rig = Rig::new(size, true);
        let capture = |name: &str| -> Vec<String> {
            let shown = server.run(&["capture-pane", "-p", "-t", name]);
            String::from_utf8_lossy(&shown.stdout).lines().map(|l| l.trim_end().to_string()).collect()
        };
        let area = Rect::new(0, 0, size.width, size.height);
        let mut convo = Convo::new(150);
        let mut checkpoint = |what: &str, convo: &Convo| {
            rig.inexact_allowed = convo.emoji;
            rig.frame(what, |f| convo.paint(f.buffer_mut()));
            for (name, pane) in panes.iter_mut() {
                let bytes = if *name == "shadow" { &rig.last } else { &rig.last_plain };
                pane.write_all(bytes).unwrap();
                pane.flush().unwrap();
            }
            // The frame's text where the plain backend leaves the frame.
            let want: Vec<Option<String>> = (0..size.height)
                .map(|y| {
                    let cells: Vec<&str> = (0..size.width).map(|x| rig.shadow_vt.cell(x, y).symbol.as_str()).collect();
                    (rig.inexact_frames == 0).then(|| cells.concat().trim_end().to_string())
                })
                .collect();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let (shadow, plain) = (capture("shadow"), capture("plain"));
                let rows_match = want.iter().enumerate().all(|(y, want)| want.as_ref().is_none_or(|want| shadow.get(y) == Some(want)));
                if shadow == plain && rows_match {
                    break;
                }
                if std::time::Instant::now() > deadline {
                    let first = (0..want.len()).find(|&y| shadow.get(y) != plain.get(y)).unwrap_or(0);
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
        // Then a reply with emoji whose cells the terminal may count otherwise
        // than ratatui: tmux shows the plain backend's screen.
        convo.emoji = true;
        for step in 0..10 {
            convo.append(1 + step % 2);
            checkpoint("rows with emoji appended", &convo);
        }
        for rows in [3, -3, 17] {
            convo.scroll(rows, area);
            checkpoint("a wheel step over rows with emoji", &convo);
        }
        assert!(rig.scrolled_frames >= 15, "{} frames scrolled", rig.scrolled_frames);
        drop(server);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The size comes from the descriptor the backend holds, and it is the
    /// terminal's: a pseudo-terminal sized 101x37 answers 101x37 and, resized,
    /// its new size. Without one, the answer is crossterm's.
    #[cfg(unix)]
    #[test]
    fn the_size_is_the_terminals_from_one_descriptor() {
        use std::os::fd::FromRawFd;
        let (mut leader, mut follower) = (-1, -1);
        // SAFETY: openpty writes two descriptors through the pointers; the
        // name, termios and size arguments may be null.
        let opened = unsafe { libc::openpty(&mut leader, &mut follower, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(opened, 0, "openpty");
        let set = |cols: u16, rows: u16| {
            let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
            // SAFETY: TIOCSWINSZ reads one winsize through the pointer.
            assert_ne!(unsafe { libc::ioctl(leader, libc::TIOCSWINSZ, &size) }, -1);
        };
        set(101, 37);
        let mut backend = ShadowBackend::bare(Sink::default(), None, true);
        // SAFETY: openpty returned the descriptor, which nothing else owns.
        backend.tty = Some(unsafe { std::fs::File::from_raw_fd(follower) });
        assert_eq!(ratatui::backend::Backend::size(&backend).unwrap(), Size::new(101, 37));
        set(80, 24);
        assert_eq!(ratatui::backend::Backend::size(&backend).unwrap(), Size::new(80, 24));
        // SAFETY: the leader is open, and closed once.
        unsafe { libc::close(leader) };
        let backend = ShadowBackend::new(Sink::default());
        let crossterm = crossterm::terminal::size().map(|(width, height)| Size::new(width, height));
        assert_eq!(ratatui::backend::Backend::size(&backend).ok(), crossterm.ok(), "with or without a terminal, crossterm's answer");
    }
}
