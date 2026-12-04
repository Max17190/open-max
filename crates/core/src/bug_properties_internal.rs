//! White-box deterministic property-based tests for internal Open Max state
//! machines and parsers. Loaded only under `#[cfg(test)]` (0 production lines).
#![cfg(test)]

use crate::compaction::{
    eoq_threshold, epoch_tail, pinned_head, take_note_bytes, tier1_end, WorkspaceProjection,
    MAX_MILESTONE_BYTES, MILESTONE_PREFIX,
};
use crate::config::ReasoningEffort;
use crate::notes::{cmd_head, is_masked_verify_cmd, is_pure_file_write_cmd, ClosingCheck};
use crate::providers::{
    redact, ActiveEndpoint, CompatFlags, CutState, WireApi, THOUGHT_LOOP_EVICT_TOKENS,
    THOUGHT_MAX_ASK,
};
use crate::text::{ceil_char_boundary, floor_char_boundary};
use crate::tools::{distill_process_text, resolve, slice_head_tail};
use crate::types::{ChatMessage, ToolCall, ToolCallFunction};

#[derive(Clone, Debug)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn gen_range(&mut self, lo: usize, hi: usize) -> usize {
        lo + (self.next_u64() as usize % (hi - lo))
    }
    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn gen_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.gen_range(0, items.len())]
    }
    fn gen_unicode(&mut self, max_chars: usize) -> String {
        const ALPHA: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '\0', '\x1b', '\u{0085}', '\u{2028}',
            '\u{2029}', '/', '\\', '.', '"', '\'', '|', '&', ';', '>', '<', '$', '=', '(',
            ')', '{', '}', '#', 'é', 'Ω', 'Ж', '中', '…', '\u{0301}', '\u{200D}', '🦀', '🧪',
        ];
        let len = self.gen_range(0, max_chars + 1);
        (0..len).map(|_| *self.choose(ALPHA)).collect()
    }
}

fn shrink_str(s: &str, fails: impl Fn(&str) -> bool) -> String {
    let mut best = s.to_string();
    loop {
        let chars: Vec<char> = best.chars().collect();
        if chars.is_empty() {
            return best;
        }
        let mut improved = false;
        for i in 0..chars.len() {
            let cand: String = chars
                .iter()
                .enumerate()
                .filter_map(|(k, &c)| (k != i).then_some(c))
                .collect();
            if fails(&cand) {
                best = cand;
                improved = true;
                break;
            }
        }
        if !improved {
            return best;
        }
    }
}

fn test_endpoint(
    context_tokens: usize,
    max_tokens: usize,
    reply_reserve: usize,
    reply_room: usize,
    reply_ceiling: usize,
    effort: Option<ReasoningEffort>,
) -> ActiveEndpoint {
    ActiveEndpoint {
        wire_api: WireApi::ChatCompletions,
        chatgpt: None,
        provider: None,
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: None,
        headers: Vec::new(),
        model: "test-model".into(),
        context_tokens,
        max_tokens,
        reply_reserve,
        reply_room,
        reply_ceiling,
        reports_cuts: true,
        compaction_tokens: context_tokens * 4 / 5,
        temperature: None,
        reasoning_effort: effort,
        compat: CompatFlags::default(),
        idle_timeout_secs: None,
        key_hint: None,
        image_input: false,
        prices: None,
    }
}

// ---------------------------------------------------------------------------
// 1. Path & Symlink Confinement (`tools::resolve`)
// ---------------------------------------------------------------------------

#[test]
fn prop_resolve_never_escapes_project_root() {
    let base = std::env::temp_dir().join(format!("omx-prop-resolve-{}", uuid::Uuid::new_v4()));
    let root = base.join("root");
    let outside = base.join("outside");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(root.join("file.txt"), "ok").unwrap();
    std::fs::write(outside.join("secret.txt"), "no").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.join("secret.txt"), root.join("esc_file")).unwrap();
        symlink(outside.join("dangling.txt"), root.join("esc_dangling")).unwrap();
        symlink(&outside, root.join("esc_dir")).unwrap();
        symlink(root.join("a/b"), root.join("in_dir")).unwrap();
        symlink(root.join("loop2"), root.join("loop1")).unwrap();
        symlink(root.join("loop1"), root.join("loop2")).unwrap();
    }

    let root_canon = root.canonicalize().unwrap();
    let mut rng = Rng::new(0xA11C_E001);
    let parts = [
        ".", "..", "a", "b", "file.txt", "new.txt", "esc_file", "esc_dangling", "esc_dir",
        "in_dir", "loop1", "outside", "secret.txt", "🦀", " spaced ", "",
    ];

    for _ in 0..500 {
        let depth = rng.gen_range(0, 7);
        let mut rel = String::new();
        if rng.gen_bool() && rng.gen_range(0, 6) == 0 {
            rel.push('/');
        }
        for k in 0..depth {
            if k > 0 {
                rel.push('/');
            }
            rel.push_str(rng.choose(&parts));
        }
        if rng.gen_bool() && rng.gen_range(0, 4) == 0 {
            rel.push('/');
        }
        if rng.gen_bool() && rng.gen_range(0, 5) == 0 {
            rel.push_str("/.");
        }
        let trimmed = rel.trim();
        let demands_dir = trimmed.ends_with('/') || trimmed.ends_with("/.");
        if let Ok(canon) = resolve(&root, &rel) {
            assert!(
                canon.starts_with(&root_canon),
                "resolve({rel:?}) escaped root: {canon:?} not under {root_canon:?}"
            );
            if demands_dir {
                assert!(
                    canon.is_dir(),
                    "resolve({rel:?}) accepted trailing-dir path for non-dir: {canon:?}"
                );
            }
        }
    }

    // Explicit symlink loop & escaping checks must always Err.
    #[cfg(unix)]
    for bad in ["esc_file", "esc_dangling", "esc_dir/x", "loop1", "file.txt/", "file.txt/."] {
        assert!(resolve(&root, bad).is_err(), "expected Err for {bad:?}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 2. UTF-8 Char-Boundary Truncation & Distillation Invariants
// ---------------------------------------------------------------------------

#[test]
fn prop_char_boundaries_and_distillation_invariants() {
    let mut rng = Rng::new(0xA11C_E002);

    // 1,000 random UTF-8 strings: floor/ceil boundaries + take_note_bytes + slice_head_tail.
    for _ in 0..1_000 {
        let s = rng.gen_unicode(128);
        let at = rng.gen_range(0, s.len() + 10);

        let fl = floor_char_boundary(&s, at);
        assert!(fl <= at.min(s.len()) && s.is_char_boundary(fl));
        if fl < s.len() {
            let next_len = s[fl..].chars().next().unwrap().len_utf8();
            assert!(fl + next_len > at.min(s.len()), "floor not tight: fl={fl}, at={at}");
        }

        let cl = ceil_char_boundary(&s, at);
        assert!(cl >= at.min(s.len()) && cl <= s.len() && s.is_char_boundary(cl));
        if cl > at.min(s.len()) {
            let prev_len = s[..cl].chars().next_back().unwrap().len_utf8();
            assert!(cl - prev_len < at.min(s.len()), "ceil not tight: cl={cl}, at={at}");
        }

        let note = take_note_bytes(&s, at);
        assert!(note.len() <= at && s.starts_with(note));

        let share = rng.gen_range(0, 600);
        let (sliced, _) = slice_head_tail(&s, share, rng.gen_bool());
        if s.len() <= share {
            assert_eq!(sliced, s);
        } else if share < 256 {
            assert!(sliced.len() <= share, "small share overflow: {} > {share}", sliced.len());
        } else {
            // Head + sep + omission marker + tail stays bounded by share (+1 for sep newline).
            assert!(
                sliced.len() <= share + 16,
                "slice_head_tail overflow: {} > {share}+16",
                sliced.len()
            );
        }
    }

    // Distillation: 200 generated test/compiler logs (passing & failing).
    let boilerplate_lines = [
        "   Compiling open-max-core v0.1.0 (/tmp/p)\n",
        "test tests::case_ok ... ok\n",
        "ok  \tgithub.com/org/pkg\t0.012s\n",
        "npm http fetch GET 200 https://registry.npmjs.org/foo\n",
    ];
    let error_lines = [
        "error[E0308]: mismatched types\n",
        "FAIL: TestCriticalInvariant (0.01s)\n",
        "thread 'main' panicked at 'boom 🦀'\n",
    ];
    for _ in 0..200 {
        let exit_ok = rng.gen_bool();
        let mut text = String::new();
        let n = rng.gen_range(0, 60);
        let mut injected_errors = Vec::new();
        for k in 0..n {
            if rng.gen_range(0, 6) == 0 {
                let e = format!("ERR_{k}: {}", rng.choose(&error_lines));
                injected_errors.push(e.clone());
                text.push_str(&e);
            } else {
                text.push_str(rng.choose(&boilerplate_lines));
            }
        }
        let out = distill_process_text(&text, exit_ok);
        assert!(out.len() <= text.len(), "distiller grew output: {} > {}", out.len(), text.len());
        // Error lines must NEVER be dropped by the distiller!
        for e in &injected_errors {
            assert!(out.contains(e.as_str()), "distiller dropped error line: {e:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// 3. CutState Escalation, Snap-Back, Thought-Loop Eviction & step_down
// ---------------------------------------------------------------------------

#[test]
fn prop_cut_state_escalation_eviction_and_step_down_invariants() {
    let mut rng = Rng::new(0xA11C_E003);
    let efforts = [
        None,
        Some(ReasoningEffort::Low),
        Some(ReasoningEffort::Medium),
        Some(ReasoningEffort::High),
    ];

    for _ in 0..400 {
        let ctx: usize = *rng.choose(&[16_384, 32_768, 128_000, 200_000, 1_000_000]);
        let max_tok: usize = *rng.choose(&[2_048, 4_096, 8_192, 16_384]);
        let ceiling: usize = (*rng.choose(&[max_tok, 16_384, 32_768, 65_536, 131_072])).max(max_tok);
        let reserve = max_tok.min(4_096);
        let room = ceiling.min(max_tok.saturating_mul(4));
        let mut ep = test_endpoint(ctx, max_tok, reserve, room, ceiling, *rng.choose(&efforts));
        let mut cs = CutState::default();

        for _ in 0..25 {
            let prompt = rng.gen_range(0, ctx.saturating_add(4_096));
            match rng.gen_range(0, 6) {
                0 => {
                    let before = cs.total_cuts;
                    cs.on_cut();
                    cs.cuts += 1;
                    assert_eq!(cs.total_cuts, before + 1);
                }
                1 => {
                    let pure_thought = rng.gen_bool();
                    let lim = rng.gen_range(0, ceiling.saturating_add(8_192));
                    let evicted = cs.note_thought_cut(pure_thought, lim, ep.reply_ceiling);
                    if !pure_thought {
                        assert!(!evicted);
                        assert_eq!((cs.thought_cuts, cs.thought_tokens, cs.thought_evictions), (0, 0, 0));
                    } else {
                        let expect = cs.thought_cuts >= 2
                            && cs.thought_tokens >= ep.reply_ceiling.clamp(1, THOUGHT_LOOP_EVICT_TOKENS);
                        assert_eq!(evicted, expect);
                    }
                }
                2 => {
                    let capped = rng.gen_bool();
                    let thought = rng.gen_bool();
                    let no_room = rng.gen_bool();
                    let kept_thought = rng.gen_bool();
                    let up = cs.advance(&ep, prompt, capped, thought, no_room, kept_thought);
                    if let Some(r) = up {
                        assert_eq!(cs.raise, r);
                        if thought && ep.keeps_base_ask() {
                            let ask = ep.raised_limit(prompt, r);
                            let cap = ep
                                .max_tokens
                                .saturating_mul(8)
                                .min(THOUGHT_MAX_ASK)
                                .min(ep.reply_ceiling);
                            assert!(
                                ask <= cap.max(ep.reply_reserve),
                                "thought raise {r} exceeded thought cap: {ask} > {cap}"
                            );
                        }
                    }
                }
                3 => {
                    let prev_base = cs.base_raise;
                    let no_room = rng.gen_bool();
                    cs.on_uncut(no_room);
                    if no_room {
                        assert_eq!((cs.base_raise, cs.raise), (0, 0));
                    } else {
                        assert!(cs.base_raise >= prev_base);
                        assert_eq!(cs.raise, cs.base_raise);
                    }
                    assert_eq!(cs.cuts, 0);
                }
                4 => {
                    cs.on_refused();
                    assert_eq!((cs.raise, cs.base_raise), (0, 0));
                }
                _ => {
                    let old_raise = cs.raise;
                    let limit = ep.raised_limit(prompt, old_raise);
                    let accepted = rng.gen_range(0, limit.saturating_add(1024));
                    if let Some(lower) = cs.step_down(&mut ep, prompt, limit, accepted) {
                        assert!(old_raise > 1, "step_down succeeded from raise={old_raise}");
                        assert_eq!(cs.raise, old_raise - 1);
                        assert!(cs.base_raise <= cs.raise);
                        assert!(lower < limit);
                        assert!(lower > accepted.max(ep.reply_limit(prompt)));
                        assert!(ep.reply_ceiling <= lower);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. EOQ Threshold, Milestone 6,144 B Cap, & Epoch Tail Tool-Pairing
// ---------------------------------------------------------------------------

#[test]
fn prop_eoq_milestone_cap_and_epoch_tail_invariants() {
    let mut rng = Rng::new(0xA11C_E004);

    // 4A. eoq_threshold: NaN/Inf/0/huge safety, hard caps, and monotonicity in cache_ratio & read_tokens.
    let weird_f64 = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -100.0, 0.0, 1.0, 4.0, 10.0, 1e12];
    for _ in 0..800 {
        let r = if rng.gen_range(0, 5) == 0 { *rng.choose(&weird_f64) } else { 1.0 + rng.gen_f64() * 20.0 };
        let re = if rng.gen_range(0, 5) == 0 { *rng.choose(&weird_f64) } else { rng.gen_f64() * 50_000.0 };
        let em = if rng.gen_range(0, 5) == 0 { *rng.choose(&weird_f64) } else { rng.gen_f64() * 20_000.0 };
        let rd = if rng.gen_range(0, 5) == 0 { *rng.choose(&weird_f64) } else { rng.gen_f64() * 100_000.0 };
        let w = *rng.choose(&[0, 4_096, 32_768, 128_000, 200_000, 256_000, 1_000_000]);
        let la = if rng.gen_bool() { Some(*rng.choose(&[0, 10_000, 200_000, 272_000])) } else { None };

        let t = eoq_threshold(r, re, em, rd, w, la);
        assert!(t <= w.saturating_mul(85) / 100, "eoq {t} exceeded 85% of window {w}");
        if let Some(l) = la.filter(|&l| l > 12_000) {
            assert!(t <= l - 12_000, "eoq {t} exceeded long_above headroom {l}-12000");
        }
        // Monotonicity in cache ratio (for finite r in 1.0..1e6)
        if r.is_finite() && (1.0..1e6).contains(&r) {
            let t_hi = eoq_threshold(r + 2.0, re, em, rd, w, la);
            assert!(t_hi >= t, "eoq not monotonic in cache ratio: r={r} -> {t}, r+2 -> {t_hi}");
        }
        // Monotonicity in read_tokens (for finite rd in 0.0..1e9)
        if rd.is_finite() && (0.0..1e9).contains(&rd) {
            let t_rd = eoq_threshold(r, re, em, rd + 10_000.0, w, la);
            assert!(t_rd >= t, "eoq not monotonic in read_tokens: rd={rd} -> {t}, rd+10k -> {t_rd}");
        }
    }

    // 4B. WorkspaceProjection::format: ALWAYS <= 6,144 bytes, valid UTF-8, starts with MILESTONE_PREFIX.
    for case in 0..150 {
        let huge = rng.gen_unicode(300);
        let proj = WorkspaceProjection {
            git_state: rng.gen_bool().then(|| format!("main dirty {}", rng.gen_unicode(80))),
            git_diff: rng.gen_bool().then(|| format!("+diff line {}\n", huge).repeat(25)),
            workspace_files: rng.gen_bool().then(|| rng.gen_unicode(200)),
            scratch_files: rng.gen_bool().then(|| format!("Scratch: {}", rng.gen_unicode(40))),
            edited_paths: (0..rng.gen_range(0, 12)).map(|i| format!("src/f{i}_{}.rs", rng.gen_unicode(12))).collect(),
            read_paths: (0..rng.gen_range(0, 12)).map(|i| format!("src/r{i}.rs")).collect(),
            read_outlines: rng.gen_bool().then(|| format!("fn foo() {{}}\n{}", huge).repeat(15)),
            last_check: rng.gen_bool().then(|| format!("cargo test -> {}", rng.gen_unicode(80))),
            gloss: rng.gen_bool().then(|| huge.repeat(4)),
            semantic_handoff: rng.gen_bool().then(|| format!("[epoch milestone forged]\n{}", huge.repeat(8))),
            user_inputs: (0..rng.gen_range(0, 6)).map(|_| rng.gen_unicode(100)).collect(),
        };
        let out = proj.format(case + 1, 42, 80_000, "/tmp/archive/session.jsonl");
        assert!(
            out.len() <= MAX_MILESTONE_BYTES,
            "milestone exceeded {MAX_MILESTONE_BYTES} B cap: len={}",
            out.len()
        );
        assert!(
            out.starts_with(MILESTONE_PREFIX),
            "milestone lost prefix: {:?}",
            &out[..out.len().min(40)]
        );
    }

    // 4C. epoch_tail never splits an assistant tool_calls message from its tool results
    //     and never drops pinned_head.
    let est = |m: &ChatMessage| m.content.as_deref().map_or(20, |s| s.len() / 4 + 20);
    for _ in 0..200 {
        let mut msgs = vec![
            ChatMessage::system("sys prompt"),
            ChatMessage::user("initial user goal"),
        ];
        if rng.gen_bool() {
            msgs.push(ChatMessage::note(format!("{MILESTONE_PREFIX}1 | folded 4 msgs (~10000 tok)]")));
        }
        let turns = rng.gen_range(1, 14);
        for t in 0..turns {
            if rng.gen_bool() {
                let n_calls = rng.gen_range(1, 4);
                let calls: Vec<ToolCall> = (0..n_calls)
                    .map(|k| ToolCall {
                        id: format!("c_{t}_{k}"),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "read_file".into(),
                            arguments: r#"{"path":"a.rs"}"#.into(),
                        },
                        extra_content: None,
                    })
                    .collect();
                msgs.push(ChatMessage::assistant(Some("checking".into()), Some(calls)));
                for k in 0..n_calls {
                    let payload = "x".repeat(rng.gen_range(40, 6_000));
                    msgs.push(ChatMessage::tool(format!("c_{t}_{k}"), payload));
                }
            } else {
                msgs.push(ChatMessage::user(format!("followup {t}")));
                msgs.push(ChatMessage::assistant(Some("x".repeat(rng.gen_range(40, 4_000))), None));
            }
        }
        let head = pinned_head(&msgs).min(msgs.len());
        let t1 = tier1_end(&msgs, head);
        let tail = epoch_tail(&msgs, t1, 1.0, &est);
        assert!(head >= 2, "pinned head must keep system + initial user message");
        assert!(t1 >= head && tail >= t1 && tail <= msgs.len());
        // Tail must NEVER start on an orphaned `tool` result message!
        if tail < msgs.len() {
            assert_ne!(
                msgs[tail].role, "tool",
                "epoch_tail split assistant tool_calls from tool_result at idx={tail}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 5. ClosingCheck, cmd_head, is_pure_file_write_cmd, is_masked_verify_cmd, cmd_streak
// ---------------------------------------------------------------------------

#[test]
fn prop_shell_classifiers_and_closing_check_invariants() {
    let mut rng = Rng::new(0xA11C_E005);

    // 5A. Fuzz 1,000 arbitrary Unicode/shell strings: never panic!
    for _ in 0..1_000 {
        let s = rng.gen_unicode(96);
        let _ = cmd_head(&s);
        let _ = is_pure_file_write_cmd(&s);
        let _ = is_masked_verify_cmd(&s);
    }

    // 5B. cmd_head strips arbitrary env assignments, env/command/builtin wrappers, and absolute paths.
    let bins = ["cargo", "pytest", "npm", "go", "git", "rustc", "make"];
    let wrappers = ["env", "command", "builtin"];
    for _ in 0..300 {
        let mut prefix = String::new();
        for k in 0..rng.gen_range(0, 4) {
            if rng.gen_bool() {
                prefix.push_str(&format!("VAR_{k}=val{k} "));
            } else {
                prefix.push_str(rng.choose(&wrappers));
                prefix.push(' ');
            }
        }
        let bin = *rng.choose(&bins);
        let path_prefix = if rng.gen_bool() { "/usr/local/bin/" } else { "" };
        let full = format!("{prefix}{path_prefix}{bin} --flag arg");
        let (head, arg1) = cmd_head(&full);
        assert_eq!(head, bin, "cmd_head({full:?}) returned {head:?}");
        assert_eq!(arg1, Some("--flag"));
    }

    // 5C. Masking vs unmasked verification commands across 200 generated test commands.
    let verifiers = [
        "cargo test",
        "pytest -q",
        "npm test",
        "go test ./...",
        "./run_checks.sh",
    ];
    for _ in 0..200 {
        let v = *rng.choose(&verifiers);
        // Plain verifier is NOT masked.
        assert!(!is_masked_verify_cmd(v), "plain verifier flagged as masked: {v:?}");

        // Masked variants MUST be caught.
        let masked_cases = [
            format!("{v} || true"),
            format!("{v} || :"),
            format!("{v} || exit 0"),
            format!("{v} | tail -n 20"),
            format!("{v} | head -n 5"),
            format!("{v}; echo done"),
            format!("{v} &"),
            format!("{v} 2>/dev/null | grep ok"),
        ];
        for m in &masked_cases {
            if !is_masked_verify_cmd(m) {
                let shrunk = shrink_str(m, |c| !is_masked_verify_cmd(c));
                panic!("masked verify command missed: {m:?} (shrunk={shrunk:?})");
            }
        }

        // Properly propagated exit status variants MUST NOT be flagged as masked.
        let unmasked_cases = [
            format!("set -o pipefail; {v} | tail -n 20"),
            format!("set -e; {v}; echo done"),
            format!("{v}; rc=$?; echo $rc; exit $rc"),
        ];
        for u in &unmasked_cases {
            assert!(!is_masked_verify_cmd(u), "unmasked verify falsely flagged: {u:?}");
        }
    }

    // 5D. Pure file-write commands vs real build/test verifiers.
    for pure in [
        "echo hi > a.txt",
        "mkdir -p src && cp a.txt b.txt && chmod +x b.txt",
        "git status && cat a.txt | wc -l",
        "FOO=1 sed -i 's/a/b/' x.txt",
    ] {
        assert!(is_pure_file_write_cmd(pure), "expected pure file-write: {pure:?}");
    }
    for non_pure in ["cargo test", "pytest", "npm run build", "echo hi && cargo check"] {
        assert!(!is_pure_file_write_cmd(non_pure), "verifier misclassified as pure write: {non_pure:?}");
    }

    // 5E. ClosingCheck cmd_streak increments on stepping bash commands and resets on different head.
    let dir = std::env::temp_dir().join(format!("omx-prop-closing-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cc = ClosingCheck::new(&dir);
    let make_bash = |cmd: &str| {
        vec![ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "bash".into(),
                arguments: serde_json::json!({ "command": cmd }).to_string(),
            },
            extra_content: None,
        }]
    };
    for step in 1u8..=5 {
        cc.observe_round(&make_bash(&format!("python3 step_{step}.py")));
        let streak = cc.st.cmd_streak.as_ref().map(|(_, _, n)| *n);
        assert_eq!(streak, Some(step), "stepping streak mismatch at step {step}");
    }
    // Switching command head resets streak to 1.
    cc.observe_round(&make_bash("cargo check"));
    assert_eq!(cc.st.cmd_streak.as_ref().map(|(h, _, n)| (h.as_str(), *n)), Some(("cargo", 1)));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 6. Secret Redaction Invariants (`providers::redact`)
// ---------------------------------------------------------------------------

#[test]
fn prop_redact_eliminates_all_long_secrets_and_is_idempotent() {
    let mut rng = Rng::new(0xA11C_E006);
    const SECRET_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-+=/.";

    for _ in 0..400 {
        let n_secrets = rng.gen_range(1, 6);
        let mut found = Vec::with_capacity(n_secrets);
        let mut text = String::from("prefix ");
        for i in 0..n_secrets {
            let len = rng.gen_range(6, 36);
            let mut val: String = (0..len).map(|_| *rng.choose(SECRET_CHARS) as char).collect();
            if rng.gen_range(0, 4) == 0 {
                // Multi-line secret
                let part2: String = (0..16).map(|_| *rng.choose(SECRET_CHARS) as char).collect();
                val.push('\n');
                val.push_str(&part2);
            }
            let label = format!("KEY_{i}\n\x1b[31m");
            text.push_str(&val);
            text.push_str(" mid ");
            found.push((label, val));
        }

        let redacted = redact(&text, &found);
        // Every secret line with trimmed length >= 12 must be completely gone!
        for (_, val) in &found {
            for line in val.split(['\n', '\r']) {
                let trimmed = line.trim();
                if trimmed.len() >= 12 {
                    assert!(
                        !redacted.contains(trimmed),
                        "secret line {trimmed:?} survived redaction in {redacted:?}"
                    );
                }
            }
        }
        // Labels interpolated into `[redacted ...]` must not inject raw ESC or newlines from labels.
        assert!(!redacted.contains("\x1b[31m"), "raw ANSI label survived redaction");
        // Idempotence: redacting an already-redacted string is a no-op.
        let again = redact(&redacted, &found);
        assert_eq!(again.as_ref(), redacted.as_ref(), "redact is not idempotent");
    }
}
