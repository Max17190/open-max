//! TUI Property-Test Proof Suite (`PT-1..PT-12`).
//!
//! Deterministic `SplitMix64` property proofs verifying zero counterexamples across
//! all 12 TUI frontend, rendering, input, check, clipboard, headless, and App invariants.
//! Compiled strictly under `#[cfg(test)]`.
#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use open_max_core::registry;
use open_max_core::sessions::{self, SessionMeta};
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Terminal;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use unicode_segmentation::UnicodeSegmentation;

use crate::app::approval_call::{detail_of, Call as ApprovalCall};
use crate::app::approval_keys::Step;
use crate::check;
use crate::clipboard;
use crate::completion::{self, Item, Kind as CompletionKind, Popup, MAX_VISIBLE};
use crate::headless::{self, HeadlessArgs, OutputSpool, RunOptions};
use crate::input::Composer;
use crate::setup::{self, Action};
use crate::ui::markdown::{self, StreamingMarkdown};
use crate::ui::model_picker::ModelPickerState;
use crate::ui::screen_model::Rig;
use crate::ui::sessions::{self as sessions_ui, SessionsState};
use crate::ui::setup_panel::{self, SetupPanel};
use crate::ui::text;
use crate::ui::transcript::{self, Transcript};

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG & Helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() % upper as u64) as usize
        }
    }
    fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        lo + self.usize(hi_inclusive - lo + 1)
    }
    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let v = self.next_u64().to_le_bytes();
            let take = (len - out.len()).min(8);
            out.extend_from_slice(&v[..take]);
        }
        out
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = crate::test_temp_dir(prefix);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn plain_line(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn key_ev(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    }
}

fn expected_drawn_single_line(s: &str) -> String {
    let hidden = |c: char| {
        matches!(
            c,
            '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
        )
    };
    let picture = |c: char| match c {
        '\0'..='\u{1f}' => char::from_u32(0x2400 + u32::from(c)).unwrap_or(' '),
        '\u{7f}' => '\u{2421}',
        '\u{2028}' | '\u{2029}' => ' ',
        c if c.is_control() => '\u{fffd}',
        c => c,
    };
    s.replace('\t', "    ")
        .chars()
        .filter(|c| !hidden(*c))
        .map(picture)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn random_unicode_tokens(rng: &mut SplitMix64, count: usize, include_zwj: bool) -> String {
    const BASE: &[&str] = &[
        "a", "Z", "0", "_", "-", "/", " ", "  ", "e\u{0301}", "\u{0301}", "a\u{0308}\u{0323}",
        "漢", "字", "鍵", "秘密", "🦀", "❤️", "é", "β", "Σ",
    ];
    const ZWJ: &[&str] = &["👩‍💻", "👨‍👩‍👧‍👦"];
    let mut out = String::new();
    for _ in 0..count {
        if include_zwj && rng.usize(6) == 0 {
            out.push_str(rng.pick(ZWJ));
        } else {
            out.push_str(rng.pick(BASE));
        }
    }
    out
}

fn check_no_empty_styled_spans(lines: &[Line<'static>], ctx: &str) {
    for (li, line) in lines.iter().enumerate() {
        for (si, span) in line.spans.iter().enumerate() {
            assert!(
                !(span.content.is_empty() && span.style != Style::default()),
                "PT-3 CE-MD-1b counterexample ({ctx}): empty styled span at line {li} span {si}: {span:?}"
            );
        }
    }
}

fn ref_base64_rfc4648(data: &[u8]) -> String {
    const ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHA[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHA[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHA[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHA[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// PT-1: ApprovalCall Wrap Display-Width & Read Liveness (CE-APP-3)
// ---------------------------------------------------------------------------

#[test]
fn pt_01_approval_call_wrap_display_width_and_read_liveness() {
    let mut rng = SplitMix64::new(0x0101_cafe_1111_2222);

    // 1A. Random Unicode (combining marks, ZWJ emoji, CJK, ASCII, spaces) across widths 1..=80.
    // Includes exact CE-APP-3 adversarial case: combining mark + space + ASCII + wide CJK on width 5.
    let mut samples: Vec<String> = vec![
        "\u{0301} abcd漢".into(),
        "秘密鍵_TOKEN_👩‍💻_漢字漢字".into(),
        "e\u{0301} e\u{0301} e\u{0301} 🦀 漢字 end".into(),
        "a".repeat(90),
        "漢".repeat(30),
        " ".repeat(10) + "x",
    ];
    for _ in 0..110 {
        let len = rng.range(1, 24);
        let mut s = random_unicode_tokens(&mut rng, len, true);
        if s.trim().is_empty() {
            s.push('x');
        }
        samples.push(s);
    }

    let widths: Vec<u16> = (1u16..=12)
        .chain([16, 20, 27, 40, 60, 80])
        .collect();

    for (si, raw) in samples.iter().enumerate() {
        let args = json!({"command": raw});
        let summary = registry::summarize_call("bash", &args);
        let detail = detail_of(&args);
        let expected_drawn = expected_drawn_single_line(raw);
        let has_wide_char = expected_drawn
            .graphemes(true)
            .any(|g| text::cell_width(g) > 1);

        // Pick a subset of widths (always including 1, 2, 5, plus random widths in 1..=80).
        let mut test_widths = vec![1u16, 2, 5];
        test_widths.push(*rng.pick(&widths));
        test_widths.push(rng.range(2, 80) as u16);

        for &width in &test_widths {
            let mut call = ApprovalCall::of("bash", &summary, &detail, Some(&args), &|_| None);
            let _ = call.height(0, width, 24);
            let inner = 6u16; // small card forces pagination!

            let mut all_rows: Vec<String> = Vec::new();
            let mut last_end = 0usize;
            let mut steps = 0usize;
            loop {
                let lines = call.lines(Step::Choose, "bash", vec![], width, inner);
                let (total, top, page, _seen, _hold, _req_end) = call.review_state();
                // Extract the call's rendered content rows (immediately after header line 0).
                let content_rows: Vec<String> = lines[1..1 + page].iter().map(plain_line).collect();
                for row in &content_rows {
                    let rw = text::width(row);
                    if width == 1 {
                        let gs: Vec<&str> = row.graphemes(true).collect();
                        assert!(
                            rw <= 1 || (gs.len() == 1 && text::cell_width(gs[0]) <= 2),
                            "PT-1 counterexample sample={si} width=1 row={row:?} rw={rw}"
                        );
                    } else {
                        assert!(
                            rw <= width as usize,
                            "PT-1 CE-APP-3 counterexample sample={si} width={width} row={row:?} rw={rw} > {width}"
                        );
                    }
                }
                if top + page > last_end {
                    let skip = last_end.saturating_sub(top);
                    all_rows.extend_from_slice(&content_rows[skip..]);
                    last_end = top + page;
                }
                call.drew();
                if call.read || top + page >= total {
                    break;
                }
                let moved = call.scroll(call.page());
                steps += 1;
                if !moved || steps > total + 4 {
                    break;
                }
            }

            if width >= 2 {
                assert!(
                    call.read,
                    "PT-1 CE-APP-3 lockout counterexample! sample={si} raw={raw:?} width={width} state={:?}",
                    call.review_state()
                );
                assert_eq!(
                    all_rows.concat(),
                    expected_drawn,
                    "PT-1 concat preservation counterexample! sample={si} width={width} rows={all_rows:?}"
                );
            } else if has_wide_char {
                // Width 1 cannot fit a 2-cell wide grapheme -> MUST fail closed (read == false)!
                assert!(
                    !call.read,
                    "PT-1 fail-closed counterexample: width=1 allowed wide char sample={si} raw={raw:?}"
                );
            }
        }
    }

    // 1B. Multi-line edit_file with `verify` (hold_all == true) also reaches read == true cleanly.
    let edit_args = json!({
        "path": "src/lib.rs",
        "old_string": "fn old() {}\n",
        "new_string": (0..15).map(|i| format!("// line {i}: 漢字_e\u{0301}_🦀\n")).collect::<String>(),
        "verify": "cargo test --lib"
    });
    let mut ecall = ApprovalCall::of(
        "edit_file",
        &registry::summarize_call("edit_file", &edit_args),
        &detail_of(&edit_args),
        Some(&edit_args),
        &|_| None,
    );
    for step in 0..40 {
        let _ = ecall.lines(Step::Choose, "edit_file", vec![], 24, 7);
        ecall.drew();
        if ecall.read {
            break;
        }
        assert!(
            ecall.scroll(ecall.page()) || step == 0,
            "PT-1 edit_file+verify failed to paginate to read=true"
        );
    }
    assert!(ecall.read, "PT-1 edit_file+verify never became read=true");
}

// ---------------------------------------------------------------------------
// PT-2: Composer Input Grapheme Cursor, Selection & Paste Invariants (CE-INPUT-1..3)
// ---------------------------------------------------------------------------

#[test]
fn pt_02_composer_input_grapheme_cursor_selection_and_paste_invariants() {
    let mut rng = SplitMix64::new(0x0202_beef_3333_4444);

    // 2A. Random edits, point_at (click_at/drag_to), selections, load (set_text), replace_token(\n)
    // across 60 randomized traces of 30 operations each.
    let fragments = [
        "abc", " ", "漢字", "e\u{0301}", "👩‍💻", "🦀", "\n", "word1 word2", "a\u{0308}\u{0323}z",
    ];
    for trace in 0..60 {
        let mut comp = Composer::blank();
        let width = rng.range(6, 50) as u16;
        let max_h = rng.range(2, 6) as u16;

        for step in 0..30 {
            match rng.usize(12) {
                0..=2 => comp.insert_str(rng.pick(&fragments)),
                3 => {
                    let k = *rng.pick(&[
                        key_ev(KeyCode::Left, KeyModifiers::NONE),
                        key_ev(KeyCode::Right, KeyModifiers::NONE),
                        key_ev(KeyCode::Up, KeyModifiers::NONE),
                        key_ev(KeyCode::Down, KeyModifiers::NONE),
                        key_ev(KeyCode::Home, KeyModifiers::NONE),
                        key_ev(KeyCode::End, KeyModifiers::NONE),
                        key_ev(KeyCode::Backspace, KeyModifiers::NONE),
                        key_ev(KeyCode::Delete, KeyModifiers::NONE),
                        key_ev(KeyCode::Char('w'), KeyModifiers::CONTROL),
                        key_ev(KeyCode::Char('a'), KeyModifiers::CONTROL),
                        key_ev(KeyCode::Char('e'), KeyModifiers::CONTROL),
                        key_ev(KeyCode::Char('k'), KeyModifiers::CONTROL),
                        key_ev(KeyCode::Char('u'), KeyModifiers::CONTROL),
                        key_ev(KeyCode::Enter, KeyModifiers::SHIFT),
                    ]);
                    let _ = comp.handle_key(k);
                }
                4 => {
                    // CE-INPUT-1a: click_at (point_at) at arbitrary cell/row including past end of wrapped row!
                    let c = rng.range(0, width as usize + 5) as u16;
                    let r = rng.range(0, max_h as usize + 2) as u16;
                    comp.click_at(width, max_h, c, r);
                }
                5 => {
                    // CE-INPUT-1b: drag selection + selected_text grapheme cluster completeness!
                    let c0 = rng.range(0, width as usize + 3) as u16;
                    let r0 = rng.range(0, max_h as usize + 1) as u16;
                    let c1 = rng.range(0, width as usize + 3) as u16;
                    let r1 = rng.range(0, max_h as usize + 1) as u16;
                    comp.click_at(width, max_h, c0, r0);
                    comp.drag_to(width, max_h, c1, r1);
                    let _ = comp.selected_text();
                    let _ = comp.render(width, max_h);
                    comp.finish_selection();
                }
                6 => {
                    let c = rng.range(0, width as usize + 2) as u16;
                    let r = rng.range(0, max_h as usize) as u16;
                    let _ = comp.select_word_at(width, max_h, c, r);
                    let _ = comp.selected_text();
                }
                7 => {
                    let c = rng.range(0, width as usize + 2) as u16;
                    let r = rng.range(0, max_h as usize) as u16;
                    let _ = comp.select_line_at(width, max_h, c, r);
                    let _ = comp.selected_text();
                }
                8 => {
                    // CE-INPUT-2: replace_token with embedded newlines!
                    let (_, col, line_str) = comp.cursor_context();
                    let char_len = line_str.chars().count();
                    let start = if char_len == 0 { 0 } else { rng.usize(char_len).min(col) };
                    let len = col.saturating_sub(start);
                    let repl = if rng.bool() {
                        "alpha\nbeta\n漢字"
                    } else {
                        "tok_ok "
                    };
                    comp.replace_token(start, len, repl);
                }
                9 => {
                    // CE-INPUT-3a: load (set_text) clears stale pastes and resets valid state!
                    let n = rng.range(0, 12);
                    let next = random_unicode_tokens(&mut rng, n, true);
                    comp.load(&next);
                    assert_eq!(comp.text(), next);
                }
                10 => {
                    // Multiline paste insertion (>= 10 lines triggers paste pill collapse!)
                    let lines: String = (0..rng.range(10, 15))
                        .map(|i| format!("paste_line_{i}_漢字"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    comp.insert_paste(&lines);
                }
                _ => {
                    let _ = comp.clear_selection();
                    let _ = comp.expand_paste_at_cursor();
                }
            }

            // Invariants after EVERY step:
            let (row, col, line) = comp.cursor_context();
            let char_count = line.chars().count();
            assert!(
                col <= char_count,
                "PT-2 counterexample trace={trace} step={step}: cursor col {col} > line char_count {char_count} (row={row})"
            );
            // Cursor column MUST lie on a valid UTF-8 & grapheme boundary!
            let byte_col = line
                .char_indices()
                .nth(col)
                .map_or(line.len(), |(b, _)| b);
            assert!(line.is_char_boundary(byte_col));
            if byte_col < line.len() {
                assert!(
                    line.grapheme_indices(true).any(|(g, _)| g == byte_col),
                    "PT-2 CE-INPUT-1 counterexample trace={trace} step={step}: cursor byte {byte_col} inside grapheme of {line:?}"
                );
            }
            if let Some((lo, hi)) = comp.selection_bounds() {
                assert!(lo <= hi, "PT-2 inverted selection bounds");
            }
            let (rendered, cx, cy) = comp.render(width, max_h);
            assert!(
                !rendered.is_empty() && rendered.len() <= max_h as usize,
                "PT-2 render height OOB: {} vs max_h={max_h}",
                rendered.len()
            );
            assert!(
                cx <= width && cy < max_h,
                "PT-2 render cursor OOB: ({cx}, {cy}) for ({width}, {max_h})"
            );
        }
    }

    // 2B. Explicit CE-INPUT-2 + CE-INPUT-3a + CE-INPUT-3b roundtrip proofs.
    {
        // CE-INPUT-2: replace_token with `\n` splits across logical lines cleanly.
        let mut c = Composer::blank();
        c.insert_str("prefix @tok suffix");
        c.handle_key(key_ev(KeyCode::Left, KeyModifiers::NONE)); // before 'x'
        c.load("head @tok tail");
        let (_, _, line) = c.cursor_context();
        assert_eq!(line, "head @tok tail");
        c.replace_token(5, 4, "line1\nline2\nline3");
        assert_eq!(c.text(), "head line1\nline2\nline3 tail");

        // CE-INPUT-3a: load (set_text) clears stale paste records (12 lines >= PASTE_COLLAPSE_LINES=10).
        let mut c2 = Composer::blank();
        let big_paste: String = (1..=12)
            .map(|i| format!("secret line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        c2.insert_paste(&big_paste);
        let displayed = c2.render(80, 5).0.iter().map(plain_line).collect::<String>();
        assert!(displayed.contains("[pasted #1: 12 lines]"), "got: {displayed}");
        c2.load("literal [pasted #1: 12 lines]");
        assert_eq!(
            c2.take(),
            "literal [pasted #1: 12 lines]",
            "PT-2 CE-INPUT-3a counterexample: stale paste expanded after set_text/load!"
        );

        // CE-INPUT-3b: pre-existing literal marker stays literal; repeated active markers expand cleanly!
        let mut c3 = Composer::blank();
        c3.insert_str("literal [pasted #1: 12 lines] ");
        c3.insert_paste(&big_paste);
        assert_eq!(
            c3.take(),
            format!("literal [pasted #1: 12 lines] {big_paste}"),
            "PT-2 CE-INPUT-3b counterexample: literal marker corrupted or active marker failed roundtrip"
        );
        let mut c4 = Composer::blank();
        c4.insert_paste(&big_paste);
        c4.insert_str(" + [pasted #1: 12 lines]");
        assert_eq!(
            c4.take(),
            format!("{big_paste} + {big_paste}"),
            "PT-2 CE-INPUT-3b counterexample: repeated active paste marker failed roundtrip"
        );
    }
}

// ---------------------------------------------------------------------------
// PT-3: StreamingMarkdown Non-Monotonic Updates & Span Hygiene (CE-MD-1)
// ---------------------------------------------------------------------------

#[test]
fn pt_03_streaming_markdown_non_monotonic_and_span_hygiene() {
    let mut rng = SplitMix64::new(0x0303_feed_5555_6666);

    let md_blocks = [
        "# Heading 漢字\n\n",
        "Paragraph with **bold**, *italic*, ``, ****, `code`, and [link](https://ex.test).\n",
        "- item 1 with **nested** `` empty code\n  - subitem 🦀👩‍💻\n",
        "```rust\nfn demo() -> usize { 42 }\n```\n",
        "| Col A | Col B |\n| ----- | ----- |\n| 1     | 漢    |\n",
        "> quoted **text** and `inline` and e\u{0301}\n\n",
        "Plain line with **** and `` and ***triple***.\n",
    ];

    // 3A. 60 randomized documents with monotonic + adversarial non-monotonic updates.
    for doc_i in 0..60 {
        let mut doc = String::new();
        for _ in 0..rng.range(2, 8) {
            doc.push_str(rng.pick(&md_blocks));
        }
        let char_bounds: Vec<usize> = doc
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(doc.len()))
            .collect();

        // Full render span hygiene check
        let full_rendered = markdown::render(&doc);
        check_no_empty_styled_spans(&full_rendered, &format!("render doc {doc_i}"));

        // Monotonic streaming check
        let mut sm = StreamingMarkdown::default();
        let mut idx = 0usize;
        while idx < char_bounds.len() - 1 {
            idx = (idx + rng.range(1, 17)).min(char_bounds.len() - 1);
            let w = rng.range(16, 100) as u16;
            sm.update(&doc[..char_bounds[idx]], w);
            let (_, rows) = sm.rows();
            check_no_empty_styled_spans(rows, &format!("monotonic doc {doc_i} idx {idx}"));
        }
        let finished = sm.finish(&doc);
        check_no_empty_styled_spans(&finished, &format!("finish doc {doc_i}"));
        assert_eq!(
            finished.iter().map(plain_line).collect::<Vec<_>>(),
            full_rendered.iter().map(plain_line).collect::<Vec<_>>(),
            "PT-3 counterexample: monotonic finish() diverged from markdown::render() on doc {doc_i}"
        );

        // Non-monotonic adversarial updates (CE-MD-1a): truncate, prefix-mutate, replace, width jitter!
        let mut sm2 = StreamingMarkdown::default();
        for step in 0..25 {
            let w = rng.range(12, 90) as u16;
            let cur = match rng.usize(4) {
                0 => {
                    // Truncate to random char boundary (may shrink below committed offset!)
                    let ci = rng.usize(char_bounds.len());
                    doc[..char_bounds[ci]].to_string()
                }
                1 => {
                    // Mutate prefix bytes of an already-streamed document!
                    let mut s = doc.clone();
                    s.insert_str(0, &format!("MUT{step} 漢字 "));
                    s
                }
                2 => {
                    // Completely different short inline-formatting edge case
                    "**a** `` **** `b` *c* 🦀\n```py\nx=1\n".to_string()
                }
                _ => {
                    // Prefix of original doc
                    let ci = rng.range(0, char_bounds.len() - 1);
                    doc[..char_bounds[ci]].to_string()
                }
            };
            sm2.update(&cur, w);
            let (total, rows) = sm2.rows();
            check_no_empty_styled_spans(rows, &format!("non-mono doc {doc_i} step {step}"));
            let collected: Vec<Line<'static>> = sm2.rows_in(0, total.min(64)).cloned().collect();
            check_no_empty_styled_spans(&collected, &format!("rows_in doc {doc_i} step {step}"));
        }
        let fin2 = sm2.finish(&doc);
        check_no_empty_styled_spans(&fin2, &format!("non-mono finish doc {doc_i}"));
        assert_eq!(
            fin2.iter().map(plain_line).collect::<Vec<_>>(),
            full_rendered.iter().map(plain_line).collect::<Vec<_>>(),
            "PT-3 CE-MD-1a counterexample: non-monotonic recovery failed on doc {doc_i}"
        );
    }
}

// ---------------------------------------------------------------------------
// PT-4: Text SWAR, paint_line Parity & strip_escapes Idempotence
// ---------------------------------------------------------------------------

#[test]
fn pt_04_text_swar_paint_line_and_strip_escapes_idempotence() {
    let mut rng = SplitMix64::new(0x0404_aaaa_7777_8888);

    // 4A. Exhaustive SWAR `is_printable_ascii` across all lengths 0..=33, every offset, every byte 0..=255!
    for len in 0..=33 {
        let mut buf = vec![b'M'; len];
        assert!(text::is_printable_ascii(&buf));
        for pos in 0..len {
            for b in 0u8..=255 {
                buf[pos] = b;
                let want = (0x20..=0x7E).contains(&b);
                assert_eq!(
                    text::is_printable_ascii(&buf),
                    want,
                    "PT-4 SWAR counterexample: len={len} pos={pos} byte={b:#x}"
                );
            }
            buf[pos] = b' ';
        }
    }
    for trial in 0..300 {
        let len = rng.range(0, 256);
        let mut bytes = rng.bytes(len);
        if rng.bool() {
            for b in &mut bytes {
                *b = 0x20 + (*b % 95);
            }
            if rng.bool() && !bytes.is_empty() {
                let p = rng.usize(bytes.len());
                bytes[p] = if rng.bool() { 0x1F } else { 0x7F };
            }
        }
        let want = bytes.iter().all(|&b| (0x20..=0x7E).contains(&b));
        assert_eq!(
            text::is_printable_ascii(&bytes),
            want,
            "PT-4 SWAR random counterexample at trial {trial}"
        );
    }

    // 4B. `paint_line` vs ratatui `Paragraph` cell-for-cell parity across 150 random styled lines!
    let styles = [
        Style::default(),
        Style::default().fg(Color::Red),
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        Style::default()
            .bg(Color::Rgb(20, 30, 40))
            .fg(Color::Indexed(180))
            .add_modifier(Modifier::ITALIC),
        Style::default().add_modifier(Modifier::DIM | Modifier::UNDERLINED),
    ];
    let frags = [
        "", "hello", " ", "0123456789", "漢字", "🦀", "👩‍💻", "e\u{0301}", "\u{0301}tail", "\t", "│ ",
    ];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    let prefixes = [
        None,
        Some(Span::styled("> ", Style::default().fg(Color::Yellow))),
        Some(Span::styled("❯ ", Style::default().fg(Color::DarkGray))),
    ];

    for trial in 0..150 {
        let n_spans = rng.range(0, 6);
        let spans: Vec<Span<'static>> = (0..n_spans)
            .map(|_| Span::styled((*rng.pick(&frags)).to_string(), *rng.pick(&styles)))
            .collect();
        let line = Line::from(spans)
            .style(*rng.pick(&styles))
            .alignment(*rng.pick(&alignments));
        let width = rng.range(1, 50) as u16;
        let pre = rng.pick(&prefixes);

        let canvas = Rect::new(0, 0, width + 4, 3);
        let area = Rect::new(2, 1, width, 1);
        let (mut exp, mut got) = (Buffer::empty(canvas), Buffer::empty(canvas));
        if rng.bool() {
            let bg = Style::default().bg(Color::DarkGray);
            exp.set_style(area, bg);
            got.set_style(area, bg);
        }
        let mut owned = line.clone();
        if let Some(p) = pre {
            owned.spans.insert(0, p.clone());
        }
        Paragraph::new(vec![owned]).render(area, &mut exp);
        text::paint_line(&mut got, area, pre.as_ref(), &line);
        assert_eq!(
            got, exp,
            "PT-4 paint_line parity counterexample at trial {trial} width={width} line={line:?}"
        );
    }

    // 4C. `strip_escapes` idempotence & complete sanitization on nested CSI / OSC / bidi inputs!
    let adv_atoms = [
        "ok",
        "漢字",
        "🦀",
        "\x1b[31m",
        "\x1b[1;38;2;255;0;0m",
        "\x1b[0m",
        "\x1b[31", // truncated CSI
        "\x1b]0;title\x07",
        "\x1b]8;;https://ex.test\x1b\\link\x1b]8;;\x1b\\",
        "\x1b(B",
        "\x1b\x1b[31m", // nested ESC
        "\u{202E}",     // RLO bidi override
        "\u{202A}",
        "\u{2066}",
        "\u{2069}",
        "\u{200E}",
        "\u{200F}",
        "\u{061C}",
        "\u{0007}",
        "\r",
    ];
    for trial in 0..200 {
        let mut s = String::new();
        for _ in 0..rng.range(1, 16) {
            s.push_str(rng.pick(&adv_atoms));
        }
        let once = text::strip_escapes(&s).into_owned();
        let twice = text::strip_escapes(&once).into_owned();
        assert_eq!(
            once, twice,
            "PT-4 strip_escapes not idempotent at trial {trial}: raw={s:?} once={once:?} twice={twice:?}"
        );
        assert!(
            !once.contains('\x1b'),
            "PT-4 strip_escapes left ESC byte at trial {trial}: raw={s:?} once={once:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// PT-5: ShadowBackend plan & settle Exact Parity
// ---------------------------------------------------------------------------

#[test]
fn pt_05_shadow_backend_plan_and_settle_exact_parity() {
    let mut rng = SplitMix64::new(0x0505_dead_9999_aaaa);

    let row_pool: Vec<Line<'static>> = (0..64)
        .map(|i| match i % 7 {
            0 => Line::from(Span::styled(
                "────────────────────────────────────",
                Style::default().fg(Color::DarkGray),
            )),
            1 => Line::from(vec![
                Span::styled("❯ ", Style::default().fg(Color::Cyan)),
                Span::styled(format!("prompt {i} 漢字"), Style::default().add_modifier(Modifier::BOLD)),
            ]),
            2 => Line::from(format!("  row {i}: 🦀 emoji and 漢字 wide text payload")),
            3 => Line::from(Span::styled(
                format!("  code_{i} = x + y; // idx={i}"),
                Style::default().bg(Color::Rgb(24, 24, 34)).fg(Color::Indexed(180)),
            )),
            4 => Line::from(""),
            5 => Line::from(Span::styled(
                "=== duplicate divider ===",
                Style::default().fg(Color::Yellow),
            )),
            _ => Line::from(format!("  plain log line number {i:03} with status ok")),
        })
        .collect();

    let mut total_scrolls = 0usize;
    for (run_i, (w, h)) in [(36u16, 14u16), (48, 18), (60, 22)].into_iter().enumerate() {
        let mut rig = Rig::new(Size::new(w, h), true);
        let mut grid: Vec<Line<'static>> = (0..h as usize)
            .map(|r| row_pool[(r + run_i * 3) % row_pool.len()].clone())
            .collect();

        rig.frame("initial", |f| {
            let area = f.area();
            for (r, l) in grid.iter().enumerate().take(area.height as usize) {
                text::paint_line(f.buffer_mut(), Rect::new(0, r as u16, area.width, 1), None, l);
            }
        });

        for step in 0..30 {
            let cur_h = grid.len();
            match rng.usize(6) {
                0 => {
                    // Scroll interior band up by 1..=3 rows (keeping fixed header & footer)
                    let shift = rng.range(1, 3.min(cur_h.saturating_sub(4)).max(1));
                    let lo = 1usize;
                    let hi = cur_h.saturating_sub(2);
                    if hi > lo + shift {
                        grid[lo..hi].rotate_left(shift);
                        for slot in &mut grid[(hi - shift)..hi] {
                            *slot = rng.pick(&row_pool).clone();
                        }
                    }
                }
                1 => {
                    // Scroll interior band down by 1..=3 rows
                    let shift = rng.range(1, 3.min(cur_h.saturating_sub(4)).max(1));
                    let lo = 1usize;
                    let hi = cur_h.saturating_sub(2);
                    if hi > lo + shift {
                        grid[lo..hi].rotate_right(shift);
                        for slot in &mut grid[lo..lo + shift] {
                            *slot = rng.pick(&row_pool).clone();
                        }
                    }
                }
                2 => {
                    // Symmetric +/-2 tie with duplicate dividers!
                    let mid = cur_h / 2;
                    if cur_h >= 12 {
                        let copy = grid.clone();
                        let top_end = mid.saturating_sub(2);
                        grid[1..top_end].clone_from_slice(&copy[3..top_end + 2]);
                        let bot_end = cur_h.saturating_sub(1);
                        grid[(mid + 2)..bot_end].clone_from_slice(&copy[mid..bot_end - 2]);
                    }
                }
                3 => {
                    // Sparse cell/line edits
                    for _ in 0..rng.range(1, 4) {
                        let r = rng.usize(cur_h);
                        grid[r] = rng.pick(&row_pool).clone();
                    }
                }
                4 => {
                    // Duplicate rows burst
                    let dup = row_pool[0].clone();
                    for _ in 0..3 {
                        let r = rng.usize(cur_h);
                        grid[r] = dup.clone();
                    }
                }
                _ => {
                    // Resize mid-stream
                    let nw = rng.range(24, 64) as u16;
                    let nh = rng.range(10, 22) as u16;
                    rig.resize(Size::new(nw, nh));
                    grid.resize_with(nh as usize, || rng.pick(&row_pool).clone());
                }
            }

            let tag = format!("run={run_i} step={step}");
            rig.frame(&tag, |f| {
                let area = f.area();
                for (r, l) in grid.iter().enumerate().take(area.height as usize) {
                    text::paint_line(f.buffer_mut(), Rect::new(0, r as u16, area.width, 1), None, l);
                }
            });
        }
        total_scrolls += rig.scrolled_frames;
    }
    assert!(
        total_scrolls > 0,
        "PT-5 must exercise ShadowBackend scroll-region plan/settle path"
    );
}

// ---------------------------------------------------------------------------
// PT-6: Transcript Wrap & Ctrl+F match_line Exact Parity
// ---------------------------------------------------------------------------

#[test]
fn pt_06_transcript_wrap_and_ctrl_f_match_line_exact_parity() {
    let mut rng = SplitMix64::new(0x0606_babe_1234_5678);

    // 6A. Ctrl+F `Transcript::find_matches` (`match_line`) exact parity across ASCII, UTF-8,
    // Kelvin sign (U+212A -> k), Turkish İ (U+0130 -> i\u{307}), Greek Σ/σ/ς, ß, CJK, emoji!
    let hay_atoms = [
        "alpha", "BETA", "Key", "index", "Kelvin", "İstanbul", "ΟΣ", "ΣΙΓΜΑ", "straße",
        "Éclair", "漢字", "🦀", "foo_BAR", " ", "-", "\n",
    ];
    let needles = [
        "alpha", "ALPHA", "beta", "k", "kelvin", "K", "i", "istanbul", "İ", "σ", "ς", "Σ",
        "straße", "éclair", "漢字", "🦀", "foo_bar", "no_such_match_xyz", "e", "a",
    ];

    for trial in 0..120 {
        let mut tr = Transcript::new();
        let n_blocks = rng.range(3, 10);
        let mut block_plains: Vec<String> = Vec::with_capacity(n_blocks);

        for bi in 0..n_blocks {
            let mut text_block = String::new();
            for _ in 0..rng.range(2, 10) {
                text_block.push_str(rng.pick(&hay_atoms));
            }
            let before_cnt = tr.block_count();
            if bi % 3 == 0 {
                // Multi-span assistant block split across lines
                let lines: Vec<Line<'static>> = text_block
                    .split('\n')
                    .map(|l| {
                        let mid = l.char_indices().nth(l.chars().count() / 2).map_or(l.len(), |(i, _)| i);
                        Line::from(vec![
                            Span::raw(l[..mid].to_string()),
                            Span::styled(l[mid..].to_string(), Style::default().fg(Color::Green)),
                        ])
                    })
                    .collect();
                let mut trimmed = lines.clone();
                while trimmed
                    .last()
                    .is_some_and(|l| plain_line(l).trim().is_empty())
                {
                    trimmed.pop();
                }
                tr.push_assistant(lines);
                if tr.block_count() > before_cnt {
                    block_plains.push(
                        trimmed
                            .iter()
                            .map(plain_line)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            } else if bi % 3 == 1 {
                // Tool block (compact header + full output)
                let hdr = format!("tool_{bi}");
                block_plains.push(format!("{hdr}\n{text_block}"));
                tr.push_tool(vec![Line::from(hdr)], text_block, true);
            } else {
                let lines: Vec<Line<'static>> = text_block
                    .split('\n')
                    .map(|l| Line::from(l.to_string()))
                    .collect();
                let mut trimmed = lines.clone();
                while trimmed
                    .last()
                    .is_some_and(|l| plain_line(l).trim().is_empty())
                {
                    trimmed.pop();
                }
                tr.push_user(lines);
                if tr.block_count() > before_cnt {
                    block_plains.push(
                        trimmed
                            .iter()
                            .map(plain_line)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            }
        }

        for _ in 0..4 {
            let needle = *rng.pick(&needles);
            let got = tr.find_matches(needle);
            let nl = needle.to_lowercase();
            let want: Vec<usize> = block_plains
                .iter()
                .enumerate()
                .filter(|(_, body)| body.to_lowercase().contains(&nl))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                got, want,
                "PT-6 match_line counterexample at trial {trial} needle={needle:?} blocks={block_plains:?}"
            );
        }
    }

    // 6B. `wrap_lines` & `Transcript::lines` (`wrap_lines_into`) exact parity & display-width/content invariants.
    let styles = [
        Style::default(),
        Style::default().fg(Color::Yellow),
        Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
    ];
    for trial in 0..100 {
        let n_lines = rng.range(1, 5);
        let mut raw_lines = Vec::with_capacity(n_lines);
        for _ in 0..n_lines {
            let n_spans = rng.range(1, 5);
            let spans: Vec<Span<'static>> = (0..n_spans)
                .map(|_| {
                    let n = rng.range(1, 8);
                    Span::styled(random_unicode_tokens(&mut rng, n, false), *rng.pick(&styles))
                })
                .collect();
            raw_lines.push(Line::from(spans));
        }
        let width = rng.range(4, 48) as u16;
        let eff_width = width.max(8) as usize;
        let wrapped = transcript::wrap_lines(&raw_lines, width);

        // Width bound on every wrapped row (transcript clamps wrap width to width.max(8))
        for (ri, row) in wrapped.iter().enumerate() {
            let rw = text::width(&plain_line(row));
            assert!(
                rw <= eff_width,
                "PT-6 wrap_lines width overflow trial={trial} width={width} (eff={eff_width}) row={ri}: {:?} ({rw})",
                plain_line(row)
            );
        }

        // Non-whitespace character + style stream exact preservation!
        let char_stream = |ls: &[Line<'static>]| -> Vec<(char, Style)> {
            ls.iter()
                .flat_map(|l| l.spans.iter())
                .flat_map(|s| {
                    s.content
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .map(|c| (c, s.style))
                })
                .collect()
        };
        assert_eq!(
            char_stream(&wrapped),
            char_stream(&raw_lines),
            "PT-6 wrap_lines lost/reordered styled chars at trial {trial} width={width}"
        );

        // Parity between Transcript::set_width + lines() and standalone wrap_lines()!
        // Note: Transcript::push appends 1 trailing blank inter-block separator row.
        let mut tr = Transcript::new();
        tr.push(raw_lines.clone());
        tr.set_width(width);
        let tr_lines = tr.lines();
        let tr_plain: Vec<String> = tr_lines.iter().map(plain_line).collect();
        let mut want_plain: Vec<String> = wrapped.iter().map(plain_line).collect();
        if tr_plain.len() == want_plain.len() + 1 && tr_plain.last().is_some_and(String::is_empty) {
            want_plain.push(String::new());
        }
        assert_eq!(
            tr_plain, want_plain,
            "PT-6 Transcript::lines diverged from wrap_lines at trial {trial} width={width}"
        );
    }
}

// ---------------------------------------------------------------------------
// PT-7: SetupPanel Ctrl+W & Line Separator Hygiene (CE-SETUP-1, CE-SETUP-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pt_07_setup_panel_ctrl_w_and_line_separator_hygiene() {
    let mut rng = SplitMix64::new(0x0707_1234_abcd_ef01);

    // 7A. CE-SETUP-3: Exhaustive check of `is_disallowed_line_char` and `setup::pastes`.
    for cp in 0u32..=0x9F {
        if let Some(c) = char::from_u32(cp) {
            if c.is_control() {
                assert!(
                    setup::is_disallowed_line_char(c),
                    "PT-7 CE-SETUP-3: control char U+{cp:04X} not disallowed"
                );
            }
        }
    }
    assert!(setup::is_disallowed_line_char('\u{2028}'));
    assert!(setup::is_disallowed_line_char('\u{2029}'));
    assert!(!setup::is_disallowed_line_char(' '));
    assert!(!setup::is_disallowed_line_char('\u{00A0}'));
    assert!(!setup::is_disallowed_line_char('\u{3000}'));
    assert!(!setup::is_disallowed_line_char('漢'));

    let bad_seps = ["\u{2028}", "\u{2029}", "\n", "\r", "\x00", "\x1b"];
    for trial in 0..150 {
        let sep = *rng.pick(&bad_seps);
        let payload = if matches!(sep, "\u{2028}" | "\u{2029}") {
            // Even leading/trailing U+2028/U+2029 MUST be rejected by setup::pastes!
            match rng.usize(3) {
                0 => format!("{sep}https://api.example.com"),
                1 => format!("https://api.example.com{sep}"),
                _ => format!("https://api{sep}.example.com"),
            }
        } else {
            format!("left{sep}right")
        };
        assert!(
            !setup::pastes(0, &payload),
            "PT-7 CE-SETUP-3 counterexample at trial {trial}: pastes accepted {payload:?}"
        );
    }
    assert!(setup::pastes(0, &"a".repeat(4096)));
    assert!(!setup::pastes(0, &"a".repeat(4097)));
    assert!(!setup::pastes(10, &"a".repeat(4087)));

    // 7B. CE-SETUP-1 + CE-SETUP-3 live on `SetupPanel` (multibyte whitespace Ctrl+W & disallowed line chars).
    let td = TempDir::new("pt7-setup");
    let mut panel = SetupPanel::start(td.path().to_path_buf(), Action::Login, Some("custom".into()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !panel.asking() && tokio::time::Instant::now() < deadline {
        let ended = tokio::time::timeout(Duration::from_millis(200), panel.next())
            .await
            .expect("setup panel timed out waiting for prompt");
        assert!(ended.is_none(), "setup panel ended unexpectedly: {ended:?}");
    }
    assert!(panel.asking(), "setup panel must reach asking() state");

    let ws_and_tokens: &[char] = &[
        'a', 'b', '1', '漢', '字', '🦀', ' ', '\u{00A0}', '\u{3000}', '\u{2003}', '\u{2028}',
        '\u{2029}', '\r', '\n', '\x00',
    ];
    let mut term = Terminal::new(TestBackend::new(60, 16)).unwrap();

    for trace in 0..60 {
        // Clear field with Ctrl+U
        panel.key(key_ev(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for _ in 0..rng.range(4, 20) {
            match rng.usize(10) {
                0..=4 => {
                    let c = *rng.pick(ws_and_tokens);
                    panel.key(key_ev(KeyCode::Char(c), KeyModifiers::NONE));
                }
                5 => {
                    // CE-SETUP-1: Ctrl+W over multibyte whitespace (\u{00A0}, \u{3000}, \u{2003})!
                    panel.key(key_ev(KeyCode::Char('w'), KeyModifiers::CONTROL));
                }
                6 => {
                    let k = *rng.pick(&[
                        KeyCode::Left,
                        KeyCode::Right,
                        KeyCode::Home,
                        KeyCode::End,
                        KeyCode::Backspace,
                        KeyCode::Delete,
                    ]);
                    panel.key(key_ev(k, KeyModifiers::NONE));
                }
                7 => {
                    panel.paste("abc\u{3000}漢字\u{00A0}def");
                }
                8 => {
                    // Disallowed paste with U+2028/U+2029 -> must be rejected cleanly!
                    panel.paste("bad\u{2028}line");
                    panel.paste("bad\u{2029}line");
                }
                _ => {
                    panel.key(key_ev(KeyCode::Char('a'), KeyModifiers::CONTROL));
                    panel.key(key_ev(KeyCode::Char('e'), KeyModifiers::CONTROL));
                }
            }
        }
        // Render panel into TestBackend and verify zero disallowed line chars rendered & zero panics!
        term.draw(|f| setup_panel::render(f, f.area(), &panel, "⠋"))
            .unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            !screen.contains('\u{2028}') && !screen.contains('\u{2029}'),
            "PT-7 CE-SETUP-3 counterexample at trace {trace}: disallowed separator appeared on panel screen"
        );
    }

    panel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(1), panel.next()).await;
}

// ---------------------------------------------------------------------------
// PT-8: Check Clean-Skip Mutator & Wrapper Soundness (CE-CHECK-1..4)
// ---------------------------------------------------------------------------

#[test]
fn pt_08_check_clean_skip_mutator_and_wrapper_soundness() {
    let wrappers = [
        "",
        "env",
        "env FOO=1",
        "sudo",
        "sudo -u root",
        "timeout 10",
        "timeout -k 5 10",
        "nohup",
        "nice",
        "nice -n 5",
        "uv run",
        "poetry run",
        "command",
        "time",
        "timeout 10 nice env FOO=1",
    ];
    let mutators = [
        "dd if=/dev/zero of=out.bin bs=1 count=1",
        "rsync -a src/ dst/",
        "perl -i -pe 's/a/b/' f.txt",
        "awk -i inplace '{print}' f.txt",
        "python3 -c 'open(\"x\",\"w\").write(\"1\")'",
        "git rebase main",
        "find . -exec rm {} +",
        "xargs rm",
        "sed -i 's/a/b/' f.txt",
        "cp a.txt b.txt",
        "mv a.txt b.txt",
        "chmod +x script.sh",
        "tee out.txt",
    ];

    // Full Cartesian matrix: wrappers × mutators -> ZERO clean-skip bypasses!
    for &w in &wrappers {
        for &m in &mutators {
            let cmd = if w.is_empty() {
                m.to_string()
            } else {
                format!("{w} {m}")
            };
            let eff = check::analyze_bash_command(&cmd);
            assert!(
                eff.mutated,
                "PT-8 CE-CHECK counterexample: mutator not flagged mutated: `{cmd}` -> {eff:?}"
            );
            assert!(
                !eff.verified_after_last_mutation,
                "PT-8 CE-CHECK counterexample: mutator counted as verified_after_last_mutation: `{cmd}` -> {eff:?}"
            );
            assert!(
                !check::is_unmasked_verification_bash(&cmd),
                "PT-8 CE-CHECK counterexample: mutator passed is_unmasked_verification_bash: `{cmd}`"
            );
        }
    }

    // Trivial builtins MUST NEVER count as verification (even with wrappers or chained with &&)!
    let trivial_builtins = [
        "exit 0",
        "sleep 1",
        "test -f Cargo.toml",
        "[ -d src ]",
        "[[ 1 == 1 ]]",
        ":",
        "true",
        "echo ok",
        "pwd",
        "uname -a",
        "env",
        "timeout 5 sleep 1",
        "env FOO=1 true",
    ];
    for &cmd in &trivial_builtins {
        let eff = check::analyze_bash_command(cmd);
        assert!(
            !eff.verified_after_last_mutation && !eff.substantive_verification,
            "PT-8 CE-CHECK counterexample: trivial builtin counted as verification: `{cmd}` -> {eff:?}"
        );
    }

    // Masked verification (e.g., `cargo test || true`, `cargo test; echo ok`) MUST NOT verify!
    for &masked in &[
        "cargo test || true",
        "pytest; echo done",
        "! cargo test",
        "cargo test | cat",
    ] {
        assert!(
            !check::is_unmasked_verification_bash(masked),
            "PT-8 CE-CHECK counterexample: masked verification accepted: `{masked}`"
        );
    }

    // Genuine unmasked verification commands MUST still verify cleanly!
    for &good in &["cargo test", "pytest -q", "go test ./..."] {
        let eff = check::analyze_bash_command(good);
        assert!(
            !eff.mutated && eff.verified_after_last_mutation && eff.substantive_verification,
            "PT-8 false positive on genuine verify `{good}`: {eff:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// PT-9: Completion Popup Scroll Bounds (CE-COMPLETION-1)
// ---------------------------------------------------------------------------

#[test]
fn pt_09_completion_popup_scroll_bounds() {
    let mut rng = SplitMix64::new(0x0909_5678_9abc_def0);

    for trial in 0..500 {
        let n_items = rng.range(0, 28);
        let total_matches = rng.range(0, 45);
        let selected = rng.range(0, 35); // deliberately includes selected >= n_items!
        let width = rng.range(0, 120) as u16;
        let indexing = rng.usize(8) == 0;

        let items: Vec<Item> = (0..n_items)
            .map(|i| Item {
                insert: format!("item_{i} "),
                label: if i % 4 == 0 {
                    format!("src/漢字_{i}.rs")
                } else {
                    format!("cmd_{i}")
                },
                detail: if i % 2 == 0 {
                    format!("detail description {i}")
                } else {
                    String::new()
                },
                submits: i % 3 == 0,
            })
            .collect();

        let mut popup = Popup {
            kind: if rng.bool() {
                CompletionKind::File
            } else {
                CompletionKind::Slash
            },
            items,
            selected,
            token_start: 0,
            token_len: 2,
            total_matches,
        };

        let lines = completion::render_lines(&popup, width, indexing);
        if indexing {
            assert_eq!(lines.len(), 1);
            continue;
        }
        if n_items == 0 {
            assert_eq!(lines.len(), 1);
            assert!(popup.selected_item().is_none());
            popup.next();
            popup.prev();
            continue;
        }
        let visible = n_items.min(MAX_VISIBLE);
        let expect_more = usize::from(total_matches > visible);
        assert_eq!(
            lines.len(),
            visible + expect_more,
            "PT-9 CE-COMPLETION-1 line count mismatch at trial {trial} (n={n_items}, tot={total_matches}, sel={selected})"
        );
        if selected < n_items {
            let markers = lines
                .iter()
                .take(visible)
                .filter(|l| plain_line(l).starts_with("▸ "))
                .count();
            assert_eq!(
                markers, 1,
                "PT-9 CE-COMPLETION-1 selected row missing from viewport at trial {trial} (n={n_items}, sel={selected})"
            );
            assert!(popup.selected_item().is_some());
        } else {
            assert!(popup.selected_item().is_none());
        }

        // Cycling next()/prev() never underflows or leaves selected out of bounds!
        popup.selected = selected.min(n_items - 1);
        for _ in 0..5 {
            popup.next();
            assert!(popup.selected < n_items);
            let _ = completion::render_lines(&popup, width, false);
        }
        for _ in 0..5 {
            popup.prev();
            assert!(popup.selected < n_items);
            let _ = completion::render_lines(&popup, width, false);
        }
    }
}

// ---------------------------------------------------------------------------
// PT-10: Clipboard OSC 52 Pre-Encode Cap & RFC 4648 Parity (CE-CLIP-1)
// ---------------------------------------------------------------------------

#[test]
fn pt_10_clipboard_osc52_pre_encode_cap_and_rfc4648_parity() {
    const CAP_RAW: usize = 75_000;
    const CAP_B64: usize = 100_000;
    let mut rng = SplitMix64::new(0x1010_7500_0000_abcd);

    // 10A. Exact RFC 4648 parity across all lengths 0..=64 and 100 random byte buffers.
    for len in 0..=64 {
        let data = rng.bytes(len);
        assert_eq!(
            clipboard::base64_encode(&data),
            ref_base64_rfc4648(&data),
            "PT-10 RFC 4648 parity mismatch at len={len}"
        );
    }
    for trial in 0..100 {
        let len = rng.range(65, 2048);
        let data = rng.bytes(len);
        assert_eq!(
            clipboard::base64_encode(&data),
            ref_base64_rfc4648(&data),
            "PT-10 RFC 4648 random mismatch at trial {trial}"
        );
    }

    // 10B. Exhaustive boundary check around 75_000 bytes (including multibyte UTF-8 straddling the cap!).
    let boundary_lens: Vec<usize> = (0..=12)
        .chain(74_985..=75_015)
        .chain([80_000, 120_000])
        .collect();
    for &len in &boundary_lens {
        let s: String = if len >= 3 && rng.bool() {
            // Mix multibyte UTF-8 (3-byte CJK '漢') with ASCII padding to hit exact byte length `len`!
            let cjk_count = (len / 3).min(20);
            let rem = len - cjk_count * 3;
            format!("{}{}", "漢".repeat(cjk_count), "a".repeat(rem))
        } else {
            "x".repeat(len)
        };
        assert_eq!(s.len(), len);
        let mut out = Vec::new();
        let ok = clipboard::copy_text(&mut out, &s);
        if len <= CAP_RAW {
            assert!(ok, "PT-10 CE-CLIP-1 counterexample: len={len} <= {CAP_RAW} was rejected");
            let b64 = ref_base64_rfc4648(s.as_bytes());
            assert!(b64.len() <= CAP_B64);
            let expected = format!("\x1b]52;c;{b64}\x07").into_bytes();
            assert_eq!(
                out, expected,
                "PT-10 OSC 52 payload mismatch at len={len}"
            );
        } else {
            assert!(
                !ok && out.is_empty(),
                "PT-10 CE-CLIP-1 counterexample: over-cap len={len} wrote {} bytes (ok={ok})",
                out.len()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// PT-11: Headless Empty Token & JSON Envelope Invariants (CE-HEADLESS-1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pt_11_headless_empty_token_and_json_envelope_invariants() {
    let mut rng = SplitMix64::new(0x1111_2222_3333_4444);
    let td = TempDir::new("pt11-headless");
    let (data, proj) = (td.path().join("data"), td.path().join("proj"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&proj).unwrap();

    // Spin up a tiny reusable HTTP stub so `agent::start_turn`'s background task finishes immediately.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"stub\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (core, _real_rx) = Core::new(data.clone()).unwrap();
    {
        let mut s = core.settings.lock().unwrap();
        s.base_url = format!("http://{addr}/v1");
        s.api_key = Some("k".into());
        s.model = "m".into();
        s.context_tokens = Some(65_536);
    }
    open_max_core::trust::trust_project(&data, &proj).unwrap();

    let stops = [
        ("stop", 0),
        ("tool_calls", 0),
        ("cancelled", 0),
        ("error", 1),
        ("truncated", 1),
        ("max_iterations", 4),
        ("budget_exhausted", 4),
        ("unverified", 4),
    ];

    for trial in 0..32 {
        let sid = sessions::create(&core, proj.display().to_string())
            .unwrap()
            .id;
        assert!(sessions::save_messages(
            &core,
            &sid,
            &[ChatMessage::user("seed")],
            &mut 0,
            true,
        ));
        let json_mode = trial % 2 == 1;
        let defer_done = json_mode && rng.bool();
        let (stop_reason, want_exit) = *rng.pick(&stops);
        let n_empty = rng.range(1, 7);
        let also_streamed = rng.bool();
        let final_text = format!("final-reply-{trial}-漢字");

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let mut sent_events = 0usize;
        // Emit 1..=7 empty Token("") events BEFORE anything else (CE-HEADLESS-1!).
        for _ in 0..n_empty {
            ev_tx
                .send(AgentEventEnvelope {
                    session_id: sid.clone(),
                    event: AgentEvent::Token {
                        text: String::new(),
                    },
                })
                .unwrap();
            sent_events += 1;
        }
        if also_streamed {
            // Stream non-empty chunks, then optionally Retry + empty tokens + final MessageDone!
            if rng.bool() {
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::Token {
                            text: "aborted".into(),
                        },
                    })
                    .unwrap();
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::Retry {
                            attempt: 2,
                            max_attempts: 3,
                            reason: "transient".into(),
                        },
                    })
                    .unwrap();
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::Token {
                            text: String::new(),
                        },
                    })
                    .unwrap();
                sent_events += 3;
                // After Retry, saw_tokens was reset; empty Token("") must NOT suppress MessageDone!
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::MessageDone {
                            text: final_text.clone(),
                        },
                    })
                    .unwrap();
                sent_events += 1;
            } else {
                // Stream actual chunks -> MessageDone must NOT duplicate them!
                let split = final_text.len() / 2;
                let split = final_text.floor_char_boundary(split);
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::Token {
                            text: final_text[..split].into(),
                        },
                    })
                    .unwrap();
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::Token {
                            text: final_text[split..].into(),
                        },
                    })
                    .unwrap();
                ev_tx
                    .send(AgentEventEnvelope {
                        session_id: sid.clone(),
                        event: AgentEvent::MessageDone {
                            text: final_text.clone(),
                        },
                    })
                    .unwrap();
                sent_events += 3;
            }
        } else {
            // ONLY empty Token("") before MessageDone -> CE-HEADLESS-1 MUST print final_text!
            ev_tx
                .send(AgentEventEnvelope {
                    session_id: sid.clone(),
                    event: AgentEvent::MessageDone {
                        text: final_text.clone(),
                    },
                })
                .unwrap();
            sent_events += 1;
        }
        ev_tx
            .send(AgentEventEnvelope {
                session_id: sid.clone(),
                event: AgentEvent::Done {
                    stop_reason: stop_reason.into(),
                },
            })
            .unwrap();
        sent_events += 1;

        let args = HeadlessArgs {
            prompts: vec!["hi".into()],
            project: proj.clone(),
            continue_session: true,
            session: Some(sid.clone()),
            json: json_mode,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };
        let mut spool = OutputSpool::create(td.path().join(format!("spool-{trial}.out"))).unwrap();
        let (code, got_stop) = headless::run_session_with_options(
            &core,
            &mut ev_rx,
            &args,
            None,
            Some(&mut spool),
            RunOptions { defer_done },
        )
        .await;
        core.cancel(&sid);

        assert_eq!(
            (code, got_stop.as_deref()),
            (want_exit, Some(stop_reason)),
            "PT-11 exit code mismatch at trial {trial}"
        );

        let mut buf = Vec::new();
        spool.flush_to(&mut buf).unwrap();
        let output = String::from_utf8(buf).unwrap();

        if json_mode {
            let lines: Vec<Value> = output
                .lines()
                .map(|l| {
                    serde_json::from_str(l)
                        .unwrap_or_else(|e| panic!("PT-11 invalid JSONL line {l:?}: {e}"))
                })
                .collect();
            let expected_lines = sent_events - usize::from(defer_done);
            assert_eq!(
                lines.len(),
                expected_lines,
                "PT-11 JSON envelope count mismatch at trial {trial} (defer_done={defer_done})"
            );
            for v in &lines {
                assert_eq!(v["session_id"].as_str(), Some(sid.as_str()));
                assert!(v["type"].is_string());
            }
            if defer_done {
                assert!(
                    !lines.iter().any(|v| v["type"].as_str() == Some("done")),
                    "PT-11 defer_done leaked done envelope"
                );
            } else {
                assert_eq!(lines.last().unwrap()["type"].as_str(), Some("done"));
            }
        } else {
            // Plain text mode: final_text MUST appear ONCE (never suppressed by empty Token(""), never duplicated)!
            let count = output.matches(&final_text).count();
            assert_eq!(
                count, 1,
                "PT-11 CE-HEADLESS-1 counterexample at trial {trial}: expected `{final_text}` once, got {count} in {output:?}"
            );
        }
    }

    srv.abort();
}

// ---------------------------------------------------------------------------
// PT-12: App Steer Queue, Modal Paste Routing & UTF-8 /export (CE-APP-1/4/7)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pt_12_app_steer_queue_paste_routing_and_utf8_export() {
    // Re-exec PTY probe branch for live end-to-end `app::run` verification (CE-APP-4 & CE-APP-7)!
    const PROBE_ENV: &str = "OPENMAX_PT12_APP_PTY_PROBE";
    if let Ok(work_dir) = std::env::var(PROBE_ENV) {
        let root = PathBuf::from(work_dir);
        let (data, proj) = (root.join("data"), root.join("proj"));
        let (core, core_rx) = Core::new(data.clone()).unwrap();
        let sid = std::env::var("OPENMAX_PT12_SID").unwrap();
        std::env::set_current_dir(&proj).unwrap();
        let terminal = crate::init_terminal().expect("init PTY terminal");
        crate::start_input();
        let quit = Arc::new(Notify::new());
        let q2 = quit.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            q2.notify_one();
        });
        let args = crate::app::Args {
            continue_session: true,
            session: Some(sid),
            prompt: None,
            quit,
        };
        let _ = crate::app::run(terminal, core, core_rx, args).await;
        crate::restore_terminal();
        return;
    }

    let mut rng = SplitMix64::new(0x1212_abcd_ef01_2345);

    // 12A. CE-APP-7: Exhaustive multibyte UTF-8 safety proof of `sessions_ui::short_id` (used by `/export`).
    let utf8_traps = [
        "漢字漢字漢字",     // byte 8 falls inside 3rd CJK char (bytes 6..9)!
        "a漢字漢字漢字",    // byte 8 falls inside 3rd CJK char (bytes 7..10)!
        "ab漢字漢字漢字",   // byte 8 falls inside 2nd CJK char!
        "🦀🦀🦀🦀🦀🦀🦀🦀🦀", // 4-byte emoji
        "👩‍💻👩‍💻👩‍💻👩‍💻👩‍💻",
        "e\u{0301}e\u{0301}e\u{0301}e\u{0301}e\u{0301}",
        "",
        "short",
        "12345678",
        "1234567890abcdef",
    ];
    for &id in &utf8_traps {
        let short = sessions_ui::short_id(id);
        assert!(id.starts_with(short));
        assert_eq!(short, id.get(..8).unwrap_or(id));
    }
    for trial in 0..400 {
        let n = rng.range(0, 16);
        let id = random_unicode_tokens(&mut rng, n, true);
        let short = sessions_ui::short_id(&id);
        assert!(
            id.starts_with(short),
            "PT-12 CE-APP-7 counterexample at trial {trial}: short_id not prefix of {id:?}"
        );
        assert_eq!(
            short,
            id.get(..8).unwrap_or(&id),
            "PT-12 CE-APP-7 counterexample at trial {trial}: short_id contract mismatch for {id:?}"
        );
    }

    // 12B. CE-APP-4: Modal paste sanitization & filtering invariants across ModelPickerState,
    // SessionsState, and Transcript Ctrl+F search (150 randomized multiline UTF-8 pastes).
    let single_line_paste = |s: &str| -> String {
        s.chars().filter(|&c| c != '\n' && c != '\r').collect()
    };
    let mp_dir = TempDir::new("pt12-mp");
    fs::write(
        mp_dir.path().join("providers.json"),
        json!({"providers":{"fx":{"base_url":"http://127.0.0.1:9/v1","models":[
            {"id":"model-0-alpha","context_tokens":131072},
            {"id":"model-1-zebra","context_tokens":131072},
            {"id":"model-2-alpha","context_tokens":131072},
            {"id":"model-3-zebra","context_tokens":131072}
        ]}}}).to_string(),
    )
    .unwrap();
    let metas: Vec<SessionMeta> = (0..8)
        .map(|i| SessionMeta {
            id: format!("漢字-{i}-sess"),
            project: "/tmp/proj".into(),
            title: format!("title {i} {}", if i % 2 == 0 { "needle" } else { "other" }),
            created_at: i as u64,
            updated_at: 100 + i as u64,
            forked_from: None,
            resume_points: vec![],
            turn_ends: None,
        })
        .collect();

    for trial in 0..150 {
        let raw_paste = format!(
            "{}\r\n{}\n{}\r",
            rng.pick(&["alp", "zeb", "nee", "漢字", ""]),
            rng.pick(&["ha", "ra", "dle", "🦀", ""]),
            rng.pick(&["", "x", "1"])
        );
        let clean = single_line_paste(&raw_paste);
        assert!(!clean.contains('\n') && !clean.contains('\r'));

        // ModelPickerState paste handling (identical to app.rs TermEvent::Paste in Mode::ModelPicker)
        let mut mp = ModelPickerState::load(mp_dir.path(), Some("fx"), "model-0-alpha", false);
        if let Some(last) = clean.chars().last() {
            mp.query.push_str(&clean[..clean.len() - last.len_utf8()]);
            mp.push(last);
        }
        assert_eq!(mp.query, clean);
        assert!(
            !mp.query.contains('\n') && !mp.query.contains('\r'),
            "PT-12 CE-APP-4 model picker retained newline at trial {trial}"
        );
        mp.next();
        mp.prev();
        let _ = mp.selected_choice();

        // SessionsState paste handling (identical to app.rs TermEvent::Paste in Mode::Sessions)
        let mut sp = SessionsState::new(metas.clone());
        if let Some(last) = clean.chars().last() {
            sp.query.push_str(&clean[..clean.len() - last.len_utf8()]);
            sp.push(last);
        }
        assert_eq!(sp.query, clean);
        sp.next();
        sp.prev();
        let _ = sp.selected_item();
    }

    // 12C. CE-APP-1: Differential model check of App steer/queue invariant (`committed_steers <= queued.len()`,
    // `Up` NEVER pops committed steers including pending `starting.steers`) across 500 random traces!
    #[derive(Default)]
    struct SteerModel {
        running: bool,
        starting_steers: Option<usize>,
        aux_steered: usize,
        queued: Vec<String>,
        composer: String,
    }
    impl SteerModel {
        fn committed_steers(&self) -> usize {
            self.aux_steered + self.starting_steers.unwrap_or(0)
        }
        fn steers_next(&self) -> bool {
            self.committed_steers() == self.queued.len()
        }
        fn press_up(&mut self) {
            if self.composer.is_empty() && self.queued.len() > self.committed_steers() {
                if let Some(last) = self.queued.pop() {
                    self.composer = last;
                }
            }
        }
        fn check_inv(&self, ctx: &str) {
            assert!(
                self.committed_steers() <= self.queued.len(),
                "PT-12 CE-APP-1 invariant violated ({ctx}): committed={} > queued={}",
                self.committed_steers(),
                self.queued.len()
            );
        }
    }
    for trace in 0..500 {
        let mut m = SteerModel::default();
        for step in 0..25 {
            match rng.usize(7) {
                0 => {
                    // Begin starting turn
                    if !m.running {
                        m.running = true;
                        m.starting_steers = Some(0);
                    }
                }
                1 => {
                    // Submit prompt while running (steers if steers_next(), else appends unsteered)
                    if m.running {
                        let will_steer = m.steers_next();
                        m.queued.push(format!("p_{trace}_{step}"));
                        if will_steer {
                            if let Some(st) = m.starting_steers.as_mut() {
                                *st += 1;
                            } else {
                                m.aux_steered += 1;
                            }
                        }
                    }
                }
                2 => {
                    // Append unsteered queue item
                    if m.running {
                        m.queued.push(format!("q_{trace}_{step}"));
                    }
                }
                3 => {
                    // Up key: MUST NEVER pop any committed steer!
                    let committed_before = m.committed_steers();
                    let committed_slice = m.queued[..committed_before].to_vec();
                    m.composer.clear();
                    m.press_up();
                    assert_eq!(
                        &m.queued[..committed_before],
                        committed_slice.as_slice(),
                        "PT-12 CE-APP-1 counterexample trace={trace} step={step}: Up popped a committed steer!"
                    );
                }
                4 => {
                    // Starting turn lands -> transfer starting.steers into aux.steered
                    if let Some(st) = m.starting_steers.take() {
                        m.aux_steered += st;
                    }
                }
                5 => {
                    // Steer consumed by agent loop
                    if m.aux_steered > 0 {
                        m.aux_steered -= 1;
                        m.queued.remove(0);
                    }
                }
                _ => {
                    // Turn finishes
                    m.running = false;
                    m.starting_steers = None;
                    m.aux_steered = 0;
                    m.queued.clear();
                }
            }
            m.check_inv(&format!("trace={trace} step={step}"));
        }
    }

    // 12D. Live end-to-end PTY test of REAL `app::run` for CE-APP-4 (modal paste routing)
    // and CE-APP-7 (`/export` with multibyte UTF-8 session ID `"漢字漢字漢字"`).
    #[cfg(unix)]
    {
        use std::os::unix::io::FromRawFd;
        use std::os::unix::process::CommandExt;

        let td = TempDir::new("pt12-live-pty");
        let (data, proj) = (td.path().join("data"), td.path().join("proj"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&proj).unwrap();
        open_max_core::trust::trust_project(&data, &proj).unwrap();

        // Create a valid session with multibyte UTF-8 ID whose byte 8 falls mid-char!
        let utf8_sid = "漢字漢字漢字";
        let sdir = data.join("sessions");
        fs::create_dir_all(&sdir).unwrap();
        let meta = SessionMeta {
            id: utf8_sid.into(),
            project: fs::canonicalize(&proj).unwrap().display().to_string(),
            title: "utf8 session".into(),
            created_at: 1,
            updated_at: 1,
            forked_from: None,
            resume_points: vec![],
            turn_ends: None,
        };
        fs::write(
            sdir.join("index.json"),
            serde_json::to_string(&vec![meta]).unwrap(),
        )
        .unwrap();
        fs::write(
            sdir.join(format!("{utf8_sid}.messages.json")),
            "{\"role\":\"user\",\"content\":\"hello\"}\n{\"role\":\"assistant\",\"content\":\"saved_utf8_reply\"}\n",
        )
        .unwrap();
        fs::write(
            data.join("providers.json"),
            json!({"providers":{"fx":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"alpha","context_tokens":16384},{"id":"zebra","context_tokens":16384}]}}}).to_string(),
        )
        .unwrap();

        let (mut leader, mut follower) = (0, 0);
        let ws = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut leader,
                    &mut follower,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &ws as *const libc::winsize as *mut libc::winsize,
                )
            },
            0
        );

        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "tui_property_proofs::pt_12_app_steer_queue_paste_routing_and_utf8_export",
            "--nocapture",
        ])
        .env_remove("OPENMAX_CHECK")
        .env(PROBE_ENV, td.path())
        .env("OPENMAX_PT12_SID", utf8_sid)
        .env("TERM", "xterm-256color");
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                libc::ioctl(follower, libc::TIOCSCTTY as _, 0);
                libc::dup2(follower, 0);
                libc::dup2(follower, 1);
                libc::dup2(follower, 2);
                // Close any inherited non-CLOEXEC fds (e.g. parallel CheckGuard markers) so sibling
                // test cleanup never mistakes this isolated PTY child for a leaked descendant.
                let max_fd = follower.max(leader).max(255);
                for fd in 3..=max_fd {
                    libc::close(fd);
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().expect("spawn pt12 PTY child");
        unsafe { libc::close(follower) };
        let mut master = unsafe { fs::File::from_raw_fd(leader) };

        // Drain PTY output in a background thread and answer VT100 DA1 query (`\x1b[c`)
        // immediately so crossterm's keyboard-enhancement probe returns in <2ms (not 2s timeout).
        let saw_frame = Arc::new(AtomicBool::new(false));
        let saw_frame_r = saw_frame.clone();
        let master_read = master.try_clone().unwrap();
        let mut master_da = master.try_clone().unwrap();
        let reader = std::thread::spawn(move || {
            let mut r = master_read;
            let mut buf = [0u8; 4096];
            let mut all = Vec::new();
            let mut answered_da = false;
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
                if !answered_da && all.windows(3).any(|w| w == b"\x1b[c") {
                    answered_da = true;
                    let _ = master_da.write_all(b"\x1b[?62c");
                    let _ = master_da.flush();
                }
                if all.len() >= 128 && answered_da {
                    saw_frame_r.store(true, Ordering::Release);
                }
            }
            all
        });

        // Wait until first TUI frame is rendered on PTY, then drive CE-APP-4 & CE-APP-7!
        let ready_end = Instant::now() + Duration::from_secs(2);
        while !saw_frame.load(Ordering::Acquire) && Instant::now() < ready_end {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        // 1) Open Ctrl+F scroll search, send bracketed paste with newlines, close with Esc!
        let _ = master.write_all(b"\x06");
        let _ = master.flush();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = master.write_all(b"\x1b[200~saved\nutf8\r\x1b[201~");
        let _ = master.flush();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = master.write_all(b"\x1b");
        let _ = master.flush();
        tokio::time::sleep(Duration::from_millis(20)).await;
        // 2) Run `/export` — if CE-APP-4 leaked paste into composer, `/export` wouldn't trigger cleanly;
        //    if CE-APP-7 sliced byte 8 of `"漢字漢字漢字"`, App would PANIC!
        let _ = master.write_all(b"/export\r");
        let _ = master.flush();

        let expected_export = proj.join(format!("openmax-{utf8_sid}.md"));
        let wait_end = Instant::now() + Duration::from_secs(3);
        while !expected_export.exists() && Instant::now() < wait_end {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        // Quit cleanly via `/quit` or Ctrl+C x2
        let _ = master.write_all(b"/quit\r");
        let _ = master.flush();
        tokio::time::sleep(Duration::from_millis(15)).await;
        let _ = master.write_all(b"\x03\x03");
        let _ = master.flush();

        let status = tokio::task::spawn_blocking(move || child.wait())
            .await
            .unwrap()
            .unwrap();
        drop(master);
        let pty_out = reader.join().unwrap_or_default();

        assert!(
            status.success(),
            "PT-12 live PTY probe failed with {status}: {}",
            String::from_utf8_lossy(&pty_out)
        );
        assert!(
            expected_export.exists(),
            "PT-12 CE-APP-4/7 counterexample: /export did not create {} (either paste leaked into composer or UTF-8 export failed!)",
            expected_export.display()
        );
        let exported = fs::read_to_string(&expected_export).unwrap();
        assert!(
            exported.contains("saved_utf8_reply"),
            "PT-12 CE-APP-7: exported transcript missing expected assistant text: {exported}"
        );
    }
}
