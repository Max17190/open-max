use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;
use crate::ui::text::TAB_WIDTH;
use crate::ui::transcript::wrap_lines;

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
}

impl StreamingMarkdown {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn text_len(&self) -> usize {
        self.text_len
    }

    pub fn update(&mut self, text: &str, width: u16) {
        if text.len() < self.text_len {
            self.clear();
        }
        let width_changed = width != self.width;
        self.width = width;
        self.commit_complete_lines(text);

        if width_changed {
            self.complete_wrapped = wrap_lines(&self.complete_md, width);
            self.wrapped_md = self.complete_md.len();
        } else if self.wrapped_md < self.complete_md.len() {
            self.complete_wrapped
                .extend(wrap_lines(&self.complete_md[self.wrapped_md..], width));
            self.wrapped_md = self.complete_md.len();
        }

        self.partial_wrapped.clear();
        let partial = &text[self.committed_bytes..];
        if !partial.is_empty() {
            let mut tmp = LineState {
                in_fence: self.state.in_fence,
            };
            if let Some(line) = render_line(partial, &mut tmp) {
                self.partial_wrapped = wrap_lines(&[line], width);
            }
        }
        self.text_len = text.len();
    }

    fn commit_complete_lines(&mut self, text: &str) {
        let Some(last_nl) = text[self.committed_bytes..].rfind('\n') else {
            return;
        };
        let commit_end = self.committed_bytes + last_nl + 1;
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

    pub fn sync_into(&self, out: &mut Vec<Line<'static>>, stable_complete: usize) -> usize {
        let stable = stable_complete
            .min(self.complete_wrapped.len())
            .min(out.len());
        out.truncate(stable);
        out.reserve(self.complete_wrapped.len() - stable + self.partial_wrapped.len());
        out.extend(self.complete_wrapped[stable..].iter().cloned());
        out.extend(self.partial_wrapped.iter().cloned());
        self.complete_wrapped.len()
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
        let _ = self.sync_into(out, 0);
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
        let st = sm.sync_into(&mut out, 0);
        sm.update("first\npart2\nnext", 40);
        assert_eq!(sm.sync_into(&mut out, st), 2);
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
}
