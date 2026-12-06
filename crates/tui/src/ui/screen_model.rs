use std::cell::RefCell;
use std::rc::Rc;

use ratatui::backend::{Backend, ClearType, CrosstermBackend};
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Rect, Size};
use ratatui::style::{Color, Modifier};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use unicode_segmentation::UnicodeSegmentation;

use super::screen::ShadowBackend;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

impl Wire {
    pub fn of(color: Color) -> Self {
        match color {
            Color::Reset => Wire::Default,
            Color::Black => Wire::Indexed(0),
            Color::Red => Wire::Indexed(1),
            Color::Green => Wire::Indexed(2),
            Color::Yellow => Wire::Indexed(3),
            Color::Blue => Wire::Indexed(4),
            Color::Magenta => Wire::Indexed(5),
            Color::Cyan => Wire::Indexed(6),
            Color::Gray => Wire::Indexed(7),
            Color::DarkGray => Wire::Indexed(8),
            Color::LightRed => Wire::Indexed(9),
            Color::LightGreen => Wire::Indexed(10),
            Color::LightYellow => Wire::Indexed(11),
            Color::LightBlue => Wire::Indexed(12),
            Color::LightMagenta => Wire::Indexed(13),
            Color::LightCyan => Wire::Indexed(14),
            Color::White => Wire::Indexed(15),
            Color::Indexed(n) => Wire::Indexed(n),
            Color::Rgb(r, g, b) => Wire::Rgb(r, g, b),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pen {
    pub fg: Wire,
    pub bg: Wire,
    pub underline: Wire,
    pub modifier: Modifier,
}

impl Pen {
    const DEFAULT: Pen = Pen {
        fg: Wire::Default,
        bg: Wire::Default,
        underline: Wire::Default,
        modifier: Modifier::empty(),
    };

    fn erased(self) -> Pen {
        Pen {
            bg: self.bg,
            ..Pen::DEFAULT
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VCell {
    // Empty for the trailing cell of a wide character.
    pub symbol: String,
    pub pen: Pen,
}

impl VCell {
    fn blank(pen: Pen) -> Self {
        VCell {
            symbol: " ".into(),
            pen,
        }
    }

    fn is_tail(&self) -> bool {
        self.symbol.is_empty()
    }
}

pub struct Vt {
    pub width: u16,
    pub height: u16,
    pub cells: Vec<VCell>,
    x: u16,
    y: u16,
    top: u16,
    bottom: u16,
    pen: Pen,
    pub scrolls: usize,
    pending: Vec<u8>,
}

impl Vt {
    pub fn new(width: u16, height: u16) -> Self {
        Vt {
            width,
            height,
            cells: vec![VCell::blank(Pen::DEFAULT); usize::from(width) * usize::from(height)],
            x: 0,
            y: 0,
            top: 0,
            bottom: height.saturating_sub(1),
            pen: Pen::DEFAULT,
            scrolls: 0,
            pending: Vec::new(),
        }
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        let mut cells = vec![VCell::blank(Pen::DEFAULT); usize::from(width) * usize::from(height)];
        for y in 0..height.min(self.height) {
            for x in 0..width.min(self.width) {
                cells[usize::from(y) * usize::from(width) + usize::from(x)] =
                    self.cell(x, y).clone();
            }
        }
        *self = Vt {
            cells,
            scrolls: self.scrolls,
            ..Vt::new(width, height)
        };
    }

    pub fn cell(&self, x: u16, y: u16) -> &VCell {
        &self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)]
    }

    fn cell_mut(&mut self, x: u16, y: u16) -> &mut VCell {
        &mut self.cells[usize::from(y) * usize::from(self.width) + usize::from(x)]
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(bytes);
        let text = String::from_utf8(input).expect("the frame writer writes UTF-8");
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            if c != '\x1b' {
                let mut end = at + c.len_utf8();
                while let Some(&(next, c)) = chars.peek() {
                    if c < ' ' || c == '\x7f' {
                        break;
                    }
                    end = next + c.len_utf8();
                    chars.next();
                }
                if c >= ' ' {
                    for grapheme in text[at..end].graphemes(true) {
                        self.print(grapheme);
                    }
                }
                continue;
            }
            match chars.next() {
                Some((_, '[')) => {
                    let mut params = String::new();
                    let mut end = None;
                    for (_, c) in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            end = Some(c);
                            break;
                        }
                        params.push(c);
                    }
                    match end {
                        Some(end) => self.csi(&params, end),
                        None => {
                            self.pending = text.as_bytes()[at..].to_vec();
                            return;
                        }
                    }
                }
                Some(_) => {}
                None => {
                    self.pending = text.as_bytes()[at..].to_vec();
                    return;
                }
            }
        }
    }

    fn csi(&mut self, params: &str, end: char) {
        if params.starts_with('?') {
            return;
        }
        let numbers: Vec<u16> = params.split(';').map(|n| n.parse().unwrap_or(0)).collect();
        let n = |i: usize, default: u16| {
            numbers
                .get(i)
                .copied()
                .filter(|&n| n != 0)
                .unwrap_or(default)
        };
        match end {
            'H' | 'f' => {
                self.y = (n(0, 1) - 1).min(self.height - 1);
                self.x = (n(1, 1) - 1).min(self.width - 1);
            }
            'm' => self.sgr(&numbers),
            'r' => {
                let (top, bottom) = (n(0, 1) - 1, n(1, self.height) - 1);
                if top < bottom && bottom < self.height {
                    (self.top, self.bottom) = (top, bottom);
                }
                (self.x, self.y) = (0, 0);
            }
            'S' => self.scroll(n(0, 1), true),
            'T' => self.scroll(n(0, 1), false),
            'J' => {
                let blank = VCell::blank(self.pen.erased());
                let from = match numbers[0] {
                    2 | 3 => 0,
                    _ => usize::from(self.y) * usize::from(self.width) + usize::from(self.x),
                };
                self.cells[from..].fill(blank);
            }
            'K' => {
                let blank = VCell::blank(self.pen.erased());
                let from = if numbers[0] == 2 { 0 } else { self.x };
                for x in from..self.width {
                    *self.cell_mut(x, self.y) = blank.clone();
                }
            }
            other => panic!("the model does not read CSI {params}{other}"),
        }
    }

    fn sgr(&mut self, numbers: &[u16]) {
        let mut i = 0;
        let color = |i: &mut usize| -> Wire {
            if numbers[*i + 1] == 5 {
                *i += 2;
                Wire::Indexed(numbers[*i] as u8)
            } else {
                *i += 4;
                Wire::Rgb(
                    numbers[*i - 2] as u8,
                    numbers[*i - 1] as u8,
                    numbers[*i] as u8,
                )
            }
        };
        while i < numbers.len() {
            let m = &mut self.pen.modifier;
            match numbers[i] {
                0 => self.pen = Pen::DEFAULT,
                1 => m.insert(Modifier::BOLD),
                2 => m.insert(Modifier::DIM),
                3 => m.insert(Modifier::ITALIC),
                4 => m.insert(Modifier::UNDERLINED),
                5 => m.insert(Modifier::SLOW_BLINK),
                6 => m.insert(Modifier::RAPID_BLINK),
                7 => m.insert(Modifier::REVERSED),
                8 => m.insert(Modifier::HIDDEN),
                9 => m.insert(Modifier::CROSSED_OUT),
                22 => m.remove(Modifier::BOLD | Modifier::DIM),
                23 => m.remove(Modifier::ITALIC),
                24 => m.remove(Modifier::UNDERLINED),
                25 => m.remove(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK),
                27 => m.remove(Modifier::REVERSED),
                28 => m.remove(Modifier::HIDDEN),
                29 => m.remove(Modifier::CROSSED_OUT),
                38 => self.pen.fg = color(&mut i),
                39 => self.pen.fg = Wire::Default,
                48 => self.pen.bg = color(&mut i),
                49 => self.pen.bg = Wire::Default,
                58 => self.pen.underline = color(&mut i),
                59 => self.pen.underline = Wire::Default,
                other => panic!("the model does not read SGR {other}"),
            }
            i += 1;
        }
    }

    fn scroll(&mut self, rows: u16, up: bool) {
        self.scrolls += 1;
        let width = usize::from(self.width);
        let band =
            &mut self.cells[usize::from(self.top) * width..(usize::from(self.bottom) + 1) * width];
        let moved = (usize::from(rows) * width).min(band.len());
        let cleared = if up {
            band.rotate_left(moved);
            band.len() - moved..band.len()
        } else {
            band.rotate_right(moved);
            0..moved
        };
        band[cleared].fill(VCell::blank(self.pen.erased()));
    }

    fn print(&mut self, grapheme: &str) {
        let width = grapheme.cell_width();
        if width == 0 {
            if let Some(x) = self.x.checked_sub(1) {
                let x = if self.cell(x, self.y).is_tail() {
                    x - 1
                } else {
                    x
                };
                self.cell_mut(x, self.y).symbol.push_str(grapheme);
            }
            return;
        }
        if self.x + width > self.width {
            self.x = 0;
            if self.y == self.bottom {
                self.scroll(1, true);
                self.scrolls -= 1;
            } else if self.y + 1 < self.height {
                self.y += 1;
            }
        }
        let (x, y) = (self.x, self.y);
        for at in x..x + width {
            if self.cell(at, y).is_tail() && at > 0 {
                let head = (0..at)
                    .rev()
                    .find(|&h| !self.cell(h, y).is_tail())
                    .unwrap_or(0);
                for erased in head..at {
                    *self.cell_mut(erased, y) = VCell::blank(Pen::DEFAULT);
                }
            }
        }
        let mut after = x + width;
        while after < self.width && self.cell(after, y).is_tail() {
            *self.cell_mut(after, y) = VCell::blank(Pen::DEFAULT);
            after += 1;
        }
        *self.cell_mut(x, y) = VCell {
            symbol: grapheme.to_string(),
            pen: self.pen,
        };
        for tail in x + 1..x + width {
            *self.cell_mut(tail, y) = VCell {
                symbol: String::new(),
                pen: self.pen,
            };
        }
        self.x += width;
    }

    pub fn differences_from(&self, other: &Vt) -> String {
        let found: Vec<String> = (0..self.height)
            .flat_map(|y| (0..self.width).map(move |x| (x, y)))
            .filter(|&(x, y)| self.cell(x, y) != other.cell(x, y))
            .take(6)
            .map(|(x, y)| {
                format!(
                    "({x}, {y}): {:?} against {:?}",
                    self.cell(x, y),
                    other.cell(x, y)
                )
            })
            .collect();
        format!("{found:?}")
    }

    pub fn differences(&self, frame: &Buffer) -> Option<String> {
        assert_eq!(
            (frame.area.width, frame.area.height),
            (self.width, self.height),
            "the frame's size"
        );
        let colors = !crossterm::style::Colored::ansi_color_disabled();
        let mut found = Vec::new();
        for y in 0..self.height {
            let mut covered = 0;
            for x in 0..self.width {
                if covered > 0 {
                    covered -= 1;
                    continue;
                }
                let want = &frame[(x, y)];
                covered = want.cell_width().saturating_sub(1);
                let got = self.cell(x, y);
                let pen = Pen {
                    fg: Wire::of(want.fg),
                    bg: Wire::of(want.bg),
                    underline: Wire::of(want.underline_color),
                    modifier: want.modifier,
                };
                if got.symbol != want.symbol() || (colors && got.pen != pen) {
                    found.push(format!(
                        "({x}, {y}): screen {got:?}, frame {:?} {pen:?}",
                        want.symbol()
                    ));
                }
            }
        }
        (!found.is_empty()).then(|| {
            let shown: Vec<String> = (0..self.height)
                .map(|y| {
                    (0..self.width)
                        .map(|x| self.cell(x, y).symbol.as_str())
                        .collect()
                })
                .collect();
            format!(
                "{} cells differ, first {:?}\nscreen:\n{}",
                found.len(),
                &found[..found.len().min(6)],
                shown.join("\n")
            )
        })
    }
}

#[derive(Clone, Default)]
pub struct Sink(pub Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Rig {
    pub shadow: Terminal<ShadowBackend<Sink>>,
    shadow_out: Sink,
    pub shadow_vt: Vt,
    plain: Terminal<CrosstermBackend<Sink>>,
    plain_out: Sink,
    pub plain_vt: Vt,
    pub size: Size,
    pub shadow_bytes: usize,
    pub plain_bytes: usize,
    pub scrolled_frames: usize,
    pub identical_frames: usize,
    pub exact_frames: usize,
    pub inexact_frames: usize,
    pub inexact_allowed: bool,
    pub last: Vec<u8>,
    pub last_plain: Vec<u8>,
    resized: bool,
}

impl Rig {
    pub fn new(size: Size, scrolls: bool) -> Self {
        let (shadow_out, plain_out) = (Sink::default(), Sink::default());
        let shadow =
            Terminal::new(ShadowBackend::fixed(shadow_out.clone(), size, scrolls)).unwrap();
        Rig {
            shadow,
            shadow_out,
            shadow_vt: Vt::new(size.width, size.height),
            plain: Self::plain(&plain_out, size),
            plain_out,
            plain_vt: Vt::new(size.width, size.height),
            size,
            shadow_bytes: 0,
            plain_bytes: 0,
            scrolled_frames: 0,
            identical_frames: 0,
            exact_frames: 0,
            inexact_frames: 0,
            inexact_allowed: false,
            last: Vec::new(),
            last_plain: Vec::new(),
            resized: false,
        }
    }

    fn plain(out: &Sink, size: Size) -> Terminal<CrosstermBackend<Sink>> {
        let viewport = Viewport::Fixed(Rect::new(0, 0, size.width, size.height));
        Terminal::with_options(
            CrosstermBackend::new(out.clone()),
            TerminalOptions { viewport },
        )
        .unwrap()
    }

    pub fn resize(&mut self, size: Size) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.shadow.backend_mut().set_size(size);
        self.shadow_vt.resize(size.width, size.height);
        self.plain = Self::plain(&self.plain_out, size);
        self.plain
            .backend_mut()
            .clear_region(ClearType::All)
            .unwrap();
        self.plain_vt.resize(size.width, size.height);
        self.plain_vt
            .feed(&std::mem::take(&mut *self.plain_out.0.borrow_mut()));
        self.resized = true;
    }

    pub fn frame(&mut self, what: &str, draw: impl FnOnce(&mut Frame)) -> usize {
        let scrolls = self.shadow.backend().scrolled();
        let frame = self.shadow.draw(draw).unwrap().buffer.clone();
        let shadow = std::mem::take(&mut *self.shadow_out.0.borrow_mut());
        self.shadow_vt.feed(&shadow);
        self.plain
            .draw(|f| f.buffer_mut().clone_from(&frame))
            .unwrap();
        let plain = std::mem::take(&mut *self.plain_out.0.borrow_mut());
        self.plain_vt.feed(&plain);
        assert!(
            self.shadow_vt.cells == self.plain_vt.cells,
            "after {what}, the screen the shadow backend wrote is not the plain backend's: {}",
            self.shadow_vt.differences_from(&self.plain_vt)
        );
        match self.plain_vt.differences(&frame) {
            None => self.exact_frames += 1,
            Some(differences) => {
                assert!(
                    self.inexact_allowed,
                    "after {what}, the screen is not the frame: {differences}"
                );
                self.inexact_frames += 1;
            }
        }
        let scrolled = self.shadow.backend().scrolled() > scrolls;
        let mut written = &shadow[..];
        if std::mem::take(&mut self.resized) {
            while let Some(rest) = written.strip_prefix(b"\x1b[2J") {
                written = rest;
            }
        }
        let cells = |bytes: &[u8]| {
            let end = bytes
                .windows(5)
                .rposition(|w| w == b"\x1b[?25")
                .unwrap_or(bytes.len());
            bytes[..end].to_vec()
        };
        let (written, plain_cells) = (cells(written), cells(&plain));
        let plain_frame = plain;
        let (written, plain) = (&written[..], &plain_cells[..]);
        // A frame that sets no style is the plain backend's without the style reset that ends it.
        const RESET: &[u8] = b"\x1b[39m\x1b[49m\x1b[59m\x1b[0m";
        let sets_a_style = |bytes: &[u8]| {
            bytes
                .split(|&b| b == 0x1b)
                .any(|seq| seq.iter().find(|b| b.is_ascii_alphabetic()) == Some(&b'm'))
        };
        let identical = written == plain
            || (plain.strip_suffix(RESET) == Some(written) && !sets_a_style(written));
        self.scrolled_frames += usize::from(scrolled);
        self.identical_frames += usize::from(identical);
        if !scrolled && !identical {
            let at = written
                .iter()
                .zip(plain)
                .position(|(a, b)| a != b)
                .unwrap_or(written.len().min(plain.len()));
            let from = at.saturating_sub(60);
            panic!(
                "after {what}, a frame without a scroll is not the plain backend's, from byte {at}: {:?} against {:?}",
                String::from_utf8_lossy(&written[from..(at + 60).min(written.len())]),
                String::from_utf8_lossy(&plain[from..(at + 60).min(plain.len())])
            );
        }
        assert_eq!(
            self.shadow_vt.scrolls,
            self.shadow.backend().scrolled() as usize,
            "after {what}, scrolls on the screen"
        );
        self.shadow_bytes += shadow.len();
        self.plain_bytes += plain_cells.len();
        let written = shadow.len();
        self.last = shadow;
        self.last_plain = plain_frame;
        written
    }
}
