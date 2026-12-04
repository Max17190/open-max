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

    fn plain(lines: &[Line]) -> Vec<String> {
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
    fn renders_headings_bullets_and_code_fence() {
        let lines = render("# Title\n- item one\n```rust\nfn main() {}\n```\ndone");
        let texts = plain(&lines);
        assert_eq!(texts[0], "Title");
        assert_eq!(texts[1], "• item one");
        assert_eq!(texts[2], "│ rust");
        assert_eq!(texts[3], "│ fn main() {}");
        assert_eq!(texts[4], "done");
    }

    #[test]
    fn inline_styles_do_not_lose_text() {
        let lines = render("mix of `code`, **bold**, *italic*, and plain");
        assert_eq!(plain(&lines)[0], "mix of `code`, bold, italic, and plain");
        let code = lines[0]
            .spans
            .iter()
            .find(|span| span.content == "`code`")
            .unwrap();
        assert!(code.style.bg.is_none());
        let quoted = render("> see `PLAN.md` first");
        let code = quoted[0]
            .spans
            .iter()
            .find(|span| span.content == "`PLAN.md`")
            .unwrap();
        assert_ne!(code.style.fg, Some(theme::DIM));
    }

    #[test]
    fn inline_code_carries_no_plate_or_weight() {
        let lines = render("run `--recall` before reading `PLAN.md`");
        for name in ["`--recall`", "`PLAN.md`"] {
            let span = lines[0]
                .spans
                .iter()
                .find(|span| span.content == name)
                .unwrap_or_else(|| panic!("no span for {name}"));
            assert!(
                !span
                    .style
                    .add_modifier
                    .intersects(Modifier::REVERSED | Modifier::BOLD | Modifier::UNDERLINED),
                "{name} carries heavy emphasis: {:?}",
                span.style,
            );
        }
    }

    #[test]
    fn every_heading_level_drops_its_hashes_and_a_tab_indent_keeps_its_width() {
        for level in 1..=6 {
            let lines = render(&format!("{} Title", "#".repeat(level)));
            assert_eq!(plain(&lines), ["Title"], "level {level}");
            assert_eq!(lines[0].spans[0].style, theme::ACCENT_BOLD, "level {level}");
        }
        assert_eq!(plain(&render("####### seven")), ["####### seven"]);
        let tab = " ".repeat(TAB_WIDTH);
        assert_eq!(
            plain(&render("\tpara\n\t- item\n \tmixed")),
            [
                format!("{tab}para"),
                format!("{tab}• item"),
                format!(" {tab}mixed")
            ],
        );
    }

    #[test]
    fn an_opening_fence_shows_its_language_and_a_closing_one_shows_nothing() {
        let lines = render("```rust ignore\nfn a() {}\n```\n```\nplain\n```");
        assert_eq!(plain(&lines), ["│ rust", "│ fn a() {}", "│ plain"]);
        assert_eq!(lines[0].spans[1].style, FENCE_LABEL);
        assert_ne!(
            lines[1].spans[1].style, FENCE_LABEL,
            "code never carries the label's style"
        );
    }

    const SNAPSHOT_REPLY: &str = concat!(
        "# Cache misses on every request\n",
        "\n",
        "## Cause\n",
        "\n",
        "The key builder calls `normalize_path` twice, so `cache.get(&key)` never finds the entry the previous request stored under the once-normalized key.\n",
        "\n",
        "### Where\n",
        "#### In the builder\n",
        "##### Details\n",
        "###### Notes\n",
        "\n",
        "- `src/cache/key.rs` builds the key\n",
        "  - nested: the second call runs inside `with_prefix`\n",
        "\t- a tab-indented item keeps its indent\n",
        "\n",
        "\tA tab-indented paragraph keeps its indent as well, and wraps under it when it runs long.\n",
        "\n",
        "> Check `PLAN.md` before changing the key format.\n",
        "\n",
        "```rust\n",
        "fn build_key(path: &Path) -> Key {\n",
        "    let normalized = normalize_path(&normalize_path(path)).to_string_lossy();\n",
        "    let entry = Key::new(normalized.into_owned(), CACHE_VERSION, Duration::from_secs(DEFAULT_TTL_SECONDS));\n",
        "\tentry.with_prefix(CACHE_PREFIX)\n",
        "}\n",
        "```\n",
        "\n",
        "```\n",
        "plain block with no language\n",
        "```\n",
        "\n",
        "Run `cargo test -p cache` to confirm.\n",
    );

    fn snapshot_rows(width: u16) -> String {
        let mut transcript = crate::ui::transcript::Transcript::new();
        transcript.set_width(width);
        transcript.push_assistant(render(SNAPSHOT_REPLY));
        let rows: Vec<String> = plain(&transcript.lines())
            .iter()
            .map(|row| row.trim_end().to_string())
            .collect();
        rows.join("\n") + "\n"
    }

    #[test]
    fn a_rendered_reply_matches_its_snapshot_at_60_80_and_120_columns() {
        let snapshots = [
            (60, include_str!("snapshots/markdown-60.txt")),
            (80, include_str!("snapshots/markdown-80.txt")),
            (120, include_str!("snapshots/markdown-120.txt")),
        ];
        let write = std::env::var_os("OPENMAX_WRITE_MARKDOWN_SNAPSHOTS").is_some();
        for (width, committed) in snapshots {
            let rows = snapshot_rows(width);
            if write {
                let path = format!(
                    "{}/src/ui/snapshots/markdown-{width}.txt",
                    env!("CARGO_MANIFEST_DIR")
                );
                std::fs::write(path, &rows).unwrap();
                continue;
            }
            assert_eq!(
                rows, committed,
                "the reply at {width} columns differs from its snapshot:\n{rows}"
            );
            for chunk in [1, 5, 12] {
                let mut out = Vec::new();
                feed(SNAPSHOT_REPLY, chunk, width).copy_into(&mut out);
                assert_eq!(
                    sig(&out),
                    sig(&wrap_lines(&render(SNAPSHOT_REPLY), width)),
                    "streaming in {chunk}-byte deltas at {width} columns differs from one pass",
                );
            }
        }
    }

    #[test]
    fn unclosed_markers_stay_literal() {
        let lines = render("a * lone star and `tick");
        assert_eq!(plain(&lines)[0], "a * lone star and `tick");
    }

    #[test]
    fn a_bare_double_star_is_text_and_leading_bold_drops_its_markers() {
        let spans = inline("**bold** then 2 ** 3", Style::default());
        let texts: Vec<&str> = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, ["bold", " then 2 ** 3"]);
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn italic_before_bold_keeps_both() {
        let spans = inline("*a* and **b**", Style::default());
        let texts: Vec<&str> = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, ["a", " and ", "b"]);
        assert!(spans[0].style.add_modifier.contains(Modifier::ITALIC));
        assert!(spans[2].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn rules_draw_and_paragraphs_keep_exactly_their_indent() {
        for rule in ["---", "***"] {
            assert_eq!(plain(&render(rule)), ["─".repeat(24)]);
        }
        let lines = render("  indented\nflush");
        let spans: Vec<Vec<&str>> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();
        assert_eq!(spans, [vec!["  ", "indented"], vec!["flush"]]);
    }

    #[test]
    fn finishing_on_a_shorter_text_renders_it_from_scratch() {
        let mut sm = StreamingMarkdown::default();
        sm.update("an earlier, longer reply\nwith two lines\n", 40);
        assert_eq!(plain(&sm.finish("new")), ["new"]);
    }

    fn sig(lines: &[Line]) -> Vec<Vec<(String, Style)>> {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| (s.content.to_string(), s.style))
                    .collect()
            })
            .collect()
    }

    fn feed(text: &str, chunk: usize, width: u16) -> StreamingMarkdown {
        let mut sm = StreamingMarkdown::default();
        let mut end = 0;
        while end < text.len() {
            let mut next = (end + chunk.max(1)).min(text.len());
            while !text.is_char_boundary(next) {
                next += 1;
            }
            sm.update(&text[..next], width);
            end = next;
        }
        if text.is_empty() {
            sm.update("", width);
        }
        sm
    }

    #[test]
    fn streaming_commit_matches_batch_for_any_chunking() {
        let samples = [
            "hello world this is a fairly long line that should wrap somewhere nice\n",
            "windows first line\r\nwindows second line\r\n",
            "# Title\n\n- one\n- two\n\nsome **bold** and `code` and *italic* text here\n",
            "intro\n```rust\nfn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n```\ndone\n",
            "```\nplain block line one\nno language given here\n```\ntrailing prose\n",
            "##### five\n###### six\n\tTabbed `code` para\n\t- tab bullet\n```sh\n\tmake all\n```\n",
            "> a quoted line that is long enough to wrap at a narrow width for sure\n",
            "```rust\n        let value = compute(input, &config).map(|v| v * 2);\n```\n",
        ];
        for text in samples {
            let batch = wrap_lines(&render(text), 30);
            for chunk in [1usize, 3, 7, text.len()] {
                let sm = feed(text, chunk, 30);
                let mut out = Vec::new();
                sm.copy_into(&mut out);
                assert_eq!(
                    sig(&out),
                    sig(&batch),
                    "streaming != batch for text={text:?} chunk={chunk}"
                );
            }
        }
    }

    #[test]
    fn streaming_partial_code_line_is_visible_then_commits() {
        let mut sm = StreamingMarkdown::default();
        sm.update("```rust\nlet x = 1;", 40);
        let mut out = Vec::new();
        sm.copy_into(&mut out);
        let joined: String = out
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            joined.contains("let x = 1;"),
            "partial line hidden: {joined:?}"
        );

        let full = "```rust\nlet x = 1;\n";
        sm.update(full, 40);
        let mut out2 = Vec::new();
        sm.copy_into(&mut out2);
        assert_eq!(sig(&out2), sig(&wrap_lines(&render(full), 40)));
    }

    #[test]
    fn streaming_sync_reuses_complete_prefix_and_replaces_partial_suffix() {
        let mut sm = StreamingMarkdown::default();
        let mut out = Vec::new();

        sm.update("first complete line\npartial", 40);
        let stable = sm.sync_into(&mut out, 0);
        assert_eq!(stable, 1);
        let complete_prefix = sig(&out[..stable]);

        sm.update("first complete line\npartial grows", 40);
        let stable = sm.sync_into(&mut out, stable);
        assert_eq!(stable, 1);
        assert_eq!(sig(&out[..stable]), complete_prefix);
        assert_eq!(
            sig(&out),
            sig(&wrap_lines(
                &render("first complete line\npartial grows"),
                40
            )),
        );

        sm.update("first complete line\npartial grows\nnext", 40);
        let stable = sm.sync_into(&mut out, stable);
        assert_eq!(stable, 2);
        assert_eq!(
            sig(&out),
            sig(&wrap_lines(
                &render("first complete line\npartial grows\nnext"),
                40
            )),
        );
    }

    #[test]
    fn streaming_resize_rewraps_and_matches_batch() {
        let text = "```rust\nfn main() { let a = 1; let b = 2; let c = 3; done(a, b, c); }\n```\n";
        let mut sm = StreamingMarkdown::default();
        sm.update(text, 80);
        sm.update(text, 24);
        let mut out = Vec::new();
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render(text), 24)));
    }

    #[test]
    fn streaming_resize_midstream_then_continue_matches_batch() {
        let text = "intro line\n```rust\nfn a() { one(); }\nfn b() { two(); }\nfn c() { three(); }\n```\ntrailing prose that is long enough to wrap narrowly\n";
        let mid = text.find("fn c").unwrap();
        let mut sm = StreamingMarkdown::default();
        sm.update(&text[..mid], 80);
        sm.update(&text[..mid], 30);
        sm.update(text, 30);
        let mut out = Vec::new();
        sm.copy_into(&mut out);
        assert_eq!(sig(&out), sig(&wrap_lines(&render(text), 30)));
    }

    #[test]
    fn streaming_clears_on_reset() {
        let mut sm = StreamingMarkdown::default();
        sm.update("hello there\n", 20);
        assert_ne!(sm.text_len(), 0);
        sm.clear();
        let mut out = Vec::new();
        sm.copy_into(&mut out);
        assert!(out.is_empty());
        assert_eq!(sm.text_len(), 0);
        sm.update("longer text again\n", 20);
        sm.update("short\n", 20);
        let mut out2 = Vec::new();
        sm.copy_into(&mut out2);
        assert_eq!(sig(&out2), sig(&wrap_lines(&render("short\n"), 20)));
    }

    #[test]
    fn finishing_promotes_incremental_markdown_and_commits_the_unpainted_tail() {
        let complete = "intro\n```rust\nfn main() {\n    println!(\"done\");\n}\n```\nfinal prose";
        let painted = complete.find("    println!").unwrap();
        let mut sm = StreamingMarkdown::default();
        sm.update(&complete[..painted], 24);

        let finished = sm.finish(complete);

        assert_eq!(sig(&finished), sig(&render(complete)));
        assert_eq!(sm.text_len(), 0);
        let mut stream = Vec::new();
        sm.copy_into(&mut stream);
        assert!(stream.is_empty());
    }

    #[test]
    #[ignore]
    fn measure_stream_render_cost() {
        use std::time::Instant;

        let w: u16 = 100;
        let mut reply = String::from("Here is the implementation you asked for.\n\n```rust\n");
        for i in 0..220 {
            reply.push_str(&format!(
                "    let value_{i} = compute(input_{i}, &config).map(|v| v * {i}).unwrap_or_default();\n"
            ));
        }
        reply.push_str("```\n\nThat should cover every case cleanly.\n");
        let lines: Vec<&str> = reply.split_inclusive('\n').collect();
        let deltas: Vec<&str> = reply
            .as_bytes()
            .chunks(8)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect();

        let mut acc = String::new();
        let t0 = Instant::now();
        for l in &lines {
            acc.push_str(l);
            let md = render(&acc);
            let wrapped = wrap_lines(&md, w);
            std::hint::black_box(&wrapped);
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1e3;

        let mut acc = String::new();
        let mut sm = StreamingMarkdown::default();
        let mut buf = Vec::new();
        let t0 = Instant::now();
        for delta in &deltas {
            acc.push_str(delta);
            sm.update(&acc, w);
            sm.copy_into(&mut buf);
            std::hint::black_box(&buf);
        }
        let clone_all_ms = t0.elapsed().as_secs_f64() * 1e3;

        let mut acc = String::new();
        let mut sm = StreamingMarkdown::default();
        let mut buf = Vec::new();
        let mut stable = 0;
        let t0 = Instant::now();
        for delta in &deltas {
            acc.push_str(delta);
            sm.update(&acc, w);
            stable = sm.sync_into(&mut buf, stable);
            std::hint::black_box(&buf);
        }
        let suffix_sync_ms = t0.elapsed().as_secs_f64() * 1e3;

        let t0 = Instant::now();
        let batch_finished = render(&reply);
        let batch_finish_ms = t0.elapsed().as_secs_f64() * 1e3;

        let provider_finished = reply.clone();
        let t0 = Instant::now();
        assert_eq!(
            std::hint::black_box(reply.as_str()),
            std::hint::black_box(provider_finished.as_str())
        );
        let promoted = sm.finish(&provider_finished);
        let promote_finish_ms = t0.elapsed().as_secs_f64() * 1e3;
        assert_eq!(sig(&promoted), sig(&batch_finished));

        eprintln!("MEASURE stream_lines={}", lines.len());
        eprintln!("MEASURE stream_deltas={}", deltas.len());
        eprintln!("MEASURE old_full_rerender_ms={old_ms:.3}");
        eprintln!("MEASURE incremental_clone_all_ms={clone_all_ms:.3}");
        eprintln!("MEASURE incremental_suffix_sync_ms={suffix_sync_ms:.3}");
        eprintln!("MEASURE completion_batch_render_ms={batch_finish_ms:.3}");
        eprintln!("MEASURE completion_promote_ms={promote_finish_ms:.3}");
        eprintln!(
            "MEASURE suffix_sync_speedup={:.1}x",
            clone_all_ms / suffix_sync_ms.max(1e-6)
        );
        eprintln!(
            "MEASURE total_speedup={:.1}x",
            old_ms / suffix_sync_ms.max(1e-6)
        );
        eprintln!(
            "MEASURE completion_speedup={:.1}x",
            batch_finish_ms / promote_finish_ms.max(1e-6)
        );
    }
}
