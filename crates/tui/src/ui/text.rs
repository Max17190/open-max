use std::borrow::Cow;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, StyledGrapheme};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const TAB_WIDTH: usize = 4;

pub fn width(text: &str) -> usize {
    text.width()
}

pub fn cell_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        TAB_WIDTH
    } else if grapheme.contains(char::is_control) {
        0
    } else {
        grapheme.width()
    }
}

pub fn strip_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    push_stripped(&mut out, text);
    Cow::Owned(out)
}

pub fn push_stripped(out: &mut String, text: &str) {
    let mut kept = 0usize;
    let mut at = 0usize;
    while let Some(found) = text[at..].find('\u{1b}') {
        let esc = at + found;
        match escape_len(&text.as_bytes()[esc..]) {
            Some(len) => {
                out.push_str(&text[kept..esc]);
                at = esc + len;
                kept = at;
            }
            None => {
                out.push_str(&text[kept..esc]);
                out.push(' ');
                at = esc + 1;
                kept = at;
            }
        }
    }
    out.push_str(&text[kept..]);
}

// Byte length of a complete CSI, OSC (BEL or ST), or charset sequence; all terminators are ASCII.
fn escape_len(seq: &[u8]) -> Option<usize> {
    match seq.get(1)? {
        b'(' | b')' | b'*' | b'+' => (0x30..=0x7e).contains(seq.get(2)?).then_some(3),
        b'[' => {
            let end = 2 + seq[2..].iter().position(|b| !(0x20..=0x3f).contains(b))?;
            (0x40..=0x7e).contains(&seq[end]).then_some(end + 1)
        }
        b']' => {
            for (i, &b) in seq.iter().enumerate().skip(2) {
                match b {
                    0x07 => return Some(i + 1),
                    0x1b => return (seq.get(i + 1) == Some(&b'\\')).then_some(i + 2),
                    b'\n' => return None,
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

const ASCII_PRINTABLE: &[u8; 95] =
    b" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

#[inline]
pub(crate) fn is_printable_ascii(bytes: &[u8]) -> bool {
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        if ((w.wrapping_sub(0x2020_2020_2020_2020) | w.wrapping_add(0x0101_0101_0101_0101))
            & 0x8080_8080_8080_8080)
            != 0
        {
            return false;
        }
    }
    tail.iter().all(|&b| (0x20..=0x7E).contains(&b))
}

#[inline(always)]
fn ascii_symbol(b: u8) -> &'static str {
    debug_assert!((0x20..=0x7E).contains(&b));
    let i = usize::from(b - 0x20);
    // SAFETY: `ASCII_PRINTABLE` holds only single-byte printable ASCII (`0x20..=0x7E`), and
    // callers guarantee `b` is in `0x20..=0x7E` via `is_printable_ascii`, so `i < 95`.
    unsafe {
        std::str::from_utf8_unchecked(std::slice::from_ref(ASCII_PRINTABLE.get_unchecked(i)))
    }
}

#[inline(always)]
fn apply_style(cell: &mut ratatui::buffer::Cell, style: Style) {
    if let Some(c) = style.fg {
        cell.fg = c;
    }
    if let Some(c) = style.bg {
        cell.bg = c;
    }
    if let Some(c) = style.underline_color {
        cell.underline_color = c;
    }
    cell.modifier.insert(style.add_modifier);
    cell.modifier.remove(style.sub_modifier);
}

// Paints a borrowed line into a 1-row area identically to an unwrapped Paragraph, avoiding clones.
pub fn paint_line(buf: &mut Buffer, area: Rect, prefix: Option<&Span<'_>>, line: &Line<'_>) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let line_style = Style::new().patch(line.style);
    let max = usize::from(area.width);
    let row_start = buf.index_of(area.x, area.y);
    let row = &mut buf.content[row_start..row_start + max];
    let alignment = line.alignment.unwrap_or(Alignment::Left);
    if alignment == Alignment::Left {
        let mut x = 0usize;
        for span in prefix.into_iter().chain(line.spans.iter()) {
            if x >= max {
                break;
            }
            let bytes = span.content.as_bytes();
            if bytes.is_empty() {
                continue;
            }
            let take = bytes.len().min(max - x);
            // Include the next byte (if any) so a following combining mark cannot merge with the
            // last painted ASCII byte; printable ASCII bytes always start a new grapheme cluster.
            let check_len = (take + 1).min(bytes.len());
            if is_printable_ascii(&bytes[..check_len]) {
                let style = line_style.patch(span.style);
                if style == Style::new() {
                    for (cell, &b) in row[x..x + take].iter_mut().zip(&bytes[..take]) {
                        cell.set_symbol(ascii_symbol(b));
                    }
                } else {
                    for (cell, &b) in row[x..x + take].iter_mut().zip(&bytes[..take]) {
                        cell.set_symbol(ascii_symbol(b));
                        apply_style(cell, style);
                    }
                }
                x += take;
            } else {
                for StyledGrapheme { symbol, style } in span.styled_graphemes(line_style) {
                    let w = usize::from(symbol.cell_width());
                    if w > max {
                        continue;
                    }
                    if x + w > max {
                        return;
                    }
                    if w == 0 {
                        continue;
                    }
                    let symbol = if symbol.is_empty() { " " } else { symbol };
                    row[x].set_symbol(symbol).set_style(style);
                    x += w;
                }
            }
        }
        return;
    }
    let graphemes = || {
        prefix
            .into_iter()
            .flat_map(move |span| span.styled_graphemes(line_style))
            .chain(line.styled_graphemes(Style::new()))
    };
    let mut used = 0usize;
    for g in graphemes() {
        let w = usize::from(g.symbol.cell_width());
        if w > max {
            continue;
        }
        if used + w > max {
            break;
        }
        used += w;
    }
    let used = used as u16;
    let mut x = usize::from(match alignment {
        Alignment::Center => (area.width / 2).saturating_sub(used / 2),
        _ => area.width.saturating_sub(used),
    });
    let mut used = 0usize;
    for StyledGrapheme { symbol, style } in graphemes() {
        let w = usize::from(symbol.cell_width());
        if w > max {
            continue;
        }
        if used + w > max {
            break;
        }
        used += w;
        if w == 0 {
            continue;
        }
        let symbol = if symbol.is_empty() { " " } else { symbol };
        row[x].set_symbol(symbol).set_style(style);
        x += w;
    }
}

pub fn clip(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.width() <= max {
        return text.to_string();
    }
    let content_max = max.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in text.graphemes(true) {
        let next = grapheme.width();
        if used + next > content_max {
            break;
        }
        out.push_str(grapheme);
        used += next;
    }
    out.push('…');
    out
}

pub fn clip_inline(text: &str, max: usize) -> String {
    if text.contains(['\n', '\r']) {
        clip(&text.replace(['\n', '\r'], " "), max)
    } else {
        clip(text, max)
    }
}

pub fn pad_right(text: &str, target: usize) -> String {
    let mut out = clip(text, target);
    out.push_str(&" ".repeat(target.saturating_sub(out.width())));
    out
}

fn char_at_clamped(text: &str, offset: usize) -> Option<(usize, usize, char)> {
    text.char_indices()
        .enumerate()
        .take(offset.saturating_add(1))
        .last()
        .map(|(ci, (bi, ch))| (ci, bi, ch))
}

pub fn word_bounds(text: &str, offset: usize) -> (usize, usize) {
    let Some((at, at_byte, ch)) = char_at_clamped(text, offset) else {
        return (0, 0);
    };
    if ch == '\n' {
        return (at, at);
    }
    let class = |c: char| {
        if c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+') {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let here = class(ch);
    if here == 2 {
        return (at, at + 1);
    }
    let back = text[..at_byte]
        .chars()
        .rev()
        .take_while(|&c| c != '\n' && class(c) == here)
        .count();
    let fwd = text[at_byte + ch.len_utf8()..]
        .chars()
        .take_while(|&c| c != '\n' && class(c) == here)
        .count();
    (at - back, at + 1 + fwd)
}

pub fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let Some((at, at_byte, _)) = char_at_clamped(text, offset) else {
        return (0, 0);
    };
    let back = text[..at_byte]
        .chars()
        .rev()
        .take_while(|&c| c != '\n')
        .count();
    let fwd = text[at_byte..].chars().take_while(|&c| c != '\n').count();
    (at - back, at + fwd)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection<P> {
    pub anchor: P,
    pub head: P,
    // Distinguishes a 1-char gesture range from an unmoved plain press.
    pub explicit: bool,
    // Initial inclusive range; drags extend from it without shrinking below it.
    pub origin: (P, P),
}

impl<P: Copy + Ord> Selection<P> {
    pub fn press(point: P) -> Self {
        Self {
            anchor: point,
            head: point,
            explicit: false,
            origin: (point, point),
        }
    }

    pub fn range(lo: P, hi: P) -> Self {
        Self {
            anchor: lo,
            head: hi,
            explicit: true,
            origin: (lo, hi),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.explicit && self.anchor == self.head
    }

    pub fn drag_to(&mut self, point: P) {
        let (lo, hi) = self.origin;
        (self.anchor, self.head) = if point > hi {
            (lo, point)
        } else if point < lo {
            (hi, point)
        } else {
            (lo, hi)
        };
    }

    pub fn ordered(&self) -> (P, P) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    pub fn bounds(&self) -> Option<(P, P)> {
        (!self.is_empty()).then(|| self.ordered())
    }

    pub fn map(self, f: impl Fn(P) -> P) -> Self {
        let (lo, hi) = self.origin;
        Self {
            anchor: f(self.anchor),
            head: f(self.head),
            explicit: self.explicit,
            origin: (f(lo), f(hi)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_line_clip_bounds_and_strip_escapes() {
        use ratatui::style::{Color, Modifier};
        use ratatui::widgets::{Paragraph, Widget};
        let red = Style::default().fg(Color::Red);
        let bg = Style::default().bg(Color::Blue).add_modifier(Modifier::BOLD);
        let lines = [
            Line::from("a line wider than the narrowest row"),
            Line::from(vec![Span::styled("漢字", red), Span::raw("ab漢"), Span::styled("字z", bg)]),
            Line::from("e\u{301}x 👩\u{200d}💻 tab\there esc\u{1b}[31mred\u{7}bell"),
            Line::from(vec![Span::raw("joined e"), Span::styled("\u{301} across", red)]),
            Line::from("centered 漢字").alignment(Alignment::Center),
            Line::from("right 字").alignment(Alignment::Right),
            Line::default().style(bg),
        ];
        let g = Span::styled("❯ ", Style::default().fg(Color::DarkGray));
        for line in &lines {
            for w in [1u16, 3, 12, 40] {
                for pre in [None, Some(&g)] {
                    let (area, cv) = (Rect::new(2, 1, w, 1), Rect::new(0, 0, w + 4, 3));
                    let (mut exp, mut got) = (Buffer::empty(cv), Buffer::empty(cv));
                    let mut owned = line.clone();
                    if let Some(p) = pre { owned.spans.insert(0, p.clone()); }
                    Paragraph::new(vec![owned]).render(area, &mut exp);
                    paint_line(&mut got, area, pre, line);
                    assert_eq!(got, exp);
                }
            }
        }
        assert_eq!((clip("abcdef", 4), clip("漢字ab", 4), clip("👩‍💻abc", 3), clip("e\u{301}abc", 2), clip("abc", 0)), ("abc…".into(), "漢…".into(), "👩‍💻…".into(), "e\u{301}…".into(), "".into()));
        assert_eq!((cell_width("\t"), cell_width("👩‍💻"), cell_width("e\u{301}"), cell_width("\x1b")), (TAB_WIDTH, 2, 1, 0));
        assert_eq!(word_bounds("see crates/tui/src/app.rs:42 now", 10), (4, 28));
        assert_eq!(word_bounds("   ", 1), (0, 3));
        assert_eq!(line_bounds("one\ntwo three\nfour", 6), (4, 13));
        assert_eq!(strip_escapes("\x1b[31mhi\x1b[0m \x1b]8;;https://x\x07link\x1b]8;;\x1b\\"), "hi link");
    }

    #[test]
    fn printable_ascii_swar_and_paint_line_edge_parity() {
        use ratatui::style::{Color, Modifier};
        use ratatui::widgets::{Paragraph, Widget};
        for len in 0..=18 {
            let mut buf = vec![b'A'; len];
            assert!(is_printable_ascii(&buf));
            for pos in 0..len {
                for byte in 0u8..=255 {
                    buf[pos] = byte;
                    let want = (0x20..=0x7E).contains(&byte);
                    assert_eq!(is_printable_ascii(&buf), want, "len={len} pos={pos} byte={byte:#x}");
                }
                buf[pos] = b'~';
            }
        }
        let red = Style::default().fg(Color::Red);
        let bg = Style::default().bg(Color::Blue).add_modifier(Modifier::BOLD);
        let pre_bg = Style::default().bg(Color::Green);
        let lines = [
            Line::from(ASCII_PRINTABLE.iter().map(|&b| b as char).collect::<String>()),
            Line::from(vec![Span::raw("│ "), Span::styled("let x = compute(a, b);", red)]),
            Line::from("0123456789\u{301}tail"),
            Line::from("0123456789\tmore").style(bg),
            Line::from(vec![Span::raw(""), Span::styled("plain ascii", red), Span::raw(" end")]),
            Line::from("wide 漢字 and 👩‍💻 then ascii").alignment(Alignment::Left),
            Line::from("ascii center").alignment(Alignment::Center),
            Line::from("ascii right").alignment(Alignment::Right),
        ];
        let ascii_pre = Span::styled("> ", Style::default().fg(Color::Yellow));
        let uni_pre = Span::styled("❯ ", Style::default().fg(Color::DarkGray));
        for line in &lines {
            for w in [1u16, 4, 10, 11, 25, 100] {
                for pre in [None, Some(&ascii_pre), Some(&uni_pre)] {
                    let cv = Rect::new(5, 3, w + 4, 3);
                    let area = Rect::new(7, 4, w, 1);
                    let (mut exp, mut got) = (Buffer::empty(cv), Buffer::empty(cv));
                    exp.set_style(area, pre_bg);
                    got.set_style(area, pre_bg);
                    let mut owned = line.clone();
                    if let Some(p) = pre {
                        owned.spans.insert(0, p.clone());
                    }
                    Paragraph::new(vec![owned]).render(area, &mut exp);
                    paint_line(&mut got, area, pre, line);
                    assert_eq!(got, exp, "w={w} line={line:?} pre={pre:?}");
                }
            }
        }
    }
}
