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

// Paints a borrowed line into a 1-row area identically to an unwrapped Paragraph, avoiding clones.
pub fn paint_line(buf: &mut Buffer, area: Rect, prefix: Option<&Span<'_>>, line: &Line<'_>) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    let line_style = Style::new().patch(line.style);
    let graphemes = || {
        prefix
            .into_iter()
            .flat_map(move |span| span.styled_graphemes(line_style))
            .chain(line.styled_graphemes(Style::new()))
    };
    let max = usize::from(area.width);
    let mut x = match line.alignment.unwrap_or(Alignment::Left) {
        Alignment::Left => 0,
        alignment => {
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
            match alignment {
                Alignment::Center => (area.width / 2).saturating_sub(used / 2),
                _ => area.width.saturating_sub(used),
            }
        }
    };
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
        buf[(area.x + x, area.y)]
            .set_symbol(symbol)
            .set_style(style);
        x += w as u16;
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
}
