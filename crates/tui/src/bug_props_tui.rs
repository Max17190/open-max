#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use open_max_core::registry;
use open_max_core::sessions::TokenUsage;
use ratatui::backend::TestBackend;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::Terminal;
use serde_json::{json, Map, Value};

use crate::app::approval_call::{detail_of, Call as ApprovalCall};
use crate::app::approval_keys::{
    self, Answer, ApprovalKeys, Step, SETTLE,
};
use crate::check;
use crate::clipboard;
use crate::gate;
use crate::headless::OutputSpool;
use crate::input::Composer;
use crate::stdio;
use crate::theme;
use crate::ui::extensions;
use crate::ui::markdown::{self, StreamingMarkdown};
use crate::ui::screen::ShadowBackend;
use crate::ui::text;
use crate::ui::transcript::{self, Transcript};
use crate::ui::trust_card;
use crate::ui::usage;

// Deterministic SplitMix64 PRNG so every property run is 100% reproducible.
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
        self.next_u64() & 1 == 1
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = crate::test_temp_dir(prefix);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unsafe_terminal_char(s: &str) -> Option<char> {
    s.chars().find(|&c| {
        c == '\x1b'
            || c.is_control()
            || matches!(
                c,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
            )
    })
}

fn plain_line(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

const ADVERSARIAL_FRAGMENTS: &[&str] = &[
    "echo ok",
    "rm -rf /tmp/x",
    "cargo test",
    "\x1b[31mred\x1b[0m",
    "\x1b[2J\x1b[H",
    "\x1b]8;;https://evil.test\x07click\x1b]8;;\x1b\\",
    "\x1b]0;spoofed-title\x07",
    "\x1b(B",
    "\x1b[31",
    "\x1b[\x1b[0m2J",
    "\x00\x07\x08\r\x1f",
    "\x7f",
    "\u{0085}\u{009b}31m",
    "\u{202A}lre",
    "\u{202B}rle",
    "\u{202C}pdf",
    "\u{202D}lro",
    "\u{202E}rlo",
    "\u{2066}lri",
    "\u{2067}rli",
    "\u{2068}fsi",
    "\u{2069}pdi",
    "\u{200E}lrm",
    "\u{200F}rlm",
    "\u{061C}alm",
    "\u{FEFF}bom",
    "\u{2028}ls\u{2029}ps",
    "\tindented",
    "漢字",
    "e\u{0301}",
    "👩\u{200d}💻",
    "❤\u{fe0f}",
    "   ",
];

fn random_adversarial_line(rng: &mut SplitMix64, max_frags: usize) -> String {
    let n = rng.range(1, max_frags);
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(rng.pick(ADVERSARIAL_FRAGMENTS));
        if rng.bool() {
            s.push(' ');
        }
    }
    s
}

fn random_adversarial_multiline(rng: &mut SplitMix64, line_count: usize) -> String {
    let mut out = String::new();
    for i in 0..line_count {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&random_adversarial_line(rng, 4));
    }
    out
}

// ============================================================================
// T4-01: Approval Card (approval_call.rs, approval_keys.rs) & Trust Card Safety
// ============================================================================
#[test]
fn prop_t4_01_approval_and_trust_card_safety() {
    let mut rng = SplitMix64::new(0x5434_0001_A110_0001);

    // Part A: 300 random tool calls (bash, edit_file, write_file, custom) across
    // widths 20..=160 and heights 10..=60.
    for case in 0..300usize {
        let width = rng.range(20, 160) as u16;
        let height = rng.range(10, 60) as u16;
        let line_count = rng.range(1, 150);
        let kind_pick = case % 4;

        let (name, args, pass_started): (String, Value, bool) = match kind_pick {
            0 => {
                let cmd = random_adversarial_multiline(&mut rng, line_count);
                let mut obj = Map::new();
                obj.insert("command".into(), Value::String(cmd));
                if rng.usize(3) == 0 {
                    // Extra field with adversarial key & value.
                    let key = format!("arg_{}", rng.pick(ADVERSARIAL_FRAGMENTS));
                    obj.insert(key, Value::String(random_adversarial_line(&mut rng, 2)));
                }
                ("bash".into(), Value::Object(obj), true)
            }
            1 => {
                let old = random_adversarial_multiline(&mut rng, (line_count / 2).max(1));
                let new = random_adversarial_multiline(&mut rng, (line_count / 2).max(1));
                let path = format!("src/{}.rs", random_adversarial_line(&mut rng, 2));
                let mut obj = Map::new();
                obj.insert("path".into(), Value::String(path));
                obj.insert("old_string".into(), Value::String(old));
                obj.insert("new_string".into(), Value::String(new));
                if rng.bool() {
                    obj.insert(
                        "verify".into(),
                        Value::String(random_adversarial_line(&mut rng, 3)),
                    );
                }
                ("edit_file".into(), Value::Object(obj), true)
            }
            2 => {
                let content = random_adversarial_multiline(&mut rng, line_count);
                let path = format!("out/{}.txt", random_adversarial_line(&mut rng, 2));
                let mut obj = Map::new();
                obj.insert("path".into(), Value::String(path));
                obj.insert("content".into(), Value::String(content));
                if rng.bool() {
                    obj.insert(
                        "verify".into(),
                        Value::String(random_adversarial_line(&mut rng, 2)),
                    );
                }
                ("write_file".into(), Value::Object(obj), true)
            }
            _ => {
                let custom_name = if rng.usize(3) == 0 {
                    format!("custom_{}", rng.pick(ADVERSARIAL_FRAGMENTS))
                } else {
                    format!("deploy_tool_{}", rng.usize(10))
                };
                let mut obj = Map::new();
                let nfields = rng.range(1, 3);
                for f in 0..nfields {
                    let key = if f == 0 && rng.bool() {
                        format!("k{f}_{}", rng.pick(ADVERSARIAL_FRAGMENTS))
                    } else {
                        format!("field_{f}")
                    };
                    let val = random_adversarial_multiline(&mut rng, (line_count / nfields).max(1));
                    obj.insert(key, Value::String(val));
                }
                (custom_name, Value::Object(obj), rng.usize(5) != 0)
            }
        };

        let summary = registry::summarize_call(&name, &args);
        let detail = detail_of(&args);
        let started = pass_started.then_some(&args);
        let mut call = ApprovalCall::of(&name, &summary, &detail, started, &|_| None);

        // Calling drew() BEFORE any lines()/height() has wrapped the call must NOT
        // falsely mark an unread call as read!
        call.drew();
        assert!(
            !call.read,
            "case {case} ({name:?}): drew() marked call read before any frame laid it out"
        );

        let inner = call
            .height(0, width, height)
            .min(height.saturating_sub(2))
            .max(5);
        let step = if rng.bool() {
            Step::Choose
        } else {
            Step::ConfirmAuto
        };

        // Page through the card in order, verifying:
        // 1. Rendered lines never contain raw bidi-reordering or ANSI/control chars.
        // 2. drew() never marks read == true while unseen required rows remain.
        // 3. Scrolling without drew() cannot skip past unseen rows.
        let mut steps = 0usize;
        loop {
            let rendered = call.lines(step, &name, Vec::new(), width, inner);
            for (li, line) in rendered.iter().enumerate() {
                for span in &line.spans {
                    if let Some(bad) = unsafe_terminal_char(&span.content) {
                        panic!(
                            "case {case} ({name:?}) line {li} leaked unsafe char {bad:?} in {:?}",
                            span.content
                        );
                    }
                }
            }
            let (total, _top, page, seen_before, _hold_all, required_end) = call.review_state();
            if seen_before < required_end {
                assert!(
                    !call.read,
                    "case {case}: call marked read before drew() while seen={seen_before} < required_end={required_end}"
                );
            }

            // Attempt rapid scrolling without drawing: top must never advance past seen_before.
            if page > 0 && total > page {
                let mut probe_scrolled = false;
                for _ in 0..3 {
                    probe_scrolled |= call.scroll(call.page());
                }
                if probe_scrolled {
                    let (_, top_after_burst, _, seen_still, _, _) = call.review_state();
                    assert!(
                        top_after_burst <= seen_still,
                        "case {case}: scroll skipped past unseen rows (top={top_after_burst} > seen={seen_still})"
                    );
                    // Restore to current page top before calling drew() by re-clamping? No:
                    // restore back by scrolling up to what was just rendered.
                    while call.review_state().1 > _top {
                        call.scroll(-call.page());
                    }
                    // Re-render current viewport so call.top matches what is drawn.
                    let _ = call.lines(step, &name, Vec::new(), width, inner);
                }
            }

            call.drew();
            let (_, _, _, seen_after, _, req_after) = call.review_state();
            if seen_after < req_after {
                assert!(
                    !call.read,
                    "case {case}: drew() prematurely marked read while seen={seen_after} < required_end={req_after}"
                );
            } else {
                assert!(
                    call.read,
                    "case {case}: call should be read once seen={seen_after} >= required_end={req_after}"
                );
                break;
            }

            assert!(page > 0, "case {case}: expected positive page size at height {height}");
            assert!(call.scroll(call.page()), "case {case}: expected scroll to advance");
            steps += 1;
            assert!(
                steps <= total + 4,
                "case {case}: paging failed to converge after {steps} steps (total={total}, page={page})"
            );
        }
    }

    // Part B: 250 random key/timing/step sequences on ApprovalKeys.
    let base = Instant::now();
    let letters = ['y', 'Y', 'a', 'A', 'n', 'N', 'x', 'l', 's', 'o', ' '];
    for seq in 0..250usize {
        let mut keys = ApprovalKeys::default();
        let mut now_ms = 1_000u64;
        let init_step = if rng.bool() {
            Step::Choose
        } else {
            Step::ConfirmAuto
        };
        keys.show(init_step);
        let mut last_letter_at: Option<u64> = None;

        // 1. Before any frame has drawn, letter(now) MUST reject regardless of elapsed time.
        for _ in 0..rng.range(1, 4) {
            now_ms += rng.range(0, 1_500) as u64;
            let now = base + Duration::from_millis(now_ms);
            assert!(
                !keys.letter(now),
                "seq {seq}: letter accepted before card was drawn"
            );
            last_letter_at = Some(now_ms);
        }

        // Draw the card.
        now_ms += rng.range(1, 50) as u64;
        keys.drawn(base + Duration::from_millis(now_ms));
        let mut shown_at: Option<u64> = Some(now_ms);

        // 2. Rapid typeahead burst (< SETTLE between keys) MUST be rejected even after
        // the card has been on screen for > SETTLE.
        let burst_len = rng.range(2, 8);
        for b in 0..burst_len {
            let delta = rng.range(1, (SETTLE.as_millis() as usize) - 1) as u64;
            now_ms += delta;
            let now = base + Duration::from_millis(now_ms);
            let accepted = keys.letter(now);
            let expect_settled = shown_at.is_some_and(|s| now_ms - s >= SETTLE.as_millis() as u64);
            let expect_paused =
                last_letter_at.is_none_or(|l| now_ms - l >= SETTLE.as_millis() as u64);
            assert_eq!(
                accepted,
                expect_settled && expect_paused,
                "seq {seq} burst {b}: mismatch on settle/pause rule"
            );
            assert!(
                !accepted,
                "seq {seq} burst {b}: rapid typeahead burst must never answer card"
            );
            last_letter_at = Some(now_ms);
        }

        // 3. Random key/timing/step dispatch mirroring app.rs on_chat_key + answer_approval.
        let mut widened_to_auto = false;
        for step_idx in 0..rng.range(6, 16) {
            let gap = match rng.usize(4) {
                0 | 1 => rng.range(1, (SETTLE.as_millis() as usize) - 1) as u64, // rapid burst
                2 => SETTLE.as_millis() as u64,                                  // exact boundary
                _ => rng.range(SETTLE.as_millis() as usize + 1, 900) as u64,     // deliberate pause
            };
            now_ms += gap;
            let now = base + Duration::from_millis(now_ms);

            if rng.usize(5) == 0 && shown_at.is_none() {
                keys.drawn(now);
                shown_at = Some(now_ms);
            }

            let key = match rng.usize(10) {
                0 => KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                1 => KeyEvent {
                    kind: KeyEventKind::Repeat,
                    ..KeyEvent::new(KeyCode::Char(*rng.pick(&letters)), KeyModifiers::NONE)
                },
                2 => KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
                _ => KeyEvent::new(KeyCode::Char(*rng.pick(&letters)), KeyModifiers::NONE),
            };

            let prev_step = keys.step();
            let is_letter = approval_keys::is_letter(&key);
            let expect_settled = shown_at.is_some_and(|s| now_ms - s >= SETTLE.as_millis() as u64);
            let expect_paused =
                last_letter_at.is_none_or(|l| now_ms - l >= SETTLE.as_millis() as u64);
            let letter_ok = if is_letter {
                let got = keys.letter(now);
                assert_eq!(
                    got,
                    expect_settled && expect_paused,
                    "seq {seq} step {step_idx}: letter(now) violated settle/pause invariant"
                );
                last_letter_at = Some(now_ms);
                got
            } else {
                false
            };
            let deliberate = is_letter && letter_ok && key.kind != KeyEventKind::Repeat;

            let answer = approval_keys::key_answer(prev_step, &key)
                .filter(|_| deliberate || !is_letter);

            if prev_step == Step::ConfirmAuto {
                // Rapid/repeat letters or non-'y' letters MUST NOT widen to Auto.
                if is_letter && !deliberate {
                    assert!(
                        answer.is_none(),
                        "seq {seq} step {step_idx}: non-deliberate letter answered ConfirmAuto"
                    );
                    // Mirrors app.rs: step back to Choose instead of widening to Auto.
                    keys.show(Step::Choose);
                    shown_at = None;
                    assert_eq!(keys.step(), Step::Choose);
                    assert!(!keys.settled(now));
                } else if is_letter && key.code != KeyCode::Char('y') && key.code != KeyCode::Char('Y') {
                    assert_ne!(answer, Some(Answer::ConfirmAuto));
                }
            }

            match answer {
                Some(Answer::AskAuto) => {
                    keys.show(Step::ConfirmAuto);
                    shown_at = None;
                }
                Some(Answer::Back) => {
                    keys.show(Step::Choose);
                    shown_at = None;
                }
                Some(Answer::ConfirmAuto) => {
                    assert!(
                        prev_step == Step::ConfirmAuto && deliberate,
                        "seq {seq} step {step_idx}: ConfirmAuto without deliberate settled confirmation"
                    );
                    widened_to_auto = true;
                    keys.show(Step::Choose);
                    shown_at = None;
                }
                _ => {}
            }
        }
        let _ = widened_to_auto;
    }

    // Part C: Trust Card safety — adversarial project paths & stray typeahead/paste rejection.
    for case in 0..40usize {
        let raw_path = format!(
            "/tmp/proj_{case}/{}/{}",
            random_adversarial_line(&mut rng, 3),
            random_adversarial_line(&mut rng, 2)
        );
        let project = PathBuf::from(&raw_path);
        let width = rng.range(12, 120);
        let selected = rng.usize(4);
        let lines = trust_card::test_rows(&project, selected, width);
        for (li, line) in lines.iter().enumerate() {
            for span in &line.spans {
                if let Some(bad) = unsafe_terminal_char(&span.content) {
                    panic!(
                        "trust_card case {case} line {li} leaked unsafe char {bad:?} in {:?}",
                        span.content
                    );
                }
            }
        }
        let tw = rng.range(1, 100) as u16;
        let th = rng.range(1, 25) as u16;
        let mut terminal = Terminal::new(TestBackend::new(tw, th)).unwrap();
        terminal
            .draw(|frame| trust_card::test_render(frame, &project, selected))
            .unwrap();
    }

    // Verify trust_card::ask never grants a mode on multi-char typeahead or paste followed by Enter.
    let stray_inputs: &[&[Event]] = &[
        &[
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ],
        &[
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ],
        &[
            Event::Paste("y".into()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ],
        &[
            Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Event::Paste("x".into()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ],
    ];
    for (idx, events) in stray_inputs.iter().enumerate() {
        let mut term = Terminal::new(ShadowBackend::fixed(
            crate::FrameWriter::new(Vec::<u8>::new(), 4096),
            ratatui::layout::Size::new(80, 24),
            false,
        ))
        .unwrap();
        let mut it = events.iter().cloned();
        let granted = trust_card::ask(&mut term, Path::new("/tmp/safe"), || {
            Ok(it
                .next()
                .unwrap_or(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))))
        })
        .unwrap();
        assert_eq!(
            granted, None,
            "trust_card::ask stray input {idx} unexpectedly granted {granted:?}"
        );
    }
}

// ============================================================================
// T4-02: Composer Gesture Drag Clamping, Empty-Drag Guard & Paste Round-Trip
// ============================================================================
#[test]
fn prop_t4_02_composer_drag_empty_guard_and_paste_roundtrip() {
    let mut rng = SplitMix64::new(0x5434_0002_C0A9_0002);

    const DRAFT_TOKENS: &[&str] = &[
        "alpha",
        "beta_123",
        "crates/tui/src/input.rs:42",
        "漢字",
        "e\u{0301}",
        "👩\u{200d}💻",
        "❤\u{fe0f}",
        " ",
        "  ",
        "\t",
        ",",
        "()",
        "foo-bar",
        "éàü",
        "x",
    ];
    const WIDTHS: &[u16] = &[0, 1, 2, 3, 4, 8, 16, 40, 80, 140];
    const HEIGHTS: &[u16] = &[0, 1, 2, 4, 6, 12];

    let check_invariants = |c: &Composer, ctx: &str| {
        let txt = c.text();
        assert!(txt.is_char_boundary(txt.len()), "{ctx}: invalid UTF-8");
        let (_row, col, line) = c.cursor_context();
        assert!(
            col <= line.chars().count(),
            "{ctx}: cursor col {col} out of bounds for line len {}",
            line.chars().count()
        );
    };

    for case in 0..300usize {
        let mut c = Composer::default();
        let empty_case = case % 15 == 0;
        if !empty_case {
            let lines = rng.range(1, 8);
            let mut draft = String::new();
            for l in 0..lines {
                if l > 0 {
                    draft.push('\n');
                }
                let toks = rng.usize(10);
                for _ in 0..toks {
                    draft.push_str(rng.pick(DRAFT_TOKENS));
                }
            }
            c.load(&draft);
        }
        check_invariants(&c, "initial");

        let w = *rng.pick(WIDTHS);
        let h = *rng.pick(HEIGHTS);
        let _ = c.render(w, h);
        check_invariants(&c, "after render");

        // Empty/OOB drag guard: must never panic even on zero-width/zero-height rects or u16::MAX coords.
        let oob_coords = [
            (0u16, 0u16),
            (u16::MAX, u16::MAX),
            (w.saturating_add(50), h.saturating_add(50)),
            (rng.usize(100) as u16, rng.usize(20) as u16),
        ];
        if empty_case {
            for &(cx, cy) in &oob_coords {
                c.click_at(w, h, cx, cy);
                c.drag_to(0, 0, u16::MAX, u16::MAX);
                c.drag_to(w, h, cx, cy);
                assert!(!c.select_word_at(w, h, cx, cy));
                assert!(!c.select_line_at(w, h, cx, cy));
                c.finish_selection();
                assert!(!c.has_selection());
                check_invariants(&c, "empty drag");
            }
        }

        // Word selection + arbitrary drag_to must remain a superset of initial word bounds.
        let start_x = rng.usize(w.max(4) as usize + 10) as u16;
        let start_y = rng.usize(h.max(2) as usize + 5) as u16;
        if c.select_word_at(w, h, start_x, start_y) {
            let init = c
                .selection_bounds()
                .expect("select_word_at returned true but no selection bounds");
            for d in 0..6 {
                let (dw, dh) = if d == 0 {
                    (0, 0)
                } else {
                    (*rng.pick(WIDTHS), *rng.pick(HEIGHTS))
                };
                let (dx, dy) = if d == 1 {
                    (u16::MAX, u16::MAX)
                } else if d == 2 {
                    (0, 0)
                } else {
                    (rng.usize(90) as u16, rng.usize(15) as u16)
                };
                c.drag_to(dw, dh, dx, dy);
                let after = c
                    .selection_bounds()
                    .expect("selection vanished during word drag");
                assert!(
                    after.0 <= init.0 && after.1 >= init.1,
                    "case {case} word drag {d}: {after:?} shrank below initial {init:?}"
                );
                assert!(c.selected_text().is_some());
                check_invariants(&c, "after word drag");
            }
            c.finish_selection();
            let final_b = c
                .selection_bounds()
                .expect("word selection cleared on finish");
            assert!(final_b.0 <= init.0 && final_b.1 >= init.1);
        }

        // Line selection + arbitrary drag_to must remain a superset of initial line bounds.
        let lstart_x = rng.usize(w.max(4) as usize + 10) as u16;
        let lstart_y = rng.usize(h.max(2) as usize + 5) as u16;
        if c.select_line_at(w, h, lstart_x, lstart_y) {
            let init = c
                .selection_bounds()
                .expect("select_line_at returned true but no selection bounds");
            for d in 0..6 {
                let (dw, dh) = if d == 0 {
                    (0, 0)
                } else {
                    (*rng.pick(WIDTHS), *rng.pick(HEIGHTS))
                };
                let (dx, dy) = if d == 1 {
                    (u16::MAX, u16::MAX)
                } else if d == 2 {
                    (0, 0)
                } else {
                    (rng.usize(90) as u16, rng.usize(15) as u16)
                };
                c.drag_to(dw, dh, dx, dy);
                let after = c
                    .selection_bounds()
                    .expect("selection vanished during line drag");
                assert!(
                    after.0 <= init.0 && after.1 >= init.1,
                    "case {case} line drag {d}: {after:?} shrank below initial {init:?}"
                );
                assert!(c.selected_text().is_some());
                check_invariants(&c, "after line drag");
            }
            c.finish_selection();
        }

        // Paste collapse -> expand byte-for-byte round-trip.
        let mut pc = Composer::default();
        let prefix = if rng.bool() {
            format!("pre_{} ", rng.pick(DRAFT_TOKENS))
        } else {
            String::new()
        };
        let suffix = if rng.bool() {
            format!(" {}_post", rng.pick(DRAFT_TOKENS))
        } else {
            String::new()
        };
        pc.insert_str(&prefix);
        pc.insert_str(&suffix);
        // Move cursor back before suffix.
        for _ in 0..suffix.chars().count() {
            pc.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }

        let large_payload = if rng.bool() {
            // Large multi-line payload (>= 10 lines triggers collapse).
            let nlines = rng.range(10, 35);
            let mut body = String::new();
            for i in 0..nlines {
                if i > 0 {
                    body.push('\n');
                }
                let _ = write!(body, "L{i}: ");
                for _ in 0..rng.range(1, 5) {
                    body.push_str(rng.pick(DRAFT_TOKENS));
                }
            }
            if rng.bool() {
                body.push('\n');
            }
            body
        } else {
            // Large single-line payload (>= 1000 chars triggers collapse).
            let mut body = String::with_capacity(1_400);
            while body.chars().count() < 1_050 {
                body.push_str(rng.pick(DRAFT_TOKENS));
            }
            body
        };

        // Ensure cursor is at exact boundary between prefix and suffix using fresh composer
        // if multi-char graphemes made Left step over more than 1 char.
        pc.clear();
        pc.insert_str(&prefix);
        let expected_before_suffix = format!("{prefix}{large_payload}");
        let expected_full = format!("{prefix}{large_payload}{suffix}");

        pc.insert_paste(&large_payload);
        assert!(
            pc.cursor_context().2.contains("[pasted #1:"),
            "case {case}: large payload was not collapsed to paste marker"
        );
        assert_eq!(
            pc.text(),
            expected_before_suffix,
            "case {case}: collapsed paste text() mismatch"
        );
        // Append suffix after marker, then step back onto marker end and expand.
        if !suffix.is_empty() {
            let marker_end_col = pc.cursor_context().1;
            pc.insert_str(&suffix);
            while pc.cursor_context().1 > marker_end_col {
                pc.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
            }
        }
        assert_eq!(
            pc.text(),
            expected_full,
            "case {case}: collapsed paste + suffix text() mismatch"
        );
        assert!(
            pc.expand_paste_at_cursor(),
            "case {case}: expand_paste_at_cursor failed at marker"
        );
        assert_eq!(
            pc.text(),
            expected_full,
            "case {case}: expanded paste lost/corrupted bytes"
        );
        check_invariants(&pc, "after paste expand");
        let _ = pc.render(*rng.pick(WIDTHS), *rng.pick(HEIGHTS));
        check_invariants(&pc, "after paste render");
    }
}

// ============================================================================
// T4-03: Text Primitives, Markdown Narrow Fence Rail & Transcript Resize Anchor
// ============================================================================
#[test]
fn prop_t4_03_text_primitives_markdown_fence_rail_and_transcript_anchor() {
    let mut rng = SplitMix64::new(0x5434_0003_7E87_0003);

    // Part A: 500 random Unicode strings × widths 0..=120.
    const UNICODE_PIECES: &[&str] = &[
        "abc",
        "word",
        "path/to/file.rs:42",
        " ",
        "\t",
        "\n",
        "\r\n",
        "\x1b[31m",
        "\x1b[0m",
        "\x1b[1;38;5;196m",
        "\x1b]8;;https://example.com\x07",
        "\x1b]8;;\x1b\\",
        "\x1b(B",
        "\x1b[31",
        "\x1b[\x1b[31m0m",
        "\x1b]0;unterminated",
        "\x1b",
        "漢字",
        "かな",
        "e\u{0301}",
        "a\u{0300}\u{0301}",
        "\u{0308}",
        "👩\u{200d}💻",
        "❤\u{fe0f}",
        "🇺🇸",
        "👍\u{1f3fd}",
        "\u{202E}",
        "\u{2066}",
        "\u{2069}",
        "\u{200E}",
        "\u{200F}",
        "\u{1100}\u{1161}\u{11a8}",
        "!",
        "-",
    ];
    const SAMPLE_WIDTHS: &[usize] = &[0, 1, 2, 3, 4, 5, 7, 8, 12, 20, 45, 80, 120];

    for case in 0..500usize {
        let mut s = String::new();
        for _ in 0..rng.range(0, 18) {
            s.push_str(rng.pick(UNICODE_PIECES));
        }

        // 1. strip_escapes idempotent & zero ESCs.
        let stripped = text::strip_escapes(&s);
        assert!(
            !stripped.contains('\x1b'),
            "case {case}: strip_escapes left raw ESC in output for input {s:?} -> {stripped:?}"
        );
        let twice = text::strip_escapes(&stripped);
        assert_eq!(
            twice, stripped,
            "case {case}: strip_escapes not idempotent for {s:?} -> {stripped:?} -> {twice:?}"
        );

        // 2. clip and clip_inline width bounds across 0..=120.
        let extra_w = rng.range(0, 120);
        for &w in SAMPLE_WIDTHS.iter().chain(std::iter::once(&extra_w)) {
            let clipped = text::clip(&s, w);
            assert!(
                text::width(&clipped) <= w,
                "case {case} w={w}: width(clip({s:?})) = {} > {w} ({clipped:?})",
                text::width(&clipped)
            );
            let inline = text::clip_inline(&s, w);
            assert!(
                text::width(&inline) <= w,
                "case {case} w={w}: width(clip_inline({s:?})) = {} > {w} ({inline:?})",
                text::width(&inline)
            );
            assert!(
                !inline.contains(['\n', '\r']),
                "case {case} w={w}: clip_inline retained line break in {inline:?}"
            );
        }

        // 3. word_bounds / line_bounds valid UTF-8 boundaries.
        let char_count = s.chars().count();
        let char_to_byte = |ci: usize| {
            s.char_indices()
                .nth(ci)
                .map_or(s.len(), |(bi, _)| bi)
        };
        let offsets = [
            0,
            char_count / 2,
            char_count.saturating_sub(1),
            char_count,
            char_count + 7,
        ];
        for off in offsets {
            let (ws, we) = text::word_bounds(&s, off);
            assert!(ws <= we && we <= char_count, "case {case} off={off}: bad word_bounds ({ws},{we})/{char_count}");
            let (wb0, wb1) = (char_to_byte(ws), char_to_byte(we));
            assert!(s.is_char_boundary(wb0) && s.is_char_boundary(wb1));
            let _ = &s[wb0..wb1];

            let (ls, le) = text::line_bounds(&s, off);
            assert!(ls <= le && le <= char_count, "case {case} off={off}: bad line_bounds ({ls},{le})/{char_count}");
            let (lb0, lb1) = (char_to_byte(ls), char_to_byte(le));
            assert!(s.is_char_boundary(lb0) && s.is_char_boundary(lb1));
            let _ = &s[lb0..lb1];
        }
    }

    // Pin smuggled-CSI idempotency counterexample explicitly.
    let smuggled = text::strip_escapes("\x1b[\x1b[31m0m");
    assert!(!smuggled.contains('\x1b') && text::strip_escapes(&smuggled) == smuggled);

    // Part B: 150 random fenced markdown blocks wrapped at widths 4..=80.
    const CODE_PIECES: &[&str] = &[
        "fn main() {}",
        "let value = compute(alpha, beta, gamma);",
        "    ",
        "\t",
        "superlongunbrokenidentifier_1234567890_abcdef",
        "漢字コード",
        "e\u{0301}",
        "👩\u{200d}💻",
        " ",
        "x",
        "a + b == c",
        "// comment here",
    ];
    const LANGS: &[&str] = &["", "rust", "py", "json", "very_long_fence_language_name_12345"];
    let rail_style = Style::new().fg(theme::DIM);

    for case in 0..150usize {
        let lang = *rng.pick(LANGS);
        let mut md = format!("```{lang}\n");
        let nlines = rng.range(1, 12);
        for _ in 0..nlines {
            match rng.usize(5) {
                0 => md.push_str("        "),
                1 => md.push('\t'),
                2 => md.push_str("  "),
                _ => {}
            }
            for _ in 0..rng.range(0, 6) {
                md.push_str(rng.pick(CODE_PIECES));
            }
            md.push('\n');
        }
        md.push_str("```\n");

        let rendered = markdown::render(&md);
        let has_label = !lang.is_empty();
        let widths = [4u16, 5, 7, 8, 9, 12, rng.range(4, 80) as u16];
        for w in widths {
            let wrapped = transcript::wrap_lines(&rendered, w);
            for (ri, row) in wrapped.iter().enumerate() {
                assert!(
                    !row.spans.is_empty(),
                    "fence case {case} w={w} row {ri}: empty spans"
                );
                assert!(
                    row.spans[0].content.starts_with("│ "),
                    "fence case {case} w={w} row {ri}: lost fence rail prefix in {:?}",
                    plain_line(row)
                );
                assert_eq!(
                    row.spans[0].style,
                    rail_style,
                    "fence case {case} w={w} row {ri}: wrong fence rail style"
                );
            }
            // Code-body lines (excluding optional DIM-styled language label) always keep
            // the fence rail as a distinct leading "│ " span in DIM style.
            let body = if has_label { &rendered[1..] } else { &rendered[..] };
            for (ri, row) in transcript::wrap_lines(body, w).iter().enumerate() {
                assert_eq!(
                    row.spans.first().map(|s| (s.content.as_ref(), s.style)),
                    Some(("│ ", rail_style)),
                    "fence body case {case} w={w} row {ri}: lost distinct fence rail span in {:?}",
                    plain_line(row)
                );
            }
        }

        // Also check StreamingMarkdown preserves the rail prefix & style across narrow streaming updates.
        let sw = rng.range(4, 80) as u16;
        let mut sm = StreamingMarkdown::default();
        let step = rng.range(3, 19);
        let mut end = 0usize;
        while end < md.len() {
            let mut next = (end + step).min(md.len());
            while !md.is_char_boundary(next) {
                next += 1;
            }
            sm.update(&md[..next], sw);
            end = next;
        }
        let mut streamed = Vec::new();
        sm.copy_into(&mut streamed);
        for (ri, row) in streamed.iter().enumerate() {
            assert!(
                row.spans
                    .first()
                    .is_some_and(|s| s.content.starts_with("│ ") && s.style == rail_style),
                "streaming fence case {case} w={sw} row {ri}: lost fence rail in {:?}",
                plain_line(row)
            );
        }
    }

    // Part C: 150 transcripts anchored at random scroll offsets resized across widths 12..=140.
    for case in 0..150usize {
        let chunked = case % 5 == 0;
        if chunked {
            transcript::set_chunk_lines(Some(4));
        }
        let mut t = Transcript::new();
        let w0 = rng.range(12, 140) as u16;
        t.set_width(w0);

        let nblocks = rng.range(3, 18);
        for b in 0..nblocks {
            match rng.usize(4) {
                0 => {
                    let s = format!("user block {b}: {}", "word ".repeat(rng.range(2, 20)));
                    t.push_user(vec![Line::from(s)]);
                }
                1 => {
                    let nlines = if chunked && b == 1 { 12 } else { rng.range(1, 5) };
                    let ls = (0..nlines)
                        .map(|i| {
                            Line::from(format!(
                                "assistant b{b} l{i} {}",
                                "token ".repeat(rng.range(2, 14))
                            ))
                        })
                        .collect();
                    t.push_assistant(ls);
                }
                2 => {
                    let body: String = (0..rng.range(2, 15))
                        .map(|i| format!("tool out {b}-{i} {}\n", "x".repeat(rng.range(5, 30))))
                        .collect();
                    t.push_tool(
                        vec![Line::from(format!("✓ bash #{b}"))],
                        body,
                        rng.bool(),
                    );
                }
                _ => {
                    t.push(markdown::render(&format!(
                        "System note {b}\n```rust\nlet x_{b} = {};\n```",
                        "1 + ".repeat(rng.range(2, 12))
                    )));
                }
            }
        }
        if chunked {
            transcript::set_chunk_lines(None);
        }

        assert!(t.anchor_at(0).is_none());
        let total = t.len();
        assert!(total > 0);
        let off = rng.range(1, total);
        let orig_idx = total.saturating_sub(off).min(total - 1);
        let orig_block_id = t
            .block_id_at(orig_idx)
            .expect("orig_idx must map to a block");
        let anchor = t.anchor_at(off).expect("anchor_at(off) must succeed");

        let resize_seq = [12u16, 140, rng.range(12, 140) as u16, rng.range(12, 140) as u16, w0];
        for w in resize_seq {
            t.set_width(w);
            let resolved_off = t.resolve_anchor(anchor);
            assert!(
                resolved_off > 0 && resolved_off <= t.len(),
                "case {case} w={w}: resolved_off={resolved_off} out of range 1..={}",
                t.len()
            );
            let new_idx = t.len() - resolved_off;
            let got_id = t.block_id_at(new_idx);
            assert_eq!(
                got_id,
                Some(orig_block_id),
                "case {case} w0={w0} -> w={w}: anchor drifted from block id {orig_block_id} to {got_id:?}"
            );
        }
    }
}

// ============================================================================
// T4-04: URL Credential Redaction, OSC 52 Clipboard & Usage Accounting
// ============================================================================
#[test]
fn prop_t4_04_url_redaction_osc52_and_usage_accounting() {
    let mut rng = SplitMix64::new(0x5434_0004_05C5_0004);

    // Part A: 400 random URLs with mixed-case http/https, user:pass@, IPv6, ports, paths, queries.
    const HOSTS: &[&str] = &[
        "api.example.com",
        "127.0.0.1",
        "localhost",
        "[::1]",
        "[2001:db8::1]",
        "[2001:db8::443]",
        "[fe80::80]",
        "sub.domain.internal",
    ];
    const PORTS: &[&str] = &["", ":80", ":443", ":8080", ":11434", ":8443"];
    const PATHS: &[&str] = &["", "/", "/v1", "/api/v2/chat", "/v1/models/"];
    const QUERIES: &[&str] = &[
        "",
        "?api-version=2025",
        "?email=bob@other.test&next=a/b",
        "?k=v#frag",
        "#section",
    ];

    for case in 0..400usize {
        let base_scheme = if rng.bool() { "https" } else { "http" };
        let scheme: String = base_scheme
            .chars()
            .map(|c| if rng.bool() { c.to_ascii_uppercase() } else { c })
            .collect();
        let user = format!("usr{case}");
        let pass = if rng.usize(4) == 0 {
            format!("P@ss:Secret!{case}_{}", rng.usize(9999))
        } else {
            format!("SecretTok{case}_{}", rng.usize(9999))
        };
        let host = *rng.pick(HOSTS);
        let port = *rng.pick(PORTS);
        let path = *rng.pick(PATHS);
        let query = *rng.pick(QUERIES);
        let lead = if rng.usize(5) == 0 { "  " } else { "" };
        let trail = if rng.usize(5) == 0 { " " } else { "" };

        let url = format!("{lead}{scheme}://{user}:{pass}@{host}{port}{path}{query}{trail}");
        let displayed = extensions::display_base_url(&url);
        let extracted = extensions::endpoint_host(&url);

        let userinfo = format!("{user}:{pass}@");
        assert!(
            !displayed.contains(&pass) && !displayed.contains(&userinfo),
            "case {case}: display_base_url leaked credentials: url={url:?} -> {displayed:?}"
        );
        assert!(
            displayed.contains(host),
            "case {case}: display_base_url corrupted host {host:?}: url={url:?} -> {displayed:?}"
        );
        assert!(
            displayed.starts_with(&format!("{base_scheme}://")),
            "case {case}: display_base_url did not normalize scheme: url={url:?} -> {displayed:?}"
        );

        let got_host = extracted.unwrap_or_else(|| {
            panic!("case {case}: endpoint_host returned None for valid url {url:?}")
        });
        assert!(
            !got_host.contains(&pass) && !got_host.contains(&userinfo) && !got_host.contains('@'),
            "case {case}: endpoint_host leaked credentials: url={url:?} -> {got_host:?}"
        );
        assert!(
            !got_host.contains('?') && !got_host.contains('#'),
            "case {case}: endpoint_host included query/fragment: url={url:?} -> {got_host:?}"
        );
        let expected_host = match port {
            "" | ":80" | ":443" => host.to_string(),
            p => format!("{host}{p}"),
        };
        assert_eq!(
            got_host, expected_host,
            "case {case}: endpoint_host mismatch for url={url:?}"
        );
    }

    // Edge cases: empty host after userinfo, non-URL strings, unicode garbage must never panic.
    for edge in [
        "",
        "   ",
        "not a url",
        "HTTP://alice:secret@",
        "HTTPS://alice:secret@/v1",
        "https://alice:secret@?a=1",
        "http://",
        "://",
        "https://[::1]:80/v1",
        "ftp://alice:secret@host.example/v1",
        "ws://alice:secret@host.example:9000/ws?x=1",
        "https://alice:secret@api.example.com?email=bob@other.test",
    ] {
        let d = extensions::display_base_url(edge);
        let h = extensions::endpoint_host(edge);
        assert!(!d.contains("secret"), "edge {edge:?} leaked in display: {d:?}");
        if let Some(h) = h {
            assert!(!h.contains("secret"), "edge {edge:?} leaked in host: {h:?}");
        }
    }
    assert_eq!(
        extensions::display_base_url("https://alice:secret@api.example.com?email=bob@other.test"),
        "https://api.example.com?email=bob@other.test"
    );
    assert_eq!(
        extensions::endpoint_host("https://alice:secret@api.example.com:443?email=bob@other.test")
            .as_deref(),
        Some("api.example.com")
    );

    // Part B: 300 random UTF-8 / control / emoji strings through OSC 52 base64 encoder.
    const OSC_CHARS: &[&str] = &[
        "a", "Z", "0", " ", "\t", "\n", "\r", "\0", "\x07", "\x1b", "\x7f",
        "\u{0080}", "é", "漢字", "🦀", "👩\u{200d}💻", "\u{202E}", "e\u{0301}", "+", "/", "=",
    ];
    for case in 0..300usize {
        let len = if case < 12 {
            case
        } else {
            rng.range(0, 128)
        };
        let mut s = String::new();
        for _ in 0..len {
            s.push_str(rng.pick(OSC_CHARS));
        }

        let b64 = clipboard::base64_encode(s.as_bytes());
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .unwrap_or_else(|e| panic!("case {case}: invalid base64 {b64:?}: {e}"));
        assert_eq!(
            decoded,
            s.as_bytes(),
            "case {case}: base64 round-trip mismatch"
        );

        let mut wire = Vec::new();
        assert!(clipboard::copy_text(&mut wire, &s));
        assert!(wire.starts_with(b"\x1b]52;c;") && wire.ends_with(b"\x07"));
        let payload = &wire[b"\x1b]52;c;".len()..wire.len() - 1];
        let wire_decoded = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("valid OSC 52 base64");
        assert_eq!(wire_decoded, s.as_bytes(), "case {case}: OSC 52 round-trip mismatch");
    }
    // Over-cap (> 100_000 base64 bytes) returns false and writes nothing.
    let huge = "A".repeat(80_000);
    let mut wire = Vec::new();
    assert!(!clipboard::copy_text(&mut wire, &huge) && wire.is_empty());

    // Part C: 200 random TokenUsage slices fed to usage::Totals::from_records.
    const EXTREMES: &[u64] = &[0, 1, 42, 1_000, 1_000_000, u64::MAX / 2, u64::MAX - 1, u64::MAX];
    for case in 0..200usize {
        let n = if case == 0 { 0 } else { rng.range(1, 32) };
        let mut records = Vec::with_capacity(n);
        let (mut exp_prompt, mut exp_comp, mut exp_cached, mut exp_cached_reqs, mut exp_cached_prompt) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        for _ in 0..n {
            let prompt = if rng.usize(3) == 0 {
                *rng.pick(EXTREMES)
            } else {
                rng.next_u64() % 10_000_000
            };
            let completion = if rng.usize(3) == 0 {
                *rng.pick(EXTREMES)
            } else {
                rng.next_u64() % 1_000_000
            };
            let cached = if rng.bool() {
                let c = if rng.usize(4) == 0 {
                    *rng.pick(EXTREMES)
                } else {
                    rng.next_u64() % prompt.max(1)
                };
                Some(c)
            } else {
                None
            };
            exp_prompt = exp_prompt.saturating_add(prompt);
            exp_comp = exp_comp.saturating_add(completion);
            if let Some(c) = cached {
                exp_cached_reqs += 1;
                exp_cached = exp_cached.saturating_add(c);
                exp_cached_prompt = exp_cached_prompt.saturating_add(prompt);
            }
            records.push(TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                cached_tokens: cached,
                ..Default::default()
            });
        }

        let totals = usage::Totals::from_records(&records);
        assert_eq!(totals.requests, records.len() as u64, "case {case}: request count mismatch");
        assert_eq!(totals.prompt, exp_prompt, "case {case}: prompt sum mismatch");
        assert_eq!(totals.completion, exp_comp, "case {case}: completion sum mismatch");
        assert_eq!(totals.cached, exp_cached, "case {case}: cached sum mismatch");
        assert_eq!(totals.cached_requests, exp_cached_reqs, "case {case}: cached_requests mismatch");
        assert_eq!(totals.cached_prompt, exp_cached_prompt, "case {case}: cached_prompt mismatch");

        let rows = totals.rows();
        assert_eq!(rows.len(), 3);
        if records.is_empty() {
            assert!(rows.iter().all(|(_, v)| v == "not reported"));
        } else {
            assert!(rows[0].1.contains(&format!("over {} request", records.len())));
        }
        assert_eq!(usage::exact(exp_prompt).replace(',', ""), exp_prompt.to_string());
        let a = rng.next_u64() % 100;
        let b = rng.next_u64() % 100;
        assert_eq!(usage::shortfall(a, b).is_some(), b > a);
    }
}

// ============================================================================
// T4-05: --second-look Shell Analyzer, Truncation Fail-Closed & Symlink Skip
// ============================================================================
#[test]
fn prop_t4_05_check_shell_analyzer_truncation_and_symlink_skip() {
    let mut rng = SplitMix64::new(0x5434_0005_C4EC_0005);

    // Part A: 600 random Unicode/quote/heredoc/pipe shell strings.
    const SHELL_PIECES: &[&str] = &[
        "cargo test",
        "pytest",
        "echo ok",
        "true",
        "tail -n 20",
        "grep -q x",
        "set -o pipefail",
        "set -euo pipefail",
        "set +o pipefail",
        "cd /tmp",
        "rm -rf /tmp/x",
        " | ",
        " || ",
        " && ",
        "; ",
        " & ",
        "\n",
        "\r\n",
        "(",
        ")",
        "!",
        "'single quote'",
        "'unterminated",
        "\"double $var $(sub)\"",
        "\"unterminated\\",
        "$'ansi\\nquote'",
        "<<EOF\nbody\nEOF\n",
        "<<-'END'\n\t$(not_subst)\n\tEND\n",
        "<<UNTERM\nbody",
        "<<<'here'",
        "2>&1",
        ">/dev/null",
        ">out.txt",
        "# comment\n",
        "\\",
        "\\\n",
        "漢字",
        "🦀",
        "e\u{0301}",
        " ",
    ];

    for _ in 0..600usize {
        let mut cmd = String::new();
        for _ in 0..rng.range(0, 14) {
            cmd.push_str(rng.pick(SHELL_PIECES));
        }
        let _ = check::strip_shell_literals(&cmd);
        let _ = check::analyze_bash_command(&cmd);
    }

    // Masked-exit families MUST NEVER be classified as unmasked verification.
    const VERIFY_CMDS: &[&str] = &[
        "cargo test",
        "cargo test --workspace",
        "pytest tests/",
        "python3 -m unittest",
        "npm test",
        "go test ./...",
        "make check",
        "rustc --test foo.rs",
    ];
    for &cmd in VERIFY_CMDS {
        assert!(
            check::is_unmasked_verification_bash(cmd),
            "baseline command should be unmasked verification: {cmd}"
        );
        let masked_forms = [
            format!("{cmd} || true"),
            format!("{cmd} || echo ok"),
            format!("{cmd} | tail"),
            format!("{cmd} | tail -n 20"),
            format!("{cmd} | head -n 50"),
            format!("{cmd} | cat"),
            format!("{cmd}; echo ok"),
            format!("{cmd}; true"),
            format!("{cmd} &"),
            format!("{cmd} & wait"),
            format!("{cmd}\necho ok"),
            format!("! {cmd}"),
            format!("set -o pipefail; set +o pipefail; {cmd} | tail"),
        ];
        for masked in &masked_forms {
            assert!(
                !check::is_unmasked_verification_bash(masked),
                "masked-exit command wrongly passed as unmasked verification: {masked:?}"
            );
        }

        // Unmasked with pipefail MUST pass.
        for piped in [
            format!("set -o pipefail; {cmd} | tail"),
            format!("set -euo pipefail; {cmd} | tail -n 20"),
            format!("set -o pipefail && {cmd} | head -n 10"),
        ] {
            assert!(
                check::is_unmasked_verification_bash(&piped),
                "pipefail command should be unmasked verification: {piped:?}"
            );
        }
    }

    // Part B: Trees exceeding `limit` fed to scan_tree_limited set truncated == true (fail-closed).
    for &limit in &[1usize, 2, 5, 10] {
        // Excess files -> trunc_f == true.
        let tmp_f = TempDir::new("openmax-prop-trunc-f");
        let n_files = limit + rng.range(1, 8);
        for i in 0..n_files {
            std::fs::write(tmp_f.path().join(format!("f_{i}.txt")), b"x").unwrap();
        }
        let (files, _dirs, trunc_f, trunc_d) = check::scan_tree_limited(tmp_f.path(), &[], limit);
        assert!(
            trunc_f && files.len() == limit && !trunc_d,
            "limit={limit} n_files={n_files}: expected trunc_f=true, got trunc_f={trunc_f}, len={}",
            files.len()
        );

        // Excess directories -> trunc_d == true.
        let tmp_d = TempDir::new("openmax-prop-trunc-d");
        let n_dirs = limit + rng.range(1, 6);
        for i in 0..n_dirs {
            std::fs::create_dir(tmp_d.path().join(format!("d_{i}"))).unwrap();
        }
        let (_files, dirs, trunc_f, trunc_d) = check::scan_tree_limited(tmp_d.path(), &[], limit);
        assert!(
            trunc_d && dirs.len() == limit && !trunc_f,
            "limit={limit} n_dirs={n_dirs}: expected trunc_d=true, got trunc_d={trunc_d}, len={}",
            dirs.len()
        );

        // Within limit -> neither truncated.
        let tmp_ok = TempDir::new("openmax-prop-trunc-ok");
        for i in 0..limit {
            std::fs::write(tmp_ok.path().join(format!("ok_{i}.txt")), b"y").unwrap();
        }
        let (files, dirs, trunc_f, trunc_d) = check::scan_tree_limited(tmp_ok.path(), &[], limit);
        assert!(
            !trunc_f && !trunc_d && files.len() == limit && dirs.is_empty(),
            "limit={limit}: unexpected truncation"
        );
    }

    // Part C: Symlinks inside skipped dir pointing outside and vice-versa decided strictly by symlink location.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        for round in 0..16usize {
            let tmp = TempDir::new("openmax-prop-symlink");
            let skipped = tmp.path().join(format!("skipped_{round}"));
            let outside = tmp.path().join(format!("outside_{round}"));
            std::fs::create_dir_all(&skipped).unwrap();
            std::fs::create_dir_all(&outside).unwrap();

            let out_file = outside.join("real_outside.txt");
            let in_file = skipped.join("real_skipped.txt");
            std::fs::write(&out_file, b"out").unwrap();
            std::fs::write(&in_file, b"in").unwrap();

            // 1. Symlink INSIDE skipped dir pointing OUTSIDE (to file, to dir, and dangling).
            let inside_to_out_file = skipped.join("link_to_outside_file");
            let inside_to_out_dir = skipped.join("link_to_outside_dir");
            let inside_dangling = skipped.join("link_dangling");
            symlink(&out_file, &inside_to_out_file).unwrap();
            symlink(&outside, &inside_to_out_dir).unwrap();
            symlink(outside.join("nonexistent"), &inside_dangling).unwrap();

            // 2. Symlink OUTSIDE skipped dir pointing INSIDE (to file, to skipped dir, and dangling).
            let outside_to_in_file = outside.join("link_to_skipped_file");
            let outside_to_in_dir = outside.join("link_to_skipped_dir");
            let outside_dangling = outside.join("link_dangling_into_skipped");
            symlink(&in_file, &outside_to_in_file).unwrap();
            symlink(&skipped, &outside_to_in_dir).unwrap();
            symlink(skipped.join("nonexistent"), &outside_dangling).unwrap();

            let skip = vec![skipped.clone()];
            let cskip = check::canonical_skips(&skip);

            for p in [&inside_to_out_file, &inside_to_out_dir, &inside_dangling] {
                assert!(
                    check::matches_skipped(p, &skip, &cskip, false),
                    "round {round}: symlink inside skipped dir must be skipped: {}",
                    p.display()
                );
            }
            for p in [&outside_to_in_file, &outside_to_in_dir, &outside_dangling] {
                assert!(
                    !check::matches_skipped(p, &skip, &cskip, false),
                    "round {round}: symlink outside skipped dir must NOT be skipped: {}",
                    p.display()
                );
            }

            // contains=true: root contains skipped, outside does not (even with symlink to skipped).
            assert!(check::matches_skipped(tmp.path(), &skip, &cskip, true));
            assert!(!check::matches_skipped(&outside, &skip, &cskip, true));
            assert!(!check::matches_skipped(&outside_to_in_dir, &skip, &cskip, true));
        }
    }
}

// ============================================================================
// T4-06: Stdio Validator, OutputSpool Losslessness & /gate Message Cap
// ============================================================================
#[test]
fn prop_t4_06_stdio_validator_output_spool_and_gate_cap() {
    let mut rng = SplitMix64::new(0x5434_0006_57D1_0006);

    // Part A: 400 random invalid JSONL lines fed to stdio::validate_line.
    let valid_lines = [
        json!({
            "type": "hello",
            "proto": stdio::PROTO,
            "protocol_version": stdio::PROTO_VERSION,
            "session_id": "s1",
            "version": "1.0.0",
            "project": "/tmp/p",
            "continued": false
        })
        .to_string(),
        json!({"cmd": "user", "text": "hello"}).to_string(),
        json!({"cmd": "approve", "approval_id": "a1", "approved": true}).to_string(),
        json!({"cmd": "approval_mode", "mode": "auto"}).to_string(),
        json!({"cmd": "rewind", "turn": 0}).to_string(),
        json!({"cmd": "quit"}).to_string(),
        json!({"type": "protocol_error", "message": "oops"}).to_string(),
        json!({"type": "approval_mode", "mode": "ask"}).to_string(),
        json!({"type": "forked", "session_id": "s2", "parent_id": "s1", "message_index": 2}).to_string(),
        json!({"type": "transcript", "session_id": "s1", "messages": [{"role": "user", "content": "hi"}], "truncated": false}).to_string(),
        json!({"session_id": "s1", "type": "done", "stop_reason": "stop"}).to_string(),
    ];
    for ok_line in &valid_lines {
        assert!(
            stdio::validate_line(ok_line).is_ok(),
            "valid stdio line rejected: {ok_line}"
        );
    }

    const RAW_GARBAGE: &[&str] = &[
        "",
        "   ",
        "not json",
        "{",
        "[]",
        "123",
        "null",
        "true",
        "\"hello\"",
        "{}",
        "{\"cmd\":123}",
        "{\"type\":456}",
        "{\"cmd\":\"unknown_\u{1f980}\"}",
        "\u{0000}\u{202E}{invalid}",
    ];
    for case in 0..400usize {
        let bad = match case % 12 {
            0 => {
                // Foreign proto.
                let foreign = format!("other-proto/{}", rng.range(0, 99));
                json!({
                    "type": "hello",
                    "proto": foreign,
                    "protocol_version": stdio::PROTO_VERSION,
                    "session_id": "s",
                    "version": "0",
                    "project": "/p"
                })
                .to_string()
            }
            1 => {
                // Bad protocol_version (integer != PROTO_VERSION, string, negative, null).
                let bad_ver = match rng.usize(4) {
                    0 => json!(stdio::PROTO_VERSION.wrapping_add(rng.range(1, 50) as u32)),
                    1 => json!(stdio::PROTO_VERSION.saturating_sub(rng.range(1, 14) as u32)),
                    2 => json!(stdio::PROTO_VERSION.to_string()),
                    _ => Value::Null,
                };
                json!({
                    "type": "hello",
                    "proto": stdio::PROTO,
                    "protocol_version": bad_ver,
                    "session_id": "s",
                    "version": "0",
                    "project": "/p"
                })
                .to_string()
            }
            2 => {
                // Missing required string on hello.
                let drop_key = *rng.pick(&["proto", "session_id", "version", "project"]);
                let mut m = Map::new();
                m.insert("type".into(), json!("hello"));
                m.insert("proto".into(), json!(stdio::PROTO));
                m.insert("protocol_version".into(), json!(stdio::PROTO_VERSION));
                m.insert("session_id".into(), json!("s"));
                m.insert("version".into(), json!("0"));
                m.insert("project".into(), json!("/p"));
                m.remove(drop_key);
                Value::Object(m).to_string()
            }
            3 => {
                // Bad command (missing field or wrong type).
                match rng.usize(5) {
                    0 => json!({"cmd": "user"}).to_string(),
                    1 => json!({"cmd": "user", "text": 42}).to_string(),
                    2 => json!({"cmd": "approve", "approval_id": "a", "approved": "yes"}).to_string(),
                    3 => json!({"cmd": "rewind", "turn": -1}).to_string(),
                    _ => json!({"cmd": format!("bogus_{case}")}).to_string(),
                }
            }
            4 => {
                // Bad forked (missing/wrong message_index or parent_id).
                match rng.usize(4) {
                    0 => json!({"type": "forked", "session_id": "s2", "parent_id": "s1"}).to_string(),
                    1 => json!({"type": "forked", "session_id": "s2", "parent_id": "s1", "message_index": "3"}).to_string(),
                    2 => json!({"type": "forked", "session_id": "s2", "parent_id": "s1", "message_index": -1}).to_string(),
                    _ => json!({"type": "forked", "session_id": "s2", "message_index": 1}).to_string(),
                }
            }
            5 => {
                // Bad transcript (messages not array or entry missing role/content).
                match rng.usize(4) {
                    0 => json!({"type": "transcript", "session_id": "s1"}).to_string(),
                    1 => json!({"type": "transcript", "session_id": "s1", "messages": "oops"}).to_string(),
                    2 => json!({"type": "transcript", "session_id": "s1", "messages": [{"role": "user"}]}).to_string(),
                    _ => json!({"type": "transcript", "session_id": "s1", "messages": [{"role": 1, "content": "x"}]}).to_string(),
                }
            }
            6 => {
                // Bad protocol_error / approval_mode.
                match rng.usize(3) {
                    0 => json!({"type": "protocol_error"}).to_string(),
                    1 => json!({"type": "protocol_error", "message": 99}).to_string(),
                    _ => json!({"type": "approval_mode", "mode": true}).to_string(),
                }
            }
            7 => {
                // Event missing session_id.
                json!({"type": "done", "stop_reason": "stop"}).to_string()
            }
            8 => {
                // Event with unknown type or missing fields.
                match rng.usize(3) {
                    0 => json!({"session_id": "s1", "type": format!("nope_{case}")}).to_string(),
                    1 => json!({"session_id": "s1", "type": "done"}).to_string(),
                    _ => json!({"session_id": "s1", "type": "approval_request", "approval_id": "a"}).to_string(),
                }
            }
            9 => (*rng.pick(RAW_GARBAGE)).to_string(),
            10 => {
                // Truncated valid JSON.
                let src = rng.pick(&valid_lines);
                let mut cut = rng.range(1, src.len().saturating_sub(1).max(1));
                while cut > 0 && !src.is_char_boundary(cut) {
                    cut -= 1;
                }
                src[..cut].to_string()
            }
            _ => {
                // Random UTF-8 / control / punctuation garbage (non-JSON).
                let mut g = String::from("{");
                for _ in 0..rng.range(1, 16) {
                    g.push_str(rng.pick(ADVERSARIAL_FRAGMENTS));
                }
                g
            }
        };
        assert!(
            stdio::validate_line(&bad).is_err(),
            "case {case}: invalid stdio line unexpectedly accepted: {bad:?}"
        );
    }

    // Part B: Multi-line JSONL payloads up to 5 MiB streamed through OutputSpool.
    {
        let tmp = TempDir::new("openmax-prop-spool");
        for &(label, target_bytes) in &[
            ("empty", 0usize),
            ("small", 4 * 1024),
            ("medium", 256 * 1024),
            ("five_mib", 5 * 1024 * 1024),
        ] {
            let spool_path = tmp.path().join(format!("{label}.spool"));
            let mut spool = OutputSpool::create(spool_path.clone()).expect("create OutputSpool");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&spool_path)
                    .expect("stat spool")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode, 0o600,
                    "OutputSpool {label} permissions expected 0600, got {mode:#o}"
                );
            }

            let mut expected = Vec::with_capacity(target_bytes + 4096);
            let mut seq = 0usize;
            while expected.len() < target_bytes {
                let chunk_pad = "x".repeat(rng.range(200, 4096));
                let line = format!(
                    "{{\"seq\":{seq},\"tag\":\"漢字🦀\",\"data\":\"{chunk_pad}\"}}\n"
                );
                spool.write_fmt(format_args!("{line}"));
                expected.extend_from_slice(line.as_bytes());
                seq += 1;
            }

            let mut out = Vec::with_capacity(expected.len());
            spool.flush_to(&mut out).expect("flush OutputSpool");
            assert_eq!(
                out.len(),
                expected.len(),
                "OutputSpool {label} byte count mismatch"
            );
            assert!(
                out == expected,
                "OutputSpool {label} corrupted payload bytes"
            );

            drop(spool);
            assert!(
                !spool_path.exists(),
                "OutputSpool {label} did not remove temp file on drop"
            );
        }
    }

    // Part C: gate::manifest round-trip + bundled done-gate.sh cap <= 495 bytes preserving head+tail.
    for case in 0..40usize {
        let cmd = format!(
            "check_{case} --flag \"v\\\"{}\" && echo '{}' | head -n 5",
            rng.usize(999),
            rng.pick(&["ok", "漢字", "a\\b", "line1\nline2", "$HOME"])
        );
        let m = gate::manifest(&cmd);
        assert_eq!(
            gate::check_of(&m).as_deref(),
            Some(cmd.as_str()),
            "gate::manifest round-trip failed for {cmd:?}"
        );
        assert!(
            toml::from_str::<toml::Value>(&m).is_ok(),
            "gate::manifest emitted invalid TOML for {cmd:?}:\n{m}"
        );
    }

    #[cfg(unix)]
    {
        use std::process::{Command, Stdio};

        let tmp = TempDir::new("openmax-prop-gate");
        let script_path = tmp.path().join("done-gate.sh");
        std::fs::write(&script_path, gate::SCRIPT).unwrap();

        let cases = [
            ("long_stdout_600", 20usize, false, 1i32),
            ("long_stdout_4k", 200usize, false, 2i32),
            ("long_mixed_32k", 1200usize, true, 7i32),
        ];
        for (name, mid_lines, emit_stderr, exit_code) in cases {
            let head_tag = format!("HEAD_{name}_START");
            let tail_tag = format!("TAIL_{name}_END");
            let fail_sh = tmp.path().join(format!("{name}.sh"));
            let body = if emit_stderr {
                format!(
                    "printf '{head_tag}\\n'\n\
                     printf 'STDERR_FIRST_LINE\\n' >&2\n\
                     i=0; while [ $i -lt {mid_lines} ]; do printf 'mid_row_%04d_payload_padding_xx\\n' \"$i\"; i=$((i+1)); done\n\
                     printf '{tail_tag}\\n' >&2\n\
                     exit {exit_code}\n"
                )
            } else {
                format!(
                    "printf '{head_tag}\\n'\n\
                     i=0; while [ $i -lt {mid_lines} ]; do printf 'mid_row_%04d_payload_padding_xx\\n' \"$i\"; i=$((i+1)); done\n\
                     printf '{tail_tag}\\n'\n\
                     exit {exit_code}\n"
                )
            };
            std::fs::write(&fail_sh, body).unwrap();

            let check_cmd = format!("sh {}", fail_sh.file_name().unwrap().to_str().unwrap());
            let m = gate::manifest(&check_cmd);
            assert_eq!(gate::check_of(&m).as_deref(), Some(check_cmd.as_str()));

            let out = Command::new("sh")
                .arg(&script_path)
                .arg(&check_cmd)
                .current_dir(tmp.path())
                .stdin(Stdio::null())
                .output()
                .expect("run done-gate.sh");
            assert!(
                !out.status.success(),
                "done-gate.sh {name} unexpectedly succeeded"
            );
            assert!(
                out.stdout.len() <= 495,
                "done-gate.sh {name} exceeded 495-byte cap: got {} bytes",
                out.stdout.len()
            );
            let msg = String::from_utf8_lossy(&out.stdout);
            assert!(
                msg.contains(&head_tag) && msg.contains("\n...\n") && msg.contains(&tail_tag),
                "done-gate.sh {name} did not preserve head+tail: {msg:?}"
            );
        }
    }
}
