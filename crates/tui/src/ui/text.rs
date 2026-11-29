//! Terminal-cell aware text primitives shared by compact TUI surfaces.

use std::borrow::Cow;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, StyledGrapheme};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Cells a tab occupies in the transcript. A fixed width rather than tab
/// stops: the transcript's gutters (the tool output indent, the fence rail)
/// and the line numbers `read_file` prints shift content off any stop grid,
/// which would draw the first level of indentation narrower than the rest.
pub const TAB_WIDTH: usize = 4;

pub fn width(text: &str) -> usize {
    text.width()
}

/// Cells one grapheme occupies once painted. The renderer drops any grapheme
/// holding a control character, so a tab would vanish (and Unicode width
/// counts every other control as one cell it never gets); the wrapper draws a
/// tab as [`TAB_WIDTH`] spaces instead and every other control as nothing.
pub fn cell_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        TAB_WIDTH
    } else if grapheme.contains(char::is_control) {
        0
    } else {
        grapheme.width()
    }
}

/// How a grapheme takes part in a line break between two wide characters,
/// the Unicode line breaking rules' ideographic break narrowed to what a
/// terminal row needs: text written without spaces, such as Japanese or
/// Chinese, may break between any two wide characters, but not before a
/// closing mark or a small kana (which belong to the character before
/// them) and not after an opening mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideBreak {
    /// Not a wide character: only a space breaks next to it, as before.
    No,
    /// A wide character a break may come before or after.
    Both,
    /// Closing punctuation, a small kana or a prolonged sound mark: a break
    /// may come after it, never before it.
    After,
    /// Opening punctuation: a break may come before it, never after it.
    Before,
}

impl WideBreak {
    /// The class of `grapheme`, which paints `width` cells. A wide space
    /// breaks as any space does, after it and never before it.
    pub fn of(grapheme: &str, width: usize) -> Self {
        if width != 2 || grapheme.chars().all(char::is_whitespace) {
            return Self::No;
        }
        match grapheme.chars().next() {
            Some(
                '、' | '。' | '，' | '．' | '：' | '；' | '！' | '？' | '）' | '」' | '』' | '】' | '〕' | '〉' | '》' | '｝'
                | '］' | '〗' | '〙' | '〛' | '〞' | '〟' | 'ー' | '々' | '〻' | 'ゝ' | 'ゞ' | 'ヽ' | 'ヾ' | '・' | '〜'
                | '～' | 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' | 'っ' | 'ゃ' | 'ゅ' | 'ょ' | 'ゎ' | 'ゕ' | 'ゖ' | 'ァ' | 'ィ'
                | 'ゥ' | 'ェ' | 'ォ' | 'ッ' | 'ャ' | 'ュ' | 'ョ' | 'ヮ' | 'ヵ' | 'ヶ',
            ) => Self::After,
            Some('（' | '「' | '『' | '【' | '〔' | '〈' | '《' | '｛' | '［' | '〖' | '〘' | '〚' | '〝') => Self::Before,
            _ => Self::Both,
        }
    }

    /// Whether a row may end between a grapheme of class `self` and the
    /// one after it, of class `next`.
    pub fn between(self, next: Self) -> bool {
        matches!(self, Self::Both | Self::After) && matches!(next, Self::Both | Self::Before)
    }
}

/// One line of captured program output without its complete CSI (`ESC [`,
/// colors and cursor moves), OSC (`ESC ]`, titles and hyperlinks, ended by
/// BEL or `ESC \`), and charset designation (`ESC (` and kin, as in the
/// `ESC ( B ESC [ m` a terminfo color reset emits) escape sequences. The
/// renderer drops the ESC byte and paints the rest, so a red `error` would
/// read `[31merror[0m`. An incomplete sequence is left as it is, and none
/// spans a newline: removing text the program did not clearly mark as a
/// sequence would hide output.
pub fn strip_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    push_stripped(&mut out, text);
    Cow::Owned(out)
}

/// Append `text` to `out` as [`strip_escapes`] returns it.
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
            None => at = esc + 1,
        }
    }
    out.push_str(&text[kept..]);
}

/// Byte length of the complete CSI, OSC, or charset designation sequence
/// `seq` starts with (its first byte is ESC). Every byte that can end one is
/// ASCII, so the length always lands on a char boundary.
fn escape_len(seq: &[u8]) -> Option<usize> {
    match seq.get(1)? {
        // Designates a character set: exactly one final byte follows. Kept
        // this narrow because a wider escape rule would also eat an ESC
        // followed by a space and a letter.
        b'(' | b')' | b'*' | b'+' => (0x30..=0x7e).contains(seq.get(2)?).then_some(3),
        b'[' => {
            // Parameter and intermediate bytes, then one final byte.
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

/// Paint `line` into the one-row `area` exactly as an unwrapped
/// `Paragraph` holding it paints it, from a borrowed line. A paragraph
/// takes owned text, so painting a frame's rows through one cloned each row
/// on every frame. `prefix` is painted as though it led the line, as a
/// gutter inserted into a clone of it would be.
pub fn paint_line(buf: &mut Buffer, area: Rect, prefix: Option<&Span<'_>>, line: &Line<'_>) {
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    // A span inside a line is styled over the line's own style.
    let line_style = Style::default().patch(line.style);
    let graphemes = || {
        prefix
            .into_iter()
            .flat_map(move |span| span.styled_graphemes(line_style))
            .chain(line.styled_graphemes(Style::default()))
    };
    let max = usize::from(area.width);
    // The paragraph keeps graphemes up to the first one that would overflow
    // the row, skipping any wider than the whole row, then aligns what it
    // kept.
    let mut x = match line.alignment.unwrap_or(Alignment::Left) {
        Alignment::Left => 0,
        alignment => {
            let mut used = 0usize;
            for grapheme in graphemes() {
                let width = usize::from(grapheme.symbol.cell_width());
                if width > max {
                    continue;
                }
                if used + width > max {
                    break;
                }
                used += width;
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
        let width = usize::from(symbol.cell_width());
        if width > max {
            continue;
        }
        if used + width > max {
            break;
        }
        used += width;
        if width == 0 {
            continue;
        }
        let symbol = if symbol.is_empty() { " " } else { symbol };
        buf[(area.x + x, area.y)].set_symbol(symbol).set_style(style);
        x += width as u16;
    }
}

/// Clip to `max` terminal cells without splitting a grapheme cluster.
pub fn clip(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.width() <= max {
        return text.to_string();
    }

    let ellipsis = "…";
    let content_max = max.saturating_sub(ellipsis.width());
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
    out.push_str(ellipsis);
    out
}

/// Pad to exactly `target` terminal cells after clipping.
pub fn pad_right(text: &str, target: usize) -> String {
    let mut out = clip(text, target);
    out.push_str(&" ".repeat(target.saturating_sub(out.width())));
    out
}

/// Whether `c` belongs to a word for double-click selection.
///
/// Deliberately wider than alphanumeric. What a developer double-clicks in a
/// coding transcript is a path, a flag, or a citation, so `crates/tui/src/app.rs:42`,
/// `--recall`, `snake_case`, and `~/.openmax` each have to come back whole.
/// `path:line` is the form Open Max's own recall citations use.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+')
}

/// Char range `[start, end)` of the word containing char index `offset`.
///
/// Off a word, the run of like characters is taken instead: whitespace
/// expands over whitespace, and any other single character selects itself, so
/// a double-click always yields something rather than nothing. Never crosses a
/// newline.
pub fn word_bounds(text: &str, offset: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let at = offset.min(chars.len() - 1);
    if chars[at] == '\n' {
        return (at, at);
    }
    let class = |c: char| {
        if is_word_char(c) {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let here = class(chars[at]);
    // A lone punctuation run is not a word; selecting the whole run would
    // swallow a whole `))));` for one click on it.
    if here == 2 {
        return (at, at + 1);
    }
    let mut start = at;
    while start > 0 && chars[start - 1] != '\n' && class(chars[start - 1]) == here {
        start -= 1;
    }
    let mut end = at + 1;
    while end < chars.len() && chars[end] != '\n' && class(chars[end]) == here {
        end += 1;
    }
    (start, end)
}

/// Char range `[start, end)` of the logical line containing `offset`, newline
/// excluded. Blocks hold their lines newline-joined, so this is the unit a
/// triple-click means even where the line wraps on screen.
pub fn line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let at = offset.min(chars.len() - 1);
    let mut start = at;
    while start > 0 && chars[start - 1] != '\n' {
        start -= 1;
    }
    let mut end = at;
    while end < chars.len() && chars[end] != '\n' {
        end += 1;
    }
    (start, end)
}

/// A mouse selection with inclusive endpoints, so what is highlighted is
/// exactly what a copy carries, down to the character under the release
/// cell. The composer's points are (logical line, char column), the
/// transcript's a block and an offset into its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection<P> {
    pub anchor: P,
    pub head: P,
    /// Set by a word or line gesture, which picks a real range even when it is
    /// one character wide. With inclusive endpoints a drag that has not moved
    /// looks identical to a one-character selection; this tells them apart and
    /// keeps a plain click from selecting.
    pub explicit: bool,
    /// The inclusive range the press picked: the word or line under a
    /// gesture, the character under a plain press. A drag extends from it but
    /// never shrinks the selection below it, so a gesture's own release (and a
    /// drag that wanders back inside the range) keeps the word or line the
    /// user was shown.
    pub origin: (P, P),
}

impl<P: Copy + Ord> Selection<P> {
    /// A plain press: an anchor a drag extends from, covering nothing yet.
    pub fn press(point: P) -> Self {
        Self { anchor: point, head: point, explicit: false, origin: (point, point) }
    }

    /// The word or line `lo..=hi` a gesture picked.
    pub fn range(lo: P, hi: P) -> Self {
        Self { anchor: lo, head: hi, explicit: true, origin: (lo, hi) }
    }

    /// Whether this covers any text at all.
    pub fn is_empty(&self) -> bool {
        !self.explicit && self.anchor == self.head
    }

    /// Extend to the pointer at `point`: past either edge of the origin range
    /// the far edge anchors and the pointer leads; inside it the selection is
    /// exactly the range the press picked.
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

    /// The endpoints as (low, high).
    pub fn ordered(&self) -> (P, P) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    /// The endpoints as (low, high), or None when this covers no text.
    pub fn bounds(&self) -> Option<(P, P)> {
        (!self.is_empty()).then(|| self.ordered())
    }

    /// The same selection with every point moved by `f`.
    pub fn map(self, f: impl Fn(P) -> P) -> Self {
        let (lo, hi) = self.origin;
        Self { anchor: f(self.anchor), head: f(self.head), explicit: self.explicit, origin: (f(lo), f(hi)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `paint_line` must paint every cell exactly as the paragraph it
    /// replaced: wide and zero-width graphemes, controls the renderer drops,
    /// overflow, a wide grapheme straddling the edge, line and span styles,
    /// alignment, and a gutter prefix.
    #[test]
    fn paint_line_paints_exactly_what_a_paragraph_paints() {
        use ratatui::style::{Color, Modifier};
        use ratatui::widgets::{Paragraph, Widget};

        let red = Style::default().fg(Color::Red);
        let on_blue = Style::default().bg(Color::Blue).add_modifier(Modifier::BOLD);
        let lines = vec![
            Line::from("plain ascii text"),
            Line::from("a line far wider than the narrowest row it is painted into"),
            Line::from(vec![Span::styled("漢字", red), Span::raw("ab漢"), Span::styled("字z", on_blue)]),
            Line::from("e\u{301}x 👩\u{200d}💻 tab\there esc\u{1b}[31mred\u{7}bell"),
            Line::from(vec![Span::raw("joined e"), Span::styled("\u{301} across spans", red)]),
            Line::from(vec![Span::raw("styled line"), Span::raw(" two")]).style(on_blue),
            Line::from("centered 漢字").alignment(Alignment::Center),
            Line::from("right 字").alignment(Alignment::Right),
            Line::from("too wide to center at all here").alignment(Alignment::Center),
            Line::from(""),
            Line::default().style(on_blue),
        ];
        let gutter = Span::styled("❯ ", Style::default().fg(Color::DarkGray));
        for line in &lines {
            for width in [1u16, 2, 3, 7, 12, 40, 80] {
                for prefix in [None, Some(&gutter)] {
                    let area = Rect::new(2, 1, width, 1);
                    let canvas = Rect::new(0, 0, width + 4, 3);
                    let mut expected = Buffer::empty(canvas);
                    let mut owned = line.clone();
                    if let Some(prefix) = prefix {
                        owned.spans.insert(0, prefix.clone());
                    }
                    Paragraph::new(vec![owned]).render(area, &mut expected);
                    let mut painted = Buffer::empty(canvas);
                    paint_line(&mut painted, area, prefix, line);
                    assert_eq!(painted, expected, "{line:?} at {width} columns, prefix {prefix:?}");
                }
            }
        }
    }

    #[test]
    fn clip_obeys_cell_width_and_grapheme_boundaries() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("漢字ab", 4), "漢…");
        assert_eq!(clip("👩‍💻abc", 3), "👩‍💻…");
        assert_eq!(clip("e\u{301}abc", 2), "e\u{301}…");
        assert_eq!(clip("abc", 0), "");
        for max in 0..8 {
            assert!(width(&clip("漢👩‍💻e\u{301}abcdef", max)) <= max);
        }
    }

    /// The point of a wide word class: one click has to return the whole
    /// token a developer meant to grab.
    #[test]
    fn a_word_is_the_whole_token_a_developer_would_copy() {
        let line = "see crates/tui/src/app.rs:42 and --recall or ~/.openmax now";
        let word_at = |needle: &str, within: usize| {
            let at = line.find(needle).unwrap() + within;
            let (s, e) = word_bounds(line, at);
            line[s..e].to_string()
        };
        assert_eq!(word_at("crates", 3), "crates/tui/src/app.rs:42");
        assert_eq!(word_at("--recall", 4), "--recall");
        assert_eq!(word_at("~/.openmax", 2), "~/.openmax");
        assert_eq!(word_at("see", 1), "see");
    }

    #[test]
    fn word_bounds_never_cross_a_newline_and_always_yield_something() {
        let text = "alpha\nbeta gamma";
        // Last char of the first line stays on it.
        let (s, e) = word_bounds(text, 4);
        assert_eq!(&text[s..e], "alpha");
        // First char of the second line stays on it.
        let (s, e) = word_bounds(text, 6);
        assert_eq!(&text[s..e], "beta");
        // On whitespace, the whitespace run.
        let (s, e) = word_bounds("a   b", 2);
        assert_eq!(e - s, 3);
        // On punctuation, exactly that character, never the whole run.
        let (s, e) = word_bounds("f(x));;", 5);
        assert_eq!(e - s, 1);
        // Empty text and an out-of-range offset are not panics.
        assert_eq!(word_bounds("", 0), (0, 0));
        assert_eq!(word_bounds("ab", 99), (0, 2));
    }

    #[test]
    fn line_bounds_take_the_logical_line_without_its_newline() {
        let text = "one\ntwo three\nfour";
        let (s, e) = line_bounds(text, 5);
        assert_eq!(&text[s..e], "two three");
        let (s, e) = line_bounds(text, 0);
        assert_eq!(&text[s..e], "one");
        let (s, e) = line_bounds(text, text.len() - 1);
        assert_eq!(&text[s..e], "four");
        // An empty line selects nothing rather than panicking.
        let (s, e) = line_bounds("a\n\nb", 2);
        assert_eq!(s, e);
        assert_eq!(line_bounds("", 0), (0, 0));
        // An offset past the end takes the last line.
        assert_eq!(line_bounds("ab", 99), (0, 2));
    }

    #[test]
    fn strip_escapes_removes_complete_sequences_and_keeps_the_rest() {
        let plain = "no escapes\there";
        assert!(matches!(strip_escapes(plain), Cow::Borrowed(_)));
        // SGR colors, a cursor move, and private-mode parameters.
        assert_eq!(
            strip_escapes("\u{1b}[1;31merror\u{1b}[0m: \u{1b}[2Kdone\u{1b}[?25h"),
            "error: done"
        );
        // OSC 8 hyperlinks under both terminators, around non-ASCII text.
        assert_eq!(
            strip_escapes("\u{1b}]8;;https://e.x/é\u{7}café\u{1b}]8;;\u{1b}\\!"),
            "café!"
        );
        // The terminfo color reset designates the ASCII charset first.
        assert_eq!(
            strip_escapes("\u{1b}[31merror\u{1b}(B\u{1b}[m: failed"),
            "error: failed"
        );
        // Incomplete and other sequences stay: they are not clearly markup.
        for kept in [
            "cut \u{1b}[31",
            "cut \u{1b}",
            "cut \u{1b}(",
            "\u{1b} B",
            "title \u{1b}]0;never ended",
            "title \u{1b}]0;ended\non the next line\u{7}",
        ] {
            assert_eq!(strip_escapes(kept), kept);
        }
        // A broken sequence does not swallow the complete one after it.
        assert_eq!(strip_escapes("bad \u{1b}[3\u{1b}[0m"), "bad \u{1b}[3");
    }

    #[test]
    fn cell_width_matches_what_the_renderer_paints() {
        assert_eq!(cell_width("\t"), TAB_WIDTH);
        assert_eq!(cell_width("\u{1b}"), 0);
        assert_eq!(cell_width("a"), 1);
        assert_eq!(cell_width("漢"), 2);
        assert_eq!(cell_width("👩‍💻"), 2);
    }

    #[test]
    fn pad_right_uses_terminal_cells() {
        let padded = pad_right("漢", 4);
        assert_eq!(width(&padded), 4);
        assert_eq!(padded, "漢  ");
    }
}
