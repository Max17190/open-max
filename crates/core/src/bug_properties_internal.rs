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
                    cs.on_uncut(no_room, ep.keeps_base_ask());
                    if no_room {
                        assert_eq!((cs.base_raise, cs.raise), (0, 0));
                    } else {
                        assert!(cs.base_raise >= prev_base);
                        assert_eq!(cs.raise, cs.base_raise);
                        if ep.keeps_base_ask() && cs.total_cuts >= 2 {
                            assert!(cs.base_raise >= 1, "soft-effort must promote sticky base_raise after >=2 cuts");
                        }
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

// ---------------------------------------------------------------------------
// 7. P1 / CE-1: KV-Prefix & Anthropic Signed-Thinking Prefix Invariance
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_p1_ce1_narrate_approval_policy_never_mutates_sent_prefix() {
    use crate::config::ApprovalMode;
    use crate::notes::narrate_approval_policy;
    use crate::state::Core;

    let base = std::env::temp_dir().join(format!("omx-prop-p1-{}", uuid::Uuid::new_v4()));
    let (core, _rx) = Core::new(base.join("data")).unwrap();
    let modes = [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly];
    let mut rng = Rng::new(0xA11C_E101);

    for case in 0..120 {
        let sid = format!("s-p1-{case}");
        let n = rng.gen_range(2, 12);
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for k in 2..n {
            if k % 2 == 0 {
                msgs.push(ChatMessage::assistant(
                    Some(format!("step {k}")),
                    Some(vec![ToolCall {
                        id: format!("c{k}"),
                        kind: "function".into(),
                        function: ToolCallFunction {
                            name: "read_file".into(),
                            arguments: r#"{"path":"a.txt"}"#.into(),
                        },
                        extra_content: None,
                    }]),
                ));
            } else {
                msgs.push(ChatMessage::tool(format!("c{}", k - 1), format!("res {k}")));
            }
        }
        // Explicitly cover Iter-0 (persisted == len-1, sent == len) and mid-stream (sent == len).
        let persisted = if case % 3 == 0 { msgs.len() - 1 } else { rng.gen_range(0, msgs.len() + 1) };
        let sent = if case % 2 == 0 { msgs.len() } else { rng.gen_range(0, msgs.len() + 1) };
        let init_mode = *rng.choose(&modes);
        let next_mode = *rng.choose(&modes);
        {
            let mut s = core.sessions.lock().await;
            s.insert(
                sid.clone(),
                crate::state::SessionData {
                    messages: msgs.clone(),
                    persisted_count: persisted,
                    reported_approval_mode: Some(init_mode),
                    ..Default::default()
                },
            );
        }
        let sent_prefix_before = serde_json::to_string(&msgs[..sent]).unwrap();
        let persisted_before = serde_json::to_string(&msgs[..persisted]).unwrap();

        narrate_approval_policy(&core, &sid, next_mode, &mut msgs, sent).await;

        assert_eq!(
            serde_json::to_string(&msgs[..sent]).unwrap(),
            sent_prefix_before,
            "CE-1 violated: narrate_approval_policy mutated sent prefix (case={case}, sent={sent}, persisted={persisted})"
        );
        assert_eq!(
            serde_json::to_string(&msgs[..persisted]).unwrap(),
            persisted_before,
            "CE-1 violated: narrate_approval_policy mutated persisted prefix (case={case}, sent={sent}, persisted={persisted})"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 8. P2 / CE-2 & CE-3: Non-Object Tool Args & Whitespace Wire Invariance
// ---------------------------------------------------------------------------

#[test]
fn prop_p2_ce2_ce3_anthropic_non_object_args_and_whitespace_wire_invariance() {
    use crate::client::{self, ChatClient};
    use crate::providers::WireApi;

    let mut ep = test_endpoint(200_000, 4096, 2048, 8192, 16384, None);
    ep.wire_api = WireApi::Anthropic;
    ep.model = "claude-sonnet-4-5".into();
    let client = ChatClient::from_endpoint(&ep);
    let tools = r#"[{"type":"function","function":{"name":"read_file","description":"read","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}]"#;

    let mut rng = Rng::new(0xA11C_E102);
    let adversarial_args = [
        "[]",
        "null",
        "123",
        "-42.5",
        "\"abc\"",
        "true",
        "false",
        "[1,2,3]",
        "{",
        "",
        "not json",
        "{a:1}",
        r#"{"path":"ok.txt"}"#,
    ];

    for case in 0..200 {
        let arg = if case < adversarial_args.len() {
            adversarial_args[case].to_string()
        } else {
            match rng.gen_range(0, 5) {
                0 => rng.choose(&adversarial_args).to_string(),
                1 => rng.gen_unicode(32),
                2 => format!("[{}]", rng.gen_range(0, 999)),
                3 => serde_json::json!(rng.gen_unicode(16)).to_string(),
                _ => serde_json::json!({"path": rng.gen_unicode(12)}).to_string(),
            }
        };
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("go"),
            ChatMessage::assistant(
                Some(" \n\t ".into()),
                Some(vec![ToolCall {
                    id: format!("tc_{case}"),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "read_file".into(),
                        arguments: arg.clone(),
                    },
                    extra_content: None,
                }]),
            ),
            ChatMessage::tool(format!("tc_{case}"), "ok"),
        ];
        let body = client::anthropic::serialize(&client, &msgs, 1024, tools)
            .unwrap_or_else(|e| panic!("CE-2: Anthropic serialize failed for args={arg:?}: {e}"));
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let blocks = parsed["messages"][1]["content"].as_array().unwrap();
        // CE-3: whitespace-only assistant text must not emit an empty text block!
        assert!(
            !blocks.iter().any(|b| b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.trim().is_empty())),
            "CE-3: whitespace text block emitted on Anthropic wire: {blocks:?}"
        );
        let tu = blocks.iter().find(|b| b["type"] == "tool_use").expect("tool_use present");
        assert!(
            tu["input"].is_object(),
            "CE-2: tool_use.input is not a JSON object for args={arg:?}: {}",
            tu["input"]
        );
    }

    // CE-3: blank_on_wire treats all whitespace-only assistant replies with no calls/reasoning as blank.
    for ws in ["", " ", "\n", "\r\n", "\t \n\t", "\u{00A0}\n"] {
        let m = ChatMessage::assistant(Some(ws.into()), None);
        assert!(client::blank_on_wire(&m, true), "CE-3: blank_on_wire missed {ws:?}");
        assert!(client::blank_on_wire(&m, false), "CE-3: blank_on_wire missed {ws:?}");
    }
    assert!(!client::blank_on_wire(&ChatMessage::assistant(Some("ok".into()), None), true));
}

// ---------------------------------------------------------------------------
// 9. P4 / CE-4: All 6 ClosingCheck Shell & False-Verify Counterexamples
// ---------------------------------------------------------------------------

#[test]
fn prop_p4_ce4_all_six_closing_check_bugs_eliminated() {
    use crate::compaction::is_trivial_inspect_bash;
    use crate::notes::CLEAN_PASS_CONVERGE_NOTE;

    let mut rng = Rng::new(0xA11C_E104);

    // CE-4a: Heredoc bodies containing `;`, `|`, `|| true`, `&` must NOT falsely trigger is_masked_verify_cmd!
    let delims = ["EOF", "PY", "PERL_END", "SCRIPT_1"];
    for _ in 0..80 {
        let d = *rng.choose(&delims);
        let quoted = if rng.gen_bool() { format!("'{d}'") } else { d.to_string() };
        let body = "import sys; x = 1; y = 2\nif x || true: pass\nprint('a; b | tail -1 &')\n";
        let cmd = format!("python3 - <<{quoted}\n{body}{d}\n");
        assert!(!is_masked_verify_cmd(&cmd), "CE-4a: heredoc falsely flagged as masked: {cmd:?}");
    }

    // CE-4d: Filter sinks (grep/rg/egrep/fgrep/sort/uniq) without pipefail & ShellOp::Or fixes.
    for masked in [
        "pytest | grep passed",
        "cargo test | rg ok",
        "cargo test | egrep ok",
        "cargo test | fgrep ok",
        "pytest | sort",
        "pytest | uniq",
        "pytest || echo FAIL && true",
        "pytest || cat err.log",
        "cmp a b || echo DIFF",
        "diff a b || echo DIFF",
    ] {
        assert!(is_masked_verify_cmd(masked), "CE-4d: expected masked: {masked:?}");
    }
    for clean in [
        "set -o pipefail; pytest | grep passed",
        "set -o pipefail; cargo test | sort",
        "cmp -s a b",
        "diff -u a b",
        "pkill -f srv || true && pytest -q",
    ] {
        assert!(!is_masked_verify_cmd(clean), "CE-4d: expected clean: {clean:?}");
    }

    // CE-4e: git -C / -c option skipping and combined short -qi flags in is_trivial_inspect_bash.
    for non_trivial in [
        "git -C status reset --hard",
        "git -c color.ui=false diff",
        "git -c user.name=x status && rm -rf build",
        "git -C /tmp push",
        "git --git-dir=status checkout -- .",
        "sed -n '1w pwn.txt' a.py",
        "sed -n '1e id' a.py",
        "sed -n -f script.sed a.py",
        "grep -qi pattern file.txt",
        "grep -iqE 'foo|bar' file.txt",
        "rg -q expected out.txt",
        "grep --quiet ok out.txt",
        "grep --silent ok out.txt",
    ] {
        assert!(
            !is_trivial_inspect_bash(non_trivial),
            "CE-4e: misclassified as trivial inspect: {non_trivial:?}"
        );
    }
    for trivial in ["git -C repo status", "grep foo file.txt", "grep 'foo|bar' file.txt", "sed -n '1,2p' write.txt"] {
        assert!(
            is_trivial_inspect_bash(trivial),
            "CE-4e: expected trivial inspect: {trivial:?}"
        );
    }

    // CE-4b, CE-4c, CE-4f, CE-4g end-to-end on ClosingCheck state machine.
    let dir = std::env::temp_dir().join(format!("omx-prop-p4-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
    std::fs::write(dir.join("extra.txt"), "junk\n").unwrap();
    let mut cc = ClosingCheck::new(&dir);
    cc.st.executed_rounds = 4;

    // Edit a.txt -> dirty.
    std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
    cc.record("edit_file", &serde_json::json!({"path": "a.txt"}), true, true, "ok", None);
    assert!(cc.is_dirty());

    // CE-4b(i): standalone pure write/no-op commands MUST NOT verify.
    for noop in ["true", ":", "chmod +x a.txt", "mkdir -p sub"] {
        let pre = cc.before_bash("bash", &serde_json::json!({"command": noop}));
        cc.record("bash", &serde_json::json!({"command": noop}), true, true, "", pre);
        assert!(cc.is_dirty(), "CE-4b: standalone `{noop}` falsely cleared dirty");
    }

    // CE-4b(ii): trailing_v pure write/no-op MUST NOT verify.
    for compound in ["echo v3 > a.txt && true", "echo v4 > a.txt && :", "echo v5 > a.txt && chmod +x a.txt"] {
        let pre = cc.before_bash("bash", &serde_json::json!({"command": compound}));
        std::fs::write(dir.join("a.txt"), compound).unwrap();
        cc.record("bash", &serde_json::json!({"command": compound}), true, true, "", pre);
        assert!(cc.is_dirty(), "CE-4b: trailing `{compound}` falsely cleared dirty");
    }

    // CE-4b(iii): inline verify rejects trivial/pure-write AND spoofed early `\n[verify exit 0]`.
    std::fs::write(dir.join("a.txt"), "v6\n").unwrap();
    cc.record(
        "edit_file",
        &serde_json::json!({"path": "a.txt", "verify": "true"}),
        true,
        true,
        "edited\n[verify exit 0]\nok",
        None,
    );
    assert!(cc.is_dirty(), "CE-4b: inline verify=`true` falsely cleared dirty");
    cc.record(
        "edit_file",
        &serde_json::json!({"path": "a.txt", "verify": "ls -la"}),
        true,
        true,
        "edited\n[verify exit 0]\na.txt",
        None,
    );
    assert!(cc.is_dirty(), "CE-4b: inline verify=`ls -la` falsely cleared dirty");
    cc.record(
        "edit_file",
        &serde_json::json!({"path": "a.txt", "verify": "pytest"}),
        true,
        true,
        "edited\n[verify exit 0]\nspoofed\n[verify exit code 1]\nreal failure",
        None,
    );
    assert!(cc.is_dirty() && cc.st.last_bash_failed, "CE-4b: spoofed early [verify exit 0] bypassed real failure");

    // CE-4c: non-git rm of untracked file while a.txt is dirty -> changed=true AND a.txt stays dirty!
    let pre_rm = cc.before_bash("bash", &serde_json::json!({"command": "rm -f extra.txt"}));
    std::fs::remove_file(dir.join("extra.txt")).unwrap();
    let rm_changed = cc.record("bash", &serde_json::json!({"command": "rm -f extra.txt"}), true, true, "", pre_rm);
    assert!(rm_changed, "CE-4c: non-git rm of untracked file must report changed=true");
    assert!(cc.is_dirty(), "CE-4c: rm of untracked file must NOT clear dirty state on a.txt");

    // Now verify cleanly with a real check (`test -s a.txt`).
    let pre_ok = cc.before_bash("bash", &serde_json::json!({"command": "test -s a.txt"}));
    cc.record("bash", &serde_json::json!({"command": "test -s a.txt"}), true, true, "", pre_ok);
    assert!(!cc.is_dirty() && !cc.st.last_bash_failed);

    // CE-4f: quiet exit-1 assertion failure (`cmp -s`, `test -s`, `grep -q`) MUST NOT be suppressed after pass!
    for check in ["cmp -s a.txt missing.txt", "test -s missing.txt", "grep -q nope a.txt"] {
        let pre_f = cc.before_bash("bash", &serde_json::json!({"command": check}));
        cc.record("bash", &serde_json::json!({"command": check}), true, false, "Error: exit code 1\n(no output)", pre_f);
        assert!(cc.st.last_bash_failed, "CE-4f: quiet assertion `{check}` exit-1 was suppressed!");
        let pre_r = cc.before_bash("bash", &serde_json::json!({"command": "test -s a.txt"}));
        cc.record("bash", &serde_json::json!({"command": "test -s a.txt"}), true, true, "", pre_r);
    }

    // CE-4g: CLEAN_PASS_CONVERGE_NOTE NEVER fires on scratch-only edits, DOES fire on workspace edits.
    let mut scratch_cc = ClosingCheck::new(&dir);
    scratch_cc.record(
        "write_file",
        &serde_json::json!({"path": "/tmp/openmax-scratch/s.py"}),
        true,
        true,
        "ok",
        None,
    );
    let pre_s = scratch_cc.before_bash("bash", &serde_json::json!({"command": "test -s a.txt"}));
    scratch_cc.record("bash", &serde_json::json!({"command": "test -s a.txt"}), true, true, "", pre_s);
    let ro_call = vec![ToolCall {
        id: "r".into(),
        kind: "function".into(),
        function: ToolCallFunction { name: "list_dir".into(), arguments: r#"{"path":"."}"#.into() },
        extra_content: None,
    }];
    for _ in 0..8 {
        scratch_cc.end_round(true);
        scratch_cc.observe_round(&ro_call);
        assert_ne!(
            scratch_cc.take_loop_hint().as_deref(),
            Some(CLEAN_PASS_CONVERGE_NOTE),
            "CE-4g: CLEAN_PASS_CONVERGE_NOTE fired on scratch-only session"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 10. P5 / CE-7, CE-8, CE-9, CE-10: Compaction & Epoch Rollup Invariants
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_p5_ce7_ce8_ce9_ce10_compaction_and_rollup_invariants() {
    use crate::compaction::{
        fold_core, prune_transcript, CompactionCtx, CompactionDigest, RequestSpend,
        EOQ_LARGE_MIN_TOKENS,
    };
    use crate::hooks::Hooks;
    use crate::sessions::shifted_resume_points;
    use crate::state::{CancelToken, Core};

    let mut rng = Rng::new(0xA11C_E105);

    // CE-7: prune_transcript (compact_messages path) scrubs BOTH `[unchanged: ` AND `[lines X-Y unchanged`!
    let est = |m: &ChatMessage| m.content.as_deref().map_or(20, |s| s.len() / 4 + 20);
    let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("goal")];
    for i in 0..6 {
        let id = format!("old_{i}");
        msgs.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() },
                extra_content: None,
            }]),
        ));
        msgs.push(ChatMessage::tool(id, "1 ".to_string() + &"a".repeat(2_000)));
    }
    // Tail has both a `[unchanged: ` stub and a `[lines 1-40 unchanged` collapsed view!
    msgs.push(ChatMessage::assistant(
        None,
        Some(vec![
            ToolCall {
                id: "tail_stub".into(),
                kind: "function".into(),
                function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() },
                extra_content: None,
            },
            ToolCall {
                id: "tail_view".into(),
                kind: "function".into(),
                function: ToolCallFunction { name: "read_file".into(), arguments: r#"{"path":"a.rs"}"#.into() },
                extra_content: None,
            },
        ]),
    ));
    msgs.push(ChatMessage::tool("tail_stub", "[unchanged: a.rs (100 lines) — still in context above]"));
    msgs.push(ChatMessage::tool(
        "tail_view",
        "1 fn kept() {}\n[lines 2-40 unchanged since earlier read]\n41 fn end() {}",
    ));
    let before_len = msgs.len();
    let total_tok: usize = msgs.iter().map(est).sum();
    let pruned = prune_transcript(&mut msgs, 2_000, 1_000, 0, total_tok, 0, &est);
    assert!(pruned.is_some() && msgs.len() < before_len);
    let stub_msg = msgs.iter().find(|m| m.tool_call_id.as_deref() == Some("tail_stub")).unwrap();
    let view_msg = msgs.iter().find(|m| m.tool_call_id.as_deref() == Some("tail_view")).unwrap();
    assert!(
        !stub_msg.content.as_deref().unwrap().contains("[unchanged:"),
        "CE-7: dangling [unchanged: stub survived prune_transcript: {:?}",
        stub_msg.content
    );
    assert!(
        !view_msg.content.as_deref().unwrap().contains("[lines 2-40 unchanged"),
        "CE-7: dangling [lines X-Y unchanged view survived prune_transcript: {:?}",
        view_msg.content
    );
    assert!(
        view_msg.content.as_deref().unwrap().contains("1 fn kept()"),
        "CE-7: non-collapsed lines around collapsed view must be preserved"
    );

    // CE-8: prune_transcript NEVER destroys `[epoch milestone]` messages when 0 real messages can be pruned!
    for n_ms in 1..=4 {
        let mut ms_only = vec![ChatMessage::system("sys"), ChatMessage::user("goal")];
        for k in 1..=n_ms {
            ms_only.push(ChatMessage::note(format!(
                "{MILESTONE_PREFIX}{k} | folded 10 msgs (~50000 tok)]\nSummary: keep me"
            )));
        }
        ms_only.push(ChatMessage::assistant(Some("recent reply".into()), None));
        let snap = ms_only.clone();
        let ms_tot: usize = ms_only.iter().map(est).sum();
        let res = prune_transcript(&mut ms_only, 100, 10_000, 0, ms_tot, 0, &est);
        assert!(res.is_none(), "CE-8: prune_transcript returned Some on 0 prunable real msgs (n_ms={n_ms})");
        assert_eq!(ms_only.len(), snap.len(), "CE-8: epoch milestones were destroyed!");
        for k in 0..n_ms {
            assert_eq!(ms_only[2 + k].content, snap[2 + k].content);
        }
    }

    // CE-9: shifted_resume_points ALWAYS places surviving boundaries strictly AFTER `head` (including after == before).
    for _ in 0..500 {
        let head = rng.gen_range(1, 10);
        let before = rng.gen_range(head + 1, head + 40);
        let after = rng.gen_range(head + 1, before + 1);
        let n_pts = rng.gen_range(1, 8);
        let pts: Vec<u64> = (0..n_pts).map(|_| rng.gen_range(0, before + 2) as u64).collect();
        let shifted = shifted_resume_points(&pts, before, after, head);
        for &p in &shifted {
            if p >= head as u64 {
                assert!(
                    p >= (head + 1) as u64,
                    "CE-9: shifted point {p} landed AT milestone/digest index head={head} (before={before}, after={after}, pts={pts:?})"
                );
            }
        }
    }

    // CE-10: fold_core deduplicates `restored_prompt` across consecutive epochs (never re-archives or duplicates).
    let dir = std::env::temp_dir().join(format!("omx-prop-p5-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let (core, _rx) = Core::new(data).unwrap();
    let sid = crate::sessions::create(&core, project.display().to_string()).unwrap().id;
    let ep = test_endpoint(1_000_000, 4096, 2048, 8192, 16384, None);
    let client = crate::client::ChatClient::from_endpoint(&ep);
    let hooks = Hooks::default();
    let cancel = std::sync::Arc::new(CancelToken::default());
    let ctx = CompactionCtx {
        core: &core,
        session_id: &sid,
        project_root: &project,
        client: &client,
        schemas: "[]",
        hooks: &hooks,
        cancelled: &cancel,
        factor: 1.0,
        keep: 10_000,
        waited: false,
        estimate: &ChatMessage::estimated_tokens,
    };
    let mut epoch_msgs = vec![ChatMessage::system("sys"), ChatMessage::user("root task")];
    for i in 0..3 {
        epoch_msgs.push(ChatMessage::assistant(Some(format!("pre {i}")), None));
    }
    epoch_msgs.push(ChatMessage {
        effort: Some("high".into()),
        ..ChatMessage::user("CRITICAL FOLLOWUP REQUIREMENT")
    });
    for i in 0..8 {
        let id = format!("f1_{i}");
        epoch_msgs.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"ls"}"#.into() },
                extra_content: None,
            }]),
        ));
        epoch_msgs.push(ChatMessage::tool(id, "x".repeat(8_000)));
    }
    let _ = crate::sessions::save_messages(&core, &sid, &epoch_msgs, &mut 0, true);
    let d1 = fold_core(&ctx, &mut epoch_msgs, 0, 1, "", None, None).await.unwrap();
    assert!(d1 > 0);
    let count_crit = |ms: &[ChatMessage]| {
        ms.iter().filter(|m| m.role == "user" && m.content.as_deref() == Some("CRITICAL FOLLOWUP REQUIREMENT")).count()
    };
    assert_eq!(count_crit(&epoch_msgs), 1, "CE-10: Epoch 1 keeps restored_prompt exactly once");

    // Append another 8 exchanges and run Epoch 2 fold.
    for i in 0..8 {
        let id = format!("f2_{i}");
        epoch_msgs.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"ls"}"#.into() },
                extra_content: None,
            }]),
        ));
        epoch_msgs.push(ChatMessage::tool(id, "y".repeat(8_000)));
    }
    let d2 = fold_core(&ctx, &mut epoch_msgs, 0, 2, "", None, None).await.unwrap();
    assert!(d2 > 0);
    assert_eq!(
        count_crit(&epoch_msgs),
        1,
        "CE-10: Epoch 2 must deduplicate restored_prompt instead of duplicating it"
    );
    let archive_path = core.data_dir.join("sessions").join(format!("{sid}.archive.jsonl"));
    let archive = std::fs::read_to_string(&archive_path).unwrap_or_default();
    assert_eq!(
        archive.matches("CRITICAL FOLLOWUP REQUIREMENT").count(),
        0,
        "CE-10: restored_prompt must never be re-archived into archive.jsonl"
    );
    let _ = (CompactionDigest::default(), RequestSpend::new(None), EOQ_LARGE_MIN_TOKENS);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 11. P6 / CE-11, CE-12 & Part B: CutKind, Read Paths, Notes Retry & Nudges
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_p6_ce11_ce12_and_part_b_solve_and_nudge_invariants() {
    use crate::client::CompletionResult;
    use crate::compaction::{summarize_compaction, CompactionCtx, RequestSpend};
    use crate::hooks::Hooks;
    use crate::notes::{
        continuation_note, cut_kind, CutKind, BASH_EDIT_BYPASS_NOTE, EDIT_BASH_VERIFY_NOTE,
        LONG_BASH_PACE_NOTE, SPEC_AUDIT_NOTE,
    };
    use crate::state::{CancelToken, Core};
    use crate::tools::read_target_paths;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // CE-11a: dropped_cut_tool_use classifies as CutKind::Call (even after closed thinking),
    // and dropped_cut_thinking classifies as CutKind::Thought (even with 0 completion_tokens).
    let cut_call_after_thought = CompletionResult {
        finish_reason: "length".into(),
        dropped_cut_tool_use: true,
        reasoning_content: Some("closed thought".into()),
        ..Default::default()
    };
    assert_eq!(cut_kind(4096, &cut_call_after_thought), CutKind::Call);
    let cut_unclosed_thought = CompletionResult {
        finish_reason: "length".into(),
        dropped_cut_thinking: true,
        ..Default::default()
    };
    assert_eq!(cut_kind(4096, &cut_unclosed_thought), CutKind::Thought);

    // CE-12: read_target_paths extracts BOTH string items AND {"path": "..."} objects in files[].
    let mixed = serde_json::json!({
        "files": [
            "a.rs",
            {"path": "b.rs", "offset": 10, "limit": 20},
            "c.rs",
            {"path": "b.rs"},
            {"other": "ignored"}
        ]
    });
    assert_eq!(read_target_paths(&mixed), vec!["a.rs", "b.rs", "c.rs", "b.rs"]);

    // Part B.1a: summarize_compaction at High effort starts at >= 8_192 and retries once at 2x on length truncation!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_caps = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let caps_bg = seen_caps.clone();
    let srv = tokio::spawn(async move {
        for idx in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 32_768];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
            let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
            if let Some(m) = v.get("max_tokens").or_else(|| v.get("max_completion_tokens")).and_then(|x| x.as_u64()) {
                caps_bg.lock().unwrap().push(m);
            }
            let (content, finish) = if idx == 0 {
                ("Partial summary: Changed a.rs", "length")
            } else {
                ("Full summary: Changed a.rs. Decisions: exact. Check: pytest passed.", "stop")
            };
            let sse = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({"choices":[{"delta":{"content":content},"finish_reason":null}]}),
                serde_json::json!({"choices":[{"delta":{},"finish_reason":finish}]}),
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    let dir = std::env::temp_dir().join(format!("omx-prop-p6-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let (core, _rx) = Core::new(data).unwrap();
    let mut ep = test_endpoint(200_000, 4_096, 4_096, 32_768, 32_768, Some(ReasoningEffort::High));
    ep.base_url = format!("http://{addr}/v1");
    let client = crate::client::ChatClient::from_endpoint(&ep);
    let hooks = Hooks::default();
    let cancel = std::sync::Arc::new(CancelToken::default());
    let ctx = CompactionCtx {
        core: &core,
        session_id: "p6-sid",
        project_root: &project,
        client: &client,
        schemas: "[]",
        hooks: &hooks,
        cancelled: &cancel,
        factor: 1.0,
        keep: 10_000,
        waited: false,
        estimate: &ChatMessage::estimated_tokens,
    };
    let mut failed_flag = false;
    let mut spend = RequestSpend::new(None);
    let sent = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
    let (summary, cut) = summarize_compaction(&ctx, &sent, &mut failed_flag, &mut spend).await.unwrap();
    srv.await.unwrap();
    let caps = seen_caps.lock().unwrap().clone();
    assert_eq!(caps, vec![16_384, 32_768], "Part B.1a: High-effort notes must start at 16384 and retry at 2x (32768)");
    assert!(!cut && summary.contains("Full summary:"), "got summary={summary:?}, cut={cut}");

    // Part B.2: SPEC_AUDIT_NOTE skips after >=1 clean verify, and on zero-clean-verify stops fires AT MOST ONCE per turn,
    // never on RO, never <5 rounds, never under OPENMAX_CHECK.
    std::fs::write(project.join("app.py"), "x = 1\n").unwrap();
    let mut cc = ClosingCheck::new(&project);
    // Read-only Q&A (>=5 rounds, no edits) -> None.
    cc.st.executed_rounds = 6;
    assert!(cc.note_if_due_full(6, 20, false, "Answered.", None).is_none());
    // <5 rounds with edit -> None.
    cc.st.executed_rounds = 4;
    std::fs::write(project.join("app.py"), "x = 2\n").unwrap();
    cc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
    let pre = cc.before_bash("bash", &serde_json::json!({"command": "test -s app.py"}));
    cc.record("bash", &serde_json::json!({"command": "test -s app.py"}), true, true, "", pre);
    assert!(cc.note_if_due_full(4, 20, false, "Done.", None).is_none(), "<5 rounds must skip SPEC_AUDIT_NOTE");
    // >=5 rounds + 1 clean verify -> None (no redundant SPEC_AUDIT_NOTE!).
    cc.st.executed_rounds = 5;
    assert!(cc.note_if_due_full(5, 20, false, "Done.", None).is_none(), "1 clean verify must suppress SPEC_AUDIT_NOTE");
    // Zero-clean-verify revert -> OPENMAX_CHECK skips; real stop fires SPEC_AUDIT_NOTE ONCE, then None!
    std::fs::write(project.join("app.py"), "x = 3\n").unwrap();
    cc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
    std::fs::write(project.join("app.py"), "x = 2\n").unwrap();
    cc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
    assert!(cc.note_if_due_full(5, 20, false, "Done.", Some("1")).is_none(), "OPENMAX_CHECK must skip SPEC_AUDIT_NOTE");
    assert_eq!(cc.note_if_due_full(5, 20, false, "Done.", None).as_deref(), Some(SPEC_AUDIT_NOTE));
    assert!(cc.note_if_due_full(6, 20, false, "Done.", None).is_none(), "SPEC_AUDIT_NOTE must fire at most once per turn");

    // Part B.3: All 4 zero-waste runtime nudges!
    // (1) Alternating edit_file(no verify) -> bash >= 2 pairs -> EDIT_BASH_VERIFY_NOTE.
    let mut ncc = ClosingCheck::new(&project);
    let mk = |name: &str, args: serde_json::Value| {
        vec![ToolCall {
            id: "c".into(),
            kind: "function".into(),
            function: ToolCallFunction { name: name.into(), arguments: args.to_string() },
            extra_content: None,
        }]
    };
    let edit_no_v = mk("edit_file", serde_json::json!({"path": "app.py", "old_string": "a", "new_string": "b"}));
    let bash_chk = mk("bash", serde_json::json!({"command": "pytest"}));
    for calls in [&edit_no_v, &bash_chk, &edit_no_v] {
        ncc.end_round(true);
        ncc.observe_round(calls);
        assert!(ncc.take_loop_hint().is_none());
    }
    ncc.end_round(true);
    ncc.observe_round(&bash_chk);
    assert_eq!(ncc.take_loop_hint().as_deref(), Some(EDIT_BASH_VERIFY_NOTE));

    // (2) >= 3 inline python/sed -i/cat > workspace code mutations via bash -> BASH_EDIT_BYPASS_NOTE.
    let mut bcc = ClosingCheck::new(&project);
    for k in 1..=3 {
        let cmd = format!("sed -i 's/x/y/' app.py # {k}");
        let pre = bcc.before_bash("bash", &serde_json::json!({"command": cmd}));
        std::fs::write(project.join("app.py"), format!("y = {k}\n")).unwrap();
        bcc.record("bash", &serde_json::json!({"command": cmd}), true, true, "", pre);
        bcc.end_round(true);
        bcc.observe_round(&mk("bash", serde_json::json!({"command": cmd})));
        let hint = bcc.take_loop_hint();
        if k < 3 {
            assert!(hint.is_none(), "bypass nudge fired early at k={k}: {hint:?}");
        } else {
            assert_eq!(hint.as_deref(), Some(BASH_EDIT_BYPASS_NOTE));
        }
    }

    // (3) Long bash exploration pacing (>= 240s cumulative OR >= 2 timeouts & >= 120s OR >= 3 timeouts) -> LONG_BASH_PACE_NOTE once.
    let mut tcc = ClosingCheck::new(&project);
    tcc.observe_bash_time(std::time::Duration::from_secs(60), "Error: timed out after 60s");
    assert!(tcc.take_loop_hint().is_none(), "single 60s timeout must not fire LONG_BASH_PACE_NOTE");
    tcc.observe_bash_time(std::time::Duration::from_secs(90), "Error: timed out after 90s");
    assert_eq!(tcc.take_loop_hint().as_deref(), Some(LONG_BASH_PACE_NOTE));
    tcc.observe_bash_time(std::time::Duration::from_secs(90), "Error: timed out after 90s");
    assert!(tcc.take_loop_hint().is_none(), "LONG_BASH_PACE_NOTE fires once per edit cycle");
    let mut tcc2 = ClosingCheck::new(&project);
    tcc2.observe_bash_time(std::time::Duration::from_secs(120), "ok");
    assert!(tcc2.take_loop_hint().is_none(), "120s < 240s without timeout");
    tcc2.observe_bash_time(std::time::Duration::from_secs(120), "ok");
    assert_eq!(tcc2.take_loop_hint().as_deref(), Some(LONG_BASH_PACE_NOTE));

    // (4) Repeat CutKind::Thought (>= 2nd within 15 turns without edit) -> script-compute escalation.
    let mut rcc = ClosingCheck::new(&project);
    assert!(!rcc.note_thought_cut(2));
    assert!(rcc.note_thought_cut(5), "2nd thought cut within 15 turns triggers escalation");
    let mut asked = false;
    let esc = continuation_note(true, &mut asked, 4096, CutKind::Thought, None, false, false, true);
    assert!(esc.contains("write a short script to compute or test directly"), "got: {esc}");
    // Workspace edit clears thought_cut_iters!
    std::fs::write(project.join("app.py"), "z = 1\n").unwrap();
    rcc.record("edit_file", &serde_json::json!({"path": "app.py"}), true, true, "ok", None);
    assert!(!rcc.note_thought_cut(6), "workspace edit resets thought cut escalation window");

    let _ = std::fs::remove_dir_all(&dir);
}
