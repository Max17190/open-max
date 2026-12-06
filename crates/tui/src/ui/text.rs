use std::borrow::Cow;

use ratatui::buffer::{Buffer, Cell, CellWidth};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, StyledGrapheme};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const TAB_WIDTH: usize = 4;
pub(crate) const SPACES_128: &str = "                                                                                                                                ";
const _: () = assert!(SPACES_128.len() == 128);

pub fn width(text: &str) -> usize {
    text.width()
}
pub fn cell_width(g: &str) -> usize {
    if g == "\t" {
        TAB_WIDTH
    } else if g.contains(char::is_control) {
        0
    } else {
        g.width()
    }
}
#[inline]
pub(crate) fn str_chars(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}
pub(crate) fn char_to_byte(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map_or(s.len(), |(b, _)| b)
}
pub(crate) fn indent_cells(lead: &str) -> usize {
    lead.chars()
        .map(|c| if c == '\t' { TAB_WIDTH } else { 1 })
        .sum()
}
#[inline]
pub(crate) fn indent_span(n: usize) -> Span<'static> {
    if n <= SPACES_128.len() {
        Span::raw(&SPACES_128[..n])
    } else {
        Span::raw(" ".repeat(n))
    }
}

/// The mark a block carries down its left edge, and its style. It is drawn again on each row a
/// line of the block wraps onto: a code block's rail, or a quote's bar.
pub(crate) type Rail = (&'static str, Style);

pub(crate) fn rail_of(line: &Line<'static>) -> Option<Rail> {
    let [first, _, ..] = line.spans.as_slice() else {
        return None;
    };
    ["│ ", "▎"]
        .into_iter()
        .find(|mark| first.content == *mark)
        .map(|mark| (mark, first.style))
}

pub(crate) fn push_indent_spans(spans: &mut Vec<Span<'static>>, indent: usize, rail: Option<Rail>) {
    match rail.map(|(mark, style)| (mark, mark.chars().count(), style)) {
        Some((mark, cells, style)) if indent >= cells => {
            spans.extend([Span::styled(mark, style), indent_span(indent - cells)]);
        }
        _ if indent > 0 => spans.push(indent_span(indent)),
        _ => {}
    }
}

pub(crate) fn col_to_pos(s: &str, col: usize, w: impl Fn(&str) -> usize) -> (usize, usize) {
    let (mut used, mut chars, mut bytes) = (0, 0, 0);
    for g in s.graphemes(true) {
        let gw = w(g);
        if used + gw > col {
            break;
        }
        (used, chars, bytes) = (used + gw, chars + str_chars(g), bytes + g.len());
    }
    (chars, bytes)
}

pub(crate) fn grapheme_boundary(s: &str, col: usize, backward: bool, inclusive: bool) -> usize {
    let stop = |b| {
        if backward != inclusive {
            b >= col
        } else {
            b > col
        }
    };
    let (mut prev, mut cur) = (0, 0);
    for g in s.graphemes(true) {
        if stop(cur) {
            return if backward { prev } else { cur };
        }
        (prev, cur) = (cur, cur + str_chars(g));
    }
    if backward && stop(cur) {
        prev
    } else {
        cur
    }
}

#[inline]
pub(crate) fn ascii_wrap_cut(bytes: &[u8], start: usize, avail: usize) -> usize {
    let end = (start + avail).min(bytes.len());
    if end == bytes.len() {
        end
    } else {
        memchr::memrchr(b' ', &bytes[start + 1..end]).map_or(end, |r| start + r + 2)
    }
}

#[inline]
pub(crate) fn greedy_cut(
    start: usize,
    len: usize,
    avail: usize,
    lead: bool,
    item: impl Fn(usize) -> (usize, bool),
) -> usize {
    let (mut used, mut end, mut space) = (0, start, None);
    while end < len {
        let (w, sp) = item(end);
        if used + w > avail {
            break;
        }
        if sp {
            space = Some(end);
        }
        (used, end) = (used + w, end + 1);
    }
    if end == len {
        return end;
    }
    space
        .filter(|&s| s > start || (lead && s == start))
        .map_or(end.max(start + 1), |s| s + 1)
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
    let (bytes, mut at) = (text.as_bytes(), 0);
    while let Some(found) = memchr::memchr(0x1b, &bytes[at..]) {
        let esc = at + found;
        out.push_str(&text[at..esc]);
        let seq = &bytes[esc..];
        let len = match seq.get(1).copied() {
            Some(b'(' | b')' | b'*' | b'+') => seq
                .get(2)
                .is_some_and(|b| (0x30..=0x7e).contains(b))
                .then_some(3),
            Some(b'[') => seq[2..]
                .iter()
                .position(|b| !(0x20..=0x3f).contains(b))
                .and_then(|p| (0x40..=0x7e).contains(&seq[2 + p]).then_some(3 + p)),
            Some(b']') => {
                memchr::memchr3(0x07, 0x1b, b'\n', &seq[2..]).and_then(|p| match seq[2 + p] {
                    0x07 => Some(3 + p),
                    0x1b if seq.get(3 + p) == Some(&b'\\') => Some(4 + p),
                    _ => None,
                })
            }
            _ => None,
        };
        if let Some(len) = len {
            at = esc + len;
        } else {
            out.push(' ');
            at = esc + 1;
        }
    }
    out.push_str(&text[at..]);
}

const ASCII_PRINTABLE: &[u8; 95] =
    b" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";

#[inline]
pub(crate) fn is_printable_ascii(bytes: &[u8]) -> bool {
    let (chunks, tail) = bytes.as_chunks::<8>();
    chunks.iter().all(|&c| {
        let w = u64::from_ne_bytes(c);
        ((w.wrapping_sub(0x2020_2020_2020_2020) | w.wrapping_add(0x0101_0101_0101_0101))
            & 0x8080_8080_8080_8080)
            == 0
    }) && tail.iter().all(|&b| (0x20..=0x7E).contains(&b))
}

#[inline(always)]
fn ascii_symbol(b: u8) -> &'static str {
    debug_assert!((0x20..=0x7E).contains(&b));
    let i = usize::from(b - 0x20);
    // SAFETY: `ASCII_PRINTABLE` holds only single-byte printable ASCII (`0x20..=0x7E`), and callers guarantee `b` in range.
    unsafe { std::str::from_utf8_unchecked(std::slice::from_ref(ASCII_PRINTABLE.get_unchecked(i))) }
}

#[inline]
fn paint_graphemes<'a>(
    row: &mut [Cell],
    x: &mut usize,
    max: usize,
    iter: impl Iterator<Item = StyledGrapheme<'a>>,
) -> bool {
    for StyledGrapheme { symbol, style } in iter {
        let w = usize::from(symbol.cell_width());
        if w > max || w == 0 {
            continue;
        }
        if *x + w > max {
            return false;
        }
        row[*x]
            .set_symbol(if symbol.is_empty() { " " } else { symbol })
            .set_style(style);
        *x += w;
    }
    true
}

// Paints a borrowed line into a 1-row area identically to an unwrapped Paragraph, avoiding clones.
pub fn paint_line(buf: &mut Buffer, area: Rect, prefix: Option<&Span<'_>>, line: &Line<'_>) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let (line_style, max) = (Style::new().patch(line.style), usize::from(area.width));
    let row_start = buf.index_of(area.x, area.y);
    let row = &mut buf.content[row_start..row_start + max];
    let alignment = line.alignment.unwrap_or(Alignment::Left);
    if alignment == Alignment::Left {
        let mut x = 0;
        for span in prefix.into_iter().chain(&line.spans) {
            if x >= max {
                break;
            }
            let bytes = span.content.as_bytes();
            if bytes.is_empty() {
                continue;
            }
            let take = bytes.len().min(max - x);
            // Include next byte (if any) so a following combining mark cannot merge with the last painted ASCII byte.
            if is_printable_ascii(&bytes[..(take + 1).min(bytes.len())]) {
                let style = line_style.patch(span.style);
                if style == Style::new() {
                    for (cell, &b) in row[x..x + take].iter_mut().zip(&bytes[..take]) {
                        cell.set_symbol(ascii_symbol(b));
                    }
                } else {
                    for (cell, &b) in row[x..x + take].iter_mut().zip(&bytes[..take]) {
                        cell.set_symbol(ascii_symbol(b));
                        cell.fg = style.fg.unwrap_or(cell.fg);
                        cell.bg = style.bg.unwrap_or(cell.bg);
                        cell.underline_color =
                            style.underline_color.unwrap_or(cell.underline_color);
                        cell.modifier.insert(style.add_modifier);
                        cell.modifier.remove(style.sub_modifier);
                    }
                }
                x += take;
            } else if !paint_graphemes(row, &mut x, max, span.styled_graphemes(line_style)) {
                return;
            }
        }
        return;
    }
    let graphemes = || {
        prefix
            .into_iter()
            .flat_map(move |s| s.styled_graphemes(line_style))
            .chain(line.styled_graphemes(Style::new()))
    };
    let mut used = 0;
    for g in graphemes() {
        let w = usize::from(g.symbol.cell_width());
        if w <= max && used + w > max {
            break;
        }
        if w <= max {
            used += w;
        }
    }
    let start_x = usize::from(if alignment == Alignment::Center {
        (area.width / 2).saturating_sub(used as u16 / 2)
    } else {
        area.width.saturating_sub(used as u16)
    });
    paint_graphemes(&mut row[start_x..], &mut 0, max, graphemes());
}

pub fn clip(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.width() <= max {
        return text.to_owned();
    }
    let (_, b) = col_to_pos(text, max - 1, width);
    let mut out = String::with_capacity(b + 3);
    out.push_str(&text[..b]);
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

fn scan_bounds(text: &str, at: usize, b: usize, ok: impl Fn(char) -> bool) -> (usize, usize) {
    (
        at - text[..b].chars().rev().take_while(|&c| ok(c)).count(),
        at + text[b..].chars().take_while(|&c| ok(c)).count(),
    )
}

pub fn word_bounds(text: &str, offset: usize) -> (usize, usize) {
    let Some((at, (b, ch))) = text
        .char_indices()
        .enumerate()
        .take(offset.saturating_add(1))
        .last()
    else {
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
        (at, at + 1)
    } else {
        scan_bounds(text, at, b, |c| c != '\n' && class(c) == here)
    }
}

pub fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let Some((at, (b, _))) = text
        .char_indices()
        .enumerate()
        .take(offset.saturating_add(1))
        .last()
    else {
        return (0, 0);
    };
    scan_bounds(text, at, b, |c| c != '\n')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection<P> {
    pub anchor: P,
    pub head: P,
    pub explicit: bool,
    pub origin: (P, P),
}

impl<P: Copy + Ord> Selection<P> {
    pub fn press(p: P) -> Self {
        Self {
            anchor: p,
            head: p,
            explicit: false,
            origin: (p, p),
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
    pub fn ordered(&self) -> (P, P) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }
    pub fn bounds(&self) -> Option<(P, P)> {
        (!self.is_empty()).then(|| self.ordered())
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
    pub fn map(self, f: impl Fn(P) -> P) -> Self {
        Self {
            anchor: f(self.anchor),
            head: f(self.head),
            explicit: self.explicit,
            origin: (f(self.origin.0), f(self.origin.1)),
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
