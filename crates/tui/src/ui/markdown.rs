use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;
use crate::ui::text::TAB_WIDTH;
use crate::ui::transcript::{hanging_indent, wrap_lines};

// Marks fence language headers so transcript copy paths strip them without touching code spans.
pub const FENCE_LABEL: Style = Style::new().fg(theme::DIM);

#[derive(Default)]
pub struct LineState {
    in_fence: bool,
}

pub fn render_line(raw: &str, st: &mut LineState) -> Option<Line<'static>> {
    let trimmed = raw.trim_start();
    if let Some(info) = trimmed.strip_prefix("```") {
        st.in_fence = !st.in_fence;
        let language = info.split_whitespace().next().filter(|_| st.in_fence)?;
        return Some(Line::from(vec![
            Span::styled("│ ", Style::new().fg(theme::DIM)),
            Span::styled(language.to_string(), FENCE_LABEL),
        ]));
    }

    if st.in_fence {
        return Some(Line::from(vec![
            Span::styled("│ ", Style::new().fg(theme::DIM)),
            Span::styled(raw.to_string(), Style::new().fg(theme::CODE)),
        ]));
    }

    if let Some(rest) = strip_heading(trimmed) {
        return Some(Line::from(Span::styled(
            rest.to_string(),
            theme::ACCENT_BOLD,
        )));
    }
    if trimmed == "---" || trimmed == "***" {
        return Some(Line::from(Span::styled(
            "─".repeat(24),
            Style::new().fg(theme::DIM),
        )));
    }
    if let Some(rest) = trimmed.strip_prefix("> ") {
        let mut spans = vec![Span::styled("▎", Style::new().fg(theme::DIM))];
        spans.extend(inline(rest, theme::DIM_ITALIC));
        return Some(Line::from(spans));
    }

    let indent = indent_cells(&raw[..raw.len() - trimmed.len()]);
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
        let mut spans = vec![
            Span::raw(" ".repeat(indent)),
            Span::styled("• ", Style::new().fg(theme::ACCENT)),
        ];
        spans.extend(inline(&trimmed[2..], Style::new()));
        return Some(Line::from(spans));
    }
    if indent == 0 {
        return Some(Line::from(inline(trimmed, Style::new())));
    }
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    spans.extend(inline(trimmed, Style::new()));
    Some(Line::from(spans))
}

pub fn render(text: &str) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut st = LineState::default();
    for raw in text.lines() {
        if let Some(line) = render_line(raw, &mut st) {
            out.push(line);
        }
    }
    out
}

// A text must extend the text of the update before it, or be shorter (which starts over).
#[derive(Default)]
pub struct StreamingMarkdown {
    width: u16,
    text_len: usize,
    // Always at a `\n` boundary (or 0).
    committed_bytes: usize,
    state: LineState,
    complete_md: Vec<Line<'static>>,
    complete_wrapped: Vec<Line<'static>>,
    wrapped_md: usize,
    partial_wrapped: Vec<Line<'static>>,
    grow: Option<Grow>,
}

// How the partial line's rows grow while appended text only lengthens its last span.
#[derive(Clone, Copy)]
struct Grow {
    content_at: usize,
    style: Style,
    indent: usize,
    rail: Option<Style>,
    fence: bool,
}

impl Grow {
    // Only a head that no appended text can turn into another kind of line (a fence, heading, rule, quote or item)
    // or give another hanging indent, wrapped to more than one row and ending in ASCII so no grapheme spans the join.
    fn of(partial: &str, line: &Line<'static>, rows: usize, width: u16, fence: bool) -> Option<Grow> {
        let t = partial.trim_start();
        let settled = if fence {
            t.bytes().take(3).any(|b| b != b'`')
        } else {
            !partial.contains(['`', '*']) && !t.bytes().all(|b| b == b'#') && !matches!(t, "-" | "--" | "---" | ">")
        };
        let (content, head) = line.spans.split_last()?;
        let content_at = partial.len().checked_sub(content.content.len())?;
        if !settled || rows < 2 || !partial.ends_with(|c: char| c.is_ascii()) || partial.get(content_at..)? != content.content {
            return None;
        }
        let mut probe: String = head.iter().map(|s| s.content.as_ref()).collect();
        probe.push_str(content.content.get(..64).unwrap_or(&content.content));
        let rest = probe.trim_start_matches([' ', '\t']);
        let mut chars = rest.chars();
        let indent_settled = match (chars.next(), chars.next()) {
            (Some('│'), Some(' ')) => chars.as_str().bytes().any(|b| !matches!(b, b' ' | b'\t')),
            (Some(d), Some(_)) if d.is_ascii_digit() => rest.len() >= rest.bytes().take_while(u8::is_ascii_digit).count() + 2,
            (_, second) => second.is_some(),
        };
        indent_settled.then(|| Grow {
            content_at,
            style: content.style,
            indent: hanging_indent(&probe, width.max(8) as usize),
            rail: (line.spans.len() >= 2 && line.spans[0].content == "│ ").then_some(line.spans[0].style),
            fence,
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static GROWN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl StreamingMarkdown {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn text_len(&self) -> usize {
        self.text_len
    }

    pub fn rows(&self) -> (&[Line<'static>], &[Line<'static>]) {
        (&self.complete_wrapped, &self.partial_wrapped)
    }

    pub fn update(&mut self, text: &str, width: u16) {
        if text.len() < self.text_len {
            self.clear();
        }
        let width_changed = width != self.width;
        self.width = width;
        let committed = self.committed_bytes;
        self.commit_complete_lines(text);

        if width_changed {
            self.complete_wrapped = wrap_lines(&self.complete_md, width);
            self.wrapped_md = self.complete_md.len();
        } else if self.wrapped_md < self.complete_md.len() {
            self.complete_wrapped
                .extend(wrap_lines(&self.complete_md[self.wrapped_md..], width));
            self.wrapped_md = self.complete_md.len();
        }

        let grown = !width_changed && committed == self.committed_bytes && self.grow_partial(text);
        if !grown {
            self.partial_wrapped.clear();
            self.grow = None;
            let partial = &text[self.committed_bytes..];
            let mut tmp = LineState {
                in_fence: self.state.in_fence,
            };
            if let Some(line) = Some(partial).filter(|p| !p.is_empty()).and_then(|p| render_line(p, &mut tmp)) {
                self.partial_wrapped = wrap_lines(std::slice::from_ref(&line), width);
                self.grow = Grow::of(partial, &line, self.partial_wrapped.len(), width, self.state.in_fence);
            }
        }
        self.text_len = text.len();
    }

    // Appending printable ASCII to a partial line whose head is settled leaves every row but the last as it was, since
    // greedy wrapping decides each earlier row from text before the old end; so only the last row is wrapped again.
    fn grow_partial(&mut self, text: &str) -> bool {
        let Some(g) = self.grow else { return false };
        let partial = &text[self.committed_bytes..];
        let old_end = self.text_len - self.committed_bytes;
        let added = &partial.as_bytes()[old_end..];
        let markers = |b: &u8| !g.fence && matches!(b, b'`' | b'*');
        if added.iter().any(|b| !(0x20..0x7f).contains(b) || markers(b)) {
            return false;
        }
        let inserted = match (g.indent, g.rail) {
            (0, _) => 0,
            (2.., Some(_)) => 2,
            _ => 1,
        };
        let Some(last) = self.partial_wrapped.last() else { return false };
        let [row] = &last.spans[inserted.min(last.spans.len())..] else { return false };
        let len = row.content.len();
        let Some(start) = old_end.checked_sub(len).filter(|&s| s >= g.content_at) else { return false };
        let region = &partial.as_bytes()[start..old_end];
        if row.style != g.style || region != row.content.as_bytes() || !region.iter().all(|b| (0x20..0x7f).contains(b)) {
            return false;
        }
        self.partial_wrapped.pop();
        let bytes = partial.as_bytes();
        let avail = self.width.max(8) as usize - g.indent;
        let mut from = start;
        while from < bytes.len() {
            let end = (from + avail).min(bytes.len());
            let cut = if end == bytes.len() {
                end
            } else {
                bytes[from + 1..end].iter().rposition(|&b| b == b' ').map_or(end, |s| from + s + 2)
            };
            let mut spans = Vec::with_capacity(inserted + 1);
            if let (2.., Some(rail)) = (g.indent, g.rail) {
                spans.push(Span::styled("│ ", rail));
                spans.push(Span::raw(" ".repeat(g.indent - 2)));
            } else if g.indent > 0 {
                spans.push(Span::raw(" ".repeat(g.indent)));
            }
            spans.push(Span::styled(partial[from..cut].to_owned(), g.style));
            self.partial_wrapped.push(Line::from(spans));
            from = cut;
        }
        #[cfg(test)]
        GROWN.with(|n| n.set(n.get() + 1));
        true
    }

    fn commit_complete_lines(&mut self, text: &str) {
        let scanned = self.text_len.max(self.committed_bytes);
        let Some(last_nl) = text[scanned..].rfind('\n') else {
            return;
        };
        let commit_end = scanned + last_nl + 1;
        for raw in text[self.committed_bytes..commit_end].split_inclusive('\n') {
            let line = raw
                .strip_suffix('\n')
                .map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
            if let Some(rendered) = render_line(line, &mut self.state) {
                self.complete_md.push(rendered);
            }
        }
        self.committed_bytes = commit_end;
    }

    pub fn finish(&mut self, text: &str) -> Vec<Line<'static>> {
        if text.len() < self.text_len {
            self.clear();
        }
        self.commit_complete_lines(text);
        let partial = &text[self.committed_bytes..];
        if !partial.is_empty() {
            if let Some(line) = render_line(partial, &mut self.state) {
                self.complete_md.push(line);
            }
        }
        let finished = std::mem::take(&mut self.complete_md);
        self.clear();
        finished
    }

    #[cfg(test)]
    pub fn copy_into(&self, out: &mut Vec<Line<'static>>) {
        out.clear();
        out.extend(self.complete_wrapped.iter().chain(&self.partial_wrapped).cloned());
    }
}

fn indent_cells(lead: &str) -> usize {
    lead.chars()
        .map(|ch| if ch == '\t' { TAB_WIDTH } else { 1 })
        .sum()
}

fn strip_heading(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6)
        .contains(&hashes)
        .then(|| line[hashes..].strip_prefix(' '))
        .flatten()
}

fn inline(text: &str, base: Style) -> Vec<Span<'static>> {
    let bytes = text.as_bytes();
    let Some(mut i) = text.find(['`', '*']) else {
        return vec![Span::styled(text.to_owned(), base)];
    };
    let mut spans = Vec::new();
    let mut plain_start = 0usize;

    while let Some(rel) = text[i..].find(['`', '*']) {
        i += rel;
        let hit = if bytes[i] == b'`' {
            text[i + 1..]
                .find('`')
                .map(|e| (i, i + 2 + e, i + 2 + e, base.fg(theme::CODE)))
        } else if bytes.get(i + 1) == Some(&b'*') {
            text[i + 2..].find("**").map(|e| {
                (
                    i + 2,
                    i + 2 + e,
                    i + 4 + e,
                    base.add_modifier(Modifier::BOLD),
                )
            })
        } else {
            text[i + 1..].find('*').filter(|&e| e > 0).map(|e| {
                (
                    i + 1,
                    i + 1 + e,
                    i + 2 + e,
                    base.add_modifier(Modifier::ITALIC),
                )
            })
        };
        if let Some((start, end, next, style)) = hit {
            if plain_start < i {
                spans.push(Span::styled(text[plain_start..i].to_owned(), base));
            }
            spans.push(Span::styled(text[start..end].to_owned(), style));
            i = next;
            plain_start = i;
        } else {
            i += 1;
        }
    }
    if plain_start < text.len() {
        spans.push(Span::styled(text[plain_start..].to_owned(), base));
    }
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

#[cfg(test)]
pub(crate) mod stream_reference;

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(ls: &[Line]) -> Vec<String> { ls.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect() }
    fn sig(ls: &[Line]) -> Vec<Vec<(String, Style)>> { ls.iter().map(|l| l.spans.iter().map(|s| (s.content.to_string(), s.style)).collect()).collect() }

    #[test]
    fn markdown_blocks_streaming_chunks_resize_and_finish() {
        assert_eq!(
            plain(&render("# Title\n###### Six\n####### Seven\n- item\n---\n```rust ignore\nfn a() {}\n```\n```\nplain\n```\ndone")),
            ["Title", "Six", "####### Seven", "• item", &"─".repeat(24), "│ rust", "│ fn a() {}", "│ plain", "done"]
        );
        let tab = " ".repeat(TAB_WIDTH);
        assert_eq!(plain(&render("\tpara\n\t- item\n \tmixed")), [format!("{tab}para"), format!("{tab}• item"), format!(" {tab}mixed")]);
        let spans = inline("*a* and **bold** then 2 ** 3 and `code`", Style::default());
        assert_eq!(spans.iter().map(|s| s.content.as_ref()).collect::<Vec<_>>(), ["a", " and ", "bold", " then 2 ** 3 and ", "`code`"]);
        assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC) && spans[2].style.add_modifier.contains(Modifier::BOLD));

        for text in [
            "a\r\nb\r\n",
            "# T\n\n- a\n- b\n\n**bold** `code` *it* 漢字 🦀\n",
            "intro\n```rust\nfn main() {\n    let v = f(x, y);\n}\n```\ntail wraps here\n",
            "```\nplain\n```\n\tTab `c`\n> quote wraps\n",
        ] {
            let batch = wrap_lines(&render(text), 30);
            for ch in [1usize, 5, text.len()] {
                let (mut sm, mut end, mut out) = (StreamingMarkdown::default(), 0, Vec::new());
                while end < text.len() {
                    let mut next = (end + ch.max(1)).min(text.len());
                    while !text.is_char_boundary(next) { next += 1; }
                    sm.update(&text[..next], 30);
                    end = next;
                }
                sm.copy_into(&mut out);
                assert_eq!(sig(&out), sig(&batch));
            }
        }
        let mut sm = StreamingMarkdown::default();
        let mut out = Vec::new();
        sm.update("first\npart", 40);
        sm.update("first\npart2\nnext", 40);
        assert_eq!((sm.rows().0.len(), sm.rows().1.len()), (2, 1));
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render("first\npart2\nnext"), 40)));
        let complete = "intro\n```rust\nfn main() {\n    x();\n}\n```\nend";
        let mut sm2 = StreamingMarkdown::default();
        sm2.update(&complete[..complete.find("x()").unwrap()], 80);
        sm2.update(&complete[..complete.find("x()").unwrap()], 24);
        assert_eq!(sig(&sm2.finish(complete)), sig(&render(complete)));
        assert_eq!(sm2.text_len(), 0);
        sm2.update("longer text\nwith two lines\n", 40);
        assert_eq!(plain(&sm2.finish("short")), ["short"]);
        sm2.clear();
        assert_eq!(sm2.text_len(), 0);
    }

    #[test]
    fn a_growing_partial_line_rewraps_only_its_last_row_and_matches_the_full_wrap() {
        use stream_reference::OldStreamingMarkdown;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n.max(1) as u64) as usize
        };
        const HEADS: &[&str] = &[
            "", "", "- ", "  - ", "* ", "1. ", "123) ", "12", "> ", "# ", "### ", "####### ", "#", "-", "--", "---", ">", "    ", "\t",
            "\t- ", "        ", "│ ", "• ", "  12. ", " ", "``", "`", "x",
        ];
        const BODY: &[&str] = &["ab", "cdefgh", " ", "  ", "{\"k\":1,", "QUJD", "9", ".", ")", "|", "x y", "-", "#"];
        const RARE: &[&str] = &["`", "*", "**", "漢字", "e\u{301}", "\u{301}", "🦀", "\u{200d}💻", "\r", "é", "\u{fe0f}", "\x0c", "\t"];
        let (mut steps, grown_before) = (0, GROWN.with(|n| n.get()));
        let mut fallbacks = 0;
        for round in 0..if cfg!(debug_assertions) { 500 } else { 2_000 } {
            let fence = round % 3 == 0;
            let mut text = String::from(if fence { "intro\n```rust\n" } else { "intro\n" });
            text.push_str(HEADS[below(HEADS.len())]);
            let mut width = [8u16, 9, 10, 12, 17, 24, 40, 79, 120, 200, 3][below(11)];
            let mut sm = StreamingMarkdown::default();
            for _ in 0..below(250) + 1 {
                let piece_count = below(4) + 1;
                for _ in 0..piece_count {
                    let piece = if below(25) == 0 { RARE[below(RARE.len())] } else { BODY[below(BODY.len())] };
                    text.push_str(piece);
                }
                if below(30) == 0 {
                    width = (below(200) + 1) as u16;
                }
                if below(80) == 0 {
                    text.push('\n');
                }
                let before = GROWN.with(|n| n.get());
                sm.update(&text, width);
                let (mut whole, mut want, mut got) = (OldStreamingMarkdown::default(), Vec::new(), Vec::new());
                whole.update(&text, width);
                whole.sync_into(&mut want, 0);
                sm.copy_into(&mut got);
                assert_eq!(got, want, "round {round} width {width} text {text:?}");
                fallbacks += usize::from(GROWN.with(|n| n.get()) == before);
                steps += 1;
            }
        }
        let grown = GROWN.with(|n| n.get()) - grown_before;
        println!("MEASURE a_growing_partial_line_rewraps_only_its_last_row steps={steps} grown={grown} full={fallbacks}");
        assert!(grown > steps / 4 && fallbacks > steps / 10, "{grown} of {steps} updates grew the last row");
    }

    #[test]
    fn a_150_kb_unbroken_line_streams_at_a_few_allocations_a_token() {
        use stream_reference::OldStreamingMarkdown;
        const BYTES: usize = 150_000;
        const TOKEN: usize = 12;
        let json: String = (0..).map(|i| format!("{{\"id\":{i},\"tag\":\"QUJDREVGR0g\"}},")).take_while({
            let mut n = 0;
            move |s: &String| { n += s.len(); n <= BYTES }
        }).collect();
        for (head, fence) in [("", false), ("- ", false), ("    ", true)] {
            let reply = format!("{}{head}{json}", if fence { "```json\n" } else { "" });
            let (mut sm, mut old) = (StreamingMarkdown::default(), OldStreamingMarkdown::default());
            let (mut most, mut grown, mut updates) = (0, GROWN.with(|n| n.get()), 0);
            let (mut new_time, mut old_time) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
            for end in (TOKEN..reply.len()).step_by(TOKEN) {
                let allocations = crate::allocations();
                let started = std::time::Instant::now();
                sm.update(&reply[..end], 118);
                new_time += started.elapsed();
                if end > reply.len() / 2 {
                    most = most.max(crate::allocations() - allocations);
                    updates += 1;
                }
                if end % (TOKEN * 400) == 0 || end + TOKEN >= reply.len() {
                    let started = std::time::Instant::now();
                    old.update(&reply[..end], 118);
                    old_time += started.elapsed() * 400;
                    let (mut want, mut got) = (Vec::new(), Vec::new());
                    old.sync_into(&mut want, 0);
                    sm.copy_into(&mut got);
                    assert_eq!(got, want, "{head:?} at {end} bytes");
                }
            }
            grown = GROWN.with(|n| n.get()) - grown;
            let tokens = reply.len() / TOKEN;
            println!(
                "MEASURE a_150_kb_unbroken_line_streams_at_a_few_allocations_a_token head={head:?} fence={fence} tokens={tokens} grown={grown} \
                 most allocations an update={most} whole update ~{:.1} us, grown update {:.1} us",
                old_time.as_secs_f64() * 1e6 / tokens as f64,
                new_time.as_secs_f64() * 1e6 / tokens as f64
            );
            assert!(grown + 20 >= tokens, "{grown} of {tokens} updates grew the last row");
            assert!(updates > 0 && most <= 8, "an update of the line's second half allocated {most} times");
        }
    }
}
