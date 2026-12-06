//! Deterministic white-box property tests for Track 2 historical bug classes
//! (`T2-01`..`T2-14`): tools, execution, permissions, hooks & DAG batch.
//! Loaded only under `#[cfg(test)]` (0 production lines).
#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::TurnUsage;
use crate::batch::{
    classify_parallel_bash, keys_conflict, schedule_waves, ResourceKey, ToolRoundCtx,
};
use crate::config::ApprovalMode;
use crate::execution::{
    parse_oom_kill, read_memory_kills, read_proc_small, track_detached, CapturedStream,
    ProcessOutput, Progress, Redraws, SpamChunker, SpamWatch, Termination, SPAM_MIN_BYTES,
};
use crate::hooks::{
    block_reason, discover_in_dirs, eval_matcher, hooks_fingerprint, parse_hook_source, HookEvent,
    HookMatcher, HookRun, HookSpec, Hooks, PreToolResult, MAX_REASON_CHARS,
    MAX_TURN_END_CONTINUATIONS,
};
use crate::notes::{ChangeWatch, ClosingCheck};
use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
use crate::registry::{Registry, ToolProtocol};
use crate::state::{CancelToken, Core};
use crate::tools::{
    anchored_hint, closest_line_hint_until, collapse_cr_line, collapse_repeated_lines,
    downscale_image, edit_file, evaluate_permissions, extract_spill_log_path, file_matches_stamp,
    find_lenient_anchored, format_miss_block, glob_tool, glob_walk_root, grep_tool, image_mime,
    image_size, line_brace_counts, normalize_pattern, prepare_single_image_bytes,
    read_file_for_test, render_process_output, scan_structural_symbols, sha256_bytes, strip_ansi,
    validate_image_payload, write_file, LenientHit, OutputCaps, ReadCache, ToolOutcome,
    DIFF_BUDGET, EDIT_MISS_MAX_BYTES, IMAGE_BUDGET, MAX_IMAGE_AREA, MAX_IMAGE_DIM,
    UNCHANGED_READ_PREFIX,
};
use crate::types::{AgentEvent, ChatMessage, ToolCall, ToolCallFunction};

#[cfg(target_os = "linux")]
use crate::execution::{alive_start_time, stat_comm, stat_rss_bytes, timed_wait};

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
        debug_assert!(lo < hi);
        lo + (self.next_u64() as usize % (hi - lo))
    }
    fn gen_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.gen_range(0, items.len())]
    }
    fn gen_ascii(&mut self, lo: usize, hi: usize) -> String {
        const A: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
        let n = self.gen_range(lo, hi);
        (0..n).map(|_| *self.choose(A) as char).collect()
    }
    fn gen_unicode(&mut self, max_chars: usize) -> String {
        const ALPHA: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '/', '\\', '.', '"', '\'', '`', '|', '&', ';',
            '>', '<', '$', '=', '(', ')', '{', '}', '#', 'é', 'Ω', 'Ж', '中', '…', '🦀', '🧪',
        ];
        let n = self.gen_range(0, max_chars + 1);
        (0..n).map(|_| *self.choose(ALPHA)).collect()
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("omx-t2-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn synthetic_rgb(w: u32, h: u32) -> Vec<u8> {
    let mut row = Vec::with_capacity((w as usize) * 3);
    for x in 0..w {
        row.push((x.wrapping_mul(5) & 0xFF) as u8);
        row.push((x.wrapping_mul(3).wrapping_add(17) & 0xFF) as u8);
        row.push((x.wrapping_add(91) & 0xFF) as u8);
    }
    row.repeat(h as usize)
}

fn encode_png_rgb(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header().unwrap().write_image_data(rgb).unwrap();
    out
}

fn encode_jpeg_rgb(w: u32, h: u32, rgb: &[u8], quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, quality)
        .encode(rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    out
}

// ---------------------------------------------------------------------------
// T2-01: edit_file Hardlink Dedup, No-Op Filtering, Lenient Safety & Hints
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_01_edit_file_hardlink_noop_lenient_and_bounded_hints() {
    let cancel = CancelToken::default();
    let mut rng = Rng::new(0x7201_0001);

    // 1. Hard-linked pairs in `files[]` fail atomically with 0 disk writes.
    #[cfg(unix)]
    {
        let tmp = TempDir::new("t2-01-hl");
        for trial in 0..12 {
            let orig_a = format!("alpha_{trial}\nbeta_{trial}\n");
            let orig_c = format!("other_{trial}\nkeep_{trial}\n");
            let p_a = tmp.join(format!("a_{trial}.txt"));
            let p_b = tmp.join(format!("b_{trial}.txt"));
            let p_c = tmp.join(format!("c_{trial}.txt"));
            fs::write(&p_a, &orig_a).unwrap();
            fs::hard_link(&p_a, &p_b).unwrap();
            fs::write(&p_c, &orig_c).unwrap();

            let mut entries = vec![
                json!({"path": format!("a_{trial}.txt"), "old_string": format!("alpha_{trial}"), "new_string": "A_MOD"}),
                json!({"path": format!("b_{trial}.txt"), "old_string": format!("beta_{trial}"), "new_string": "B_MOD"}),
            ];
            if rng.gen_bool() {
                let ins = rng.gen_range(0, 3);
                entries.insert(
                    ins,
                    json!({"path": format!("c_{trial}.txt"), "old_string": format!("other_{trial}"), "new_string": "C_MOD"}),
                );
            }
            let out = edit_file(tmp.path(), &json!({"files": entries}), &cancel);
            assert!(!out.ok, "hardlink pair in files[] must fail: {}", out.output);
            assert!(
                out.output.contains("same file") || out.output.contains("duplicate target"),
                "unexpected hardlink error: {}",
                out.output
            );
            assert_eq!(fs::read_to_string(&p_a).unwrap(), orig_a, "hardlink failure must write 0 bytes to a");
            assert_eq!(fs::read_to_string(&p_b).unwrap(), orig_a, "hardlink failure must write 0 bytes to b");
            assert_eq!(fs::read_to_string(&p_c).unwrap(), orig_c, "hardlink failure must be atomic across files[]");
        }
    }

    // 2. All-noop fails with 0 writes; mixed no-op applies real edits and reports skipped indices.
    {
        let tmp = TempDir::new("t2-01-noop");
        for trial in 0..24 {
            let body: String = (0..6).map(|k| format!("val_{k} = {trial}_{k};\n")).collect();
            let p = tmp.join(format!("f_{trial}.rs"));
            fs::write(&p, &body).unwrap();

            let n_noop = rng.gen_range(1, 5);
            let all_noops: Vec<Value> = (0..n_noop)
                .map(|k| {
                    let s = format!("val_{k} = {trial}_{k};");
                    json!({"old_string": s, "new_string": s})
                })
                .collect();
            let r_all = edit_file(
                tmp.path(),
                &json!({"path": format!("f_{trial}.rs"), "edits": all_noops}),
                &cancel,
            );
            assert!(!r_all.ok, "all-noop edits must fail: {}", r_all.output);
            assert_eq!(fs::read_to_string(&p).unwrap(), body);

            let mut mixed = Vec::new();
            let mut expected_body = body.clone();
            let mut real_cnt = 0usize;
            let mut noop_indices = Vec::new();
            let total_ops = rng.gen_range(2, 6);
            for k in 0..total_ops {
                let old_s = format!("val_{k} = {trial}_{k};");
                let is_noop = (k + 1 < total_ops || real_cnt > 0) && (noop_indices.is_empty() || rng.gen_bool());
                if is_noop {
                    noop_indices.push(k + 1);
                    mixed.push(json!({"old_string": old_s, "new_string": old_s}));
                } else {
                    real_cnt += 1;
                    let new_s = format!("val_{k} = updated_{trial}_{k};");
                    expected_body = expected_body.replace(&old_s, &new_s);
                    mixed.push(json!({"old_string": old_s, "new_string": new_s}));
                }
            }
            let r_mix = edit_file(
                tmp.path(),
                &json!({"path": format!("f_{trial}.rs"), "edits": mixed}),
                &cancel,
            );
            assert!(r_mix.ok, "mixed noop + real edit must succeed: {}", r_mix.output);
            assert_eq!(fs::read_to_string(&p).unwrap(), expected_body);
            assert!(
                r_mix.output.contains("changed nothing"),
                "mixed noop must mention skipped no-op: {}",
                r_mix.output
            );
        }
    }

    // 3. 300 random code snippets: find_lenient_anchored NEVER matches across altered
    //    control-flow indentation or altered whitespace inside "..." / '...' literals.
    for case in 0..300 {
        let base_spaces = rng.gen_range(0, 3) * 4;
        let base = " ".repeat(base_spaces);
        let u = if rng.gen_bool() { "    " } else { "  " };
        let k1 = rng.gen_ascii(4, 10);
        let k2 = rng.gen_ascii(4, 10);
        let q = if rng.gen_bool() { '"' } else { '\'' };
        let lit_sp = if rng.gen_bool() { "  " } else { "\t" };
        let lit_alt = if lit_sp == "  " { " " } else { "  " };

        let hay = format!(
            "{base}fn outer_{case}() {{\n\
             {base}{u}if cond_{k1} {{\n\
             {base}{u}{u}let msg = {q}hello{lit_sp}world_{k2}{q};\n\
             {base}{u}{u}work(msg);\n\
             {base}{u}}}\n\
             {base}{u}after_{k2}();\n\
             {base}}}\n"
        );

        // (a) Altered control-flow indentation: dedent/re-indent a body line relative to siblings.
        let bad_indent = if rng.gen_bool() {
            // Pull `work(msg);` out of `if` block (level 2 -> level 1).
            format!(
                "{base}{u}if cond_{k1} {{\n\
                 {base}{u}{u}let msg = {q}hello{lit_sp}world_{k2}{q};\n\
                 {base}{u}work(msg);\n\
                 {base}{u}}}\n\
                 {base}{u}after_{k2}();\n"
            )
        } else {
            // Pull `after` inside `if` indentation (level 1 -> level 2).
            format!(
                "{base}{u}if cond_{k1} {{\n\
                 {base}{u}{u}let msg = {q}hello{lit_sp}world_{k2}{q};\n\
                 {base}{u}{u}work(msg);\n\
                 {base}{u}}}\n\
                 {base}{u}{u}after_{k2}();\n"
            )
        };
        assert!(
            matches!(find_lenient_anchored(&hay, &bad_indent, None), LenientHit::None),
            "case {case}: find_lenient_anchored matched altered control-flow indent!\nhay:\n{hay}\nneedle:\n{bad_indent}"
        );

        // (b) Altered whitespace inside "..." / '...' string literal.
        let bad_quote = format!(
            "{base}{u}if cond_{k1} {{\n\
             {base}{u}{u}let msg = {q}hello{lit_alt}world_{k2}{q};\n\
             {base}{u}{u}work(msg);\n\
             {base}{u}}}\n"
        );
        assert!(
            matches!(find_lenient_anchored(&hay, &bad_quote, None), LenientHit::None),
            "case {case}: find_lenient_anchored matched altered whitespace inside quote!\nhay:\n{hay}\nneedle:\n{bad_quote}"
        );

        // (c) Positive control: uniform base shift (preserving relative indent & quotes) DOES match.
        let shift = "  ".repeat(rng.gen_range(1, 4));
        let shifted = format!(
            "{shift}{u}if cond_{k1} {{\n\
             {shift}{u}{u}let msg = {q}hello{lit_sp}world_{k2}{q};\n\
             {shift}{u}{u}work(msg);\n\
             {shift}{u}}}\n"
        );
        if shift != base {
            assert!(
                matches!(find_lenient_anchored(&hay, &shifted, None), LenientHit::Indent { .. }),
                "case {case}: valid uniform base shift should match Indent"
            );
        }
    }

    // 4. Bounded miss hints (<= 2.8 KiB overall, <= 1,490 B block on 10 KiB lines),
    //    first_ambig skipping, and valid UTF-8.
    for trial in 0..80 {
        let dl = Instant::now() + DIFF_BUDGET;
        if trial % 4 == 0 {
            // 10 KiB lines with content difference AND whitespace-only difference!
            let big = "A🦀".repeat(2_000); // 10,000 bytes UTF-8
            let ws_only = trial % 8 == 0;
            let content = format!(
                "fn anchor_{trial}() {{\n    let big = \"{big}\";\n    let tail = {trial};\n}}\n"
            );
            let old = if ws_only {
                // Leading whitespace differs on the 10 KiB line; tail differs so lenient match misses.
                format!("fn anchor_{trial}() {{\n  let big = \"{big}\";\n    let tail = WRONG;\n}}\n")
            } else {
                format!("fn anchor_{trial}() {{\n    let big = \"DIFF_{}\";\n    let tail = {trial};\n}}\n", "B".repeat(500))
            };
            let actual: Vec<&str> = content.split_inclusive('\n').collect();
            let (blk, _) = format_miss_block(&actual, 0, 4, 1, EDIT_MISS_MAX_BYTES);
            assert!(
                blk.len() <= 1_490,
                "10 KiB line format_miss_block exceeded 1,490 B: got {} B",
                blk.len()
            );
            if let Some((h, _)) = anchored_hint(&content, &old, dl, &cancel) {
                assert!(
                    h.len() <= EDIT_MISS_MAX_BYTES,
                    "anchored_hint exceeded 2.8 KiB on 10 KiB line (ws_only={ws_only}): {} B",
                    h.len()
                );
            }
            let (ch, _) = closest_line_hint_until(&content, &old, dl, &cancel);
            assert!(
                ch.len() <= EDIT_MISS_MAX_BYTES,
                "closest_line_hint_until exceeded 2.8 KiB on 10 KiB line (ws_only={ws_only}): {} B",
                ch.len()
            );
        } else if trial % 4 == 1 {
            // first_ambig test: line 1 ends with needle's first line (`l.ends_with(f) && l.trim() != f.trim()`).
            let tag = rng.gen_ascii(6, 12);
            let content = format!(
                "let outer_{tag} = 1;\n\
                 let pad_a = 10;\n\
                 let pad_b = 20;\n\
                 let pad_c = 30;\n\
                 {tag} = 1;\n\
                 let unique_second_{trial} = 42;\n\
                 let diff_line = 99;\n"
            );
            let old = format!("{tag} = 1;\nlet unique_second_{trial} = 42;\nlet diff_line = 0;\n");
            let (hint, _) = anchored_hint(&content, &old, dl, &cancel)
                .expect("anchored_hint must skip first_ambig and anchor via second line");
            assert!(
                hint.contains("First difference at line 7"),
                "anchored_hint did not skip first_ambig to line 7: {hint}"
            );
            assert!(hint.len() <= EDIT_MISS_MAX_BYTES);
        } else {
            // Random Unicode multi-line miss hints.
            let n_lines = rng.gen_range(5, 45);
            let mut content = String::new();
            for i in 0..n_lines {
                let ulen = rng.gen_range(5, 160);
                let _ = writeln!(content, "line_{i:02} = \"{}\";", rng.gen_unicode(ulen));
            }
            let old = format!("line_02 = \"{}\";\nMISS_{trial}\n", rng.gen_unicode(30));
            if let Some((h, _)) = anchored_hint(&content, &old, dl, &cancel) {
                assert!(h.len() <= EDIT_MISS_MAX_BYTES, "anchored hint len={}", h.len());
            }
            let (ch, _) = closest_line_hint_until(&content, &old, dl, &cancel);
            assert!(ch.len() <= EDIT_MISS_MAX_BYTES, "closest hint len={}", ch.len());
        }
    }
}

// ---------------------------------------------------------------------------
// T2-02: ReadCache Full Differential Model Checker
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FileModel {
    rel: &'static str,
    exists: bool,
    bytes: Vec<u8>,
    sha: [u8; 32],
    /// Whether this file has invalid UTF-8 bytes or NUL bytes.
    is_binary_or_nul: bool,
    /// Ground-truth exact unclipped lines shown in current epoch for `sha` (1-based).
    shown_unclipped: BTreeSet<usize>,
    /// Whether the file was marked in context for `sha` (including empty file).
    in_context: bool,
    /// Round at which the file was last shown in context.
    last_shown_round: u64,
    /// Whether the current cached state came from an `edit_file` mutation.
    from_edit: bool,
}

impl FileModel {
    fn logical_lines(&self) -> Vec<String> {
        std::str::from_utf8(&self.bytes)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
    fn set_disk(&mut self, root: &Path, bytes: Vec<u8>) {
        let p = root.join(self.rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, &bytes).unwrap();
        let sha = sha256_bytes(&bytes);
        if !self.exists || sha != self.sha {
            self.shown_unclipped.clear();
            self.in_context = false;
            self.from_edit = false;
        }
        self.exists = true;
        self.is_binary_or_nul = std::str::from_utf8(&bytes).is_err() || bytes.contains(&0);
        self.bytes = bytes;
        self.sha = sha;
    }
    fn delete_disk(&mut self, root: &Path) {
        let _ = fs::remove_file(root.join(self.rel));
        self.exists = false;
        self.bytes.clear();
        self.shown_unclipped.clear();
        self.in_context = false;
        self.from_edit = false;
    }
}

#[test]
fn prop_t2_02_read_cache_differential_model_checker() {
    let cancel = CancelToken::default();
    let caps = OutputCaps::default();
    let mut rng = Rng::new(0x7202_0002);

    for seed in 0..50u64 {
        let tmp = TempDir::new("t2-02");
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();

        let mk_code = |v: u64| -> Vec<u8> {
            let mut s = String::new();
            for i in 1..=28 {
                let _ = writeln!(s, "pub fn f_{i:02}() -> u64 {{ {v} + {i} }} // CODE_TOK_{i:02}");
            }
            s.into_bytes()
        };
        let mk_wide = |v: u64| -> Vec<u8> {
            let wide_pad = "W".repeat(480); // > 450 B clipped by grep & edit miss-hint, <= 500 B for read_file
            format!(
                "fn wide_{v}() {{\n\
                 let a = 1;\n\
                 let wide_line = \"{wide_pad}_WIDE_TOK_{v}\";\n\
                 let b = 2;\n\
                 let c = 3;\n\
                 }}\n"
            )
            .into_bytes()
        };
        let mk_bin = |toggle: bool| -> Vec<u8> {
            if toggle {
                b"\xff\xfe\x00\x01BIN_TOK_INVALID_UTF8\nline2\n".to_vec()
            } else {
                b"fn bin_nul() {}\0BIN_NUL_TOK\nline2\n".to_vec()
            }
        };

        let mut models = [
            FileModel {
                rel: "src/code.rs",
                exists: false,
                bytes: Vec::new(),
                sha: [0; 32],
                is_binary_or_nul: false,
                shown_unclipped: BTreeSet::new(),
                in_context: false,
                last_shown_round: 0,
                from_edit: false,
            },
            FileModel {
                rel: "src/wide.rs",
                exists: false,
                bytes: Vec::new(),
                sha: [0; 32],
                is_binary_or_nul: false,
                shown_unclipped: BTreeSet::new(),
                in_context: false,
                last_shown_round: 0,
                from_edit: false,
            },
            FileModel {
                rel: "src/bin.dat",
                exists: false,
                bytes: Vec::new(),
                sha: [0; 32],
                is_binary_or_nul: true,
                shown_unclipped: BTreeSet::new(),
                in_context: false,
                last_shown_round: 0,
                from_edit: false,
            },
        ];
        models[0].set_disk(root, mk_code(seed * 100));
        models[1].set_disk(root, mk_wide(seed * 100));
        models[2].set_disk(root, mk_bin(seed.is_multiple_of(2)));

        let mut rc = ReadCache::with_caps(root, caps);
        let mut round = 0u64;
        let mut version = seed * 100 + 1;

        for step in 0..60usize {
            rc.next_round();
            round += 1;
            let op = rng.gen_range(0, 11);
            let fi = rng.gen_range(0, 3);

            match op {
                // 0: read(unranged)
                0 => {
                    let rel = models[fi].rel;
                    let args = json!({"path": rel});
                    let hit = rc.lookup("read_file", &args);
                    if let Some(ref o) = hit {
                        assert!(o.output.starts_with(UNCHANGED_READ_PREFIX));
                        assert!(models[fi].exists, "seed={seed} step={step}: stubbed deleted {rel}");
                        assert!(
                            models[fi].in_context,
                            "seed={seed} step={step}: stubbed stale/unseen {rel}: {}",
                            o.output
                        );
                        assert!(
                            round.saturating_sub(models[fi].last_shown_round) < 4,
                            "seed={seed} step={step}: stubbed >=4-round stale {rel}"
                        );
                        assert!(
                            !models[fi].from_edit,
                            "seed={seed} step={step}: stubbed post-edit read {rel}"
                        );
                        assert!(
                            std::str::from_utf8(&models[fi].bytes).is_ok(),
                            "seed={seed} step={step}: stubbed invalid-UTF8 binary {rel}"
                        );
                        // Every logical line of the file (<= default_read_lines) must be unclipped in ground truth!
                        let n_lines = models[fi].logical_lines().len();
                        for ln in 1..=n_lines.min(caps.default_read_lines()) {
                            assert!(
                                models[fi].shown_unclipped.contains(&ln),
                                "seed={seed} step={step}: claimed [unchanged: on line {ln} of {rel} not in unclipped model {:?} (out={})",
                                models[fi].shown_unclipped,
                                o.output
                            );
                        }
                    } else {
                        let mut out = read_file_for_test(root, &args, caps, &cancel);
                        let was_ok = out.ok;
                        rc.observe("read_file", &args, &mut out, false);
                        if was_ok && models[fi].exists {
                            let ls = models[fi].logical_lines();
                            let stale = models[fi].in_context && round.saturating_sub(models[fi].last_shown_round) >= 4;
                            if stale {
                                models[fi].shown_unclipped.clear();
                            }
                            if !out.output.starts_with(UNCHANGED_READ_PREFIX) {
                                models[fi].in_context = true;
                                models[fi].from_edit = false;
                                models[fi].last_shown_round = round;
                                for (idx, line) in ls.iter().enumerate().take(caps.default_read_lines()) {
                                    if line.len() <= 2_000 {
                                        models[fi].shown_unclipped.insert(idx + 1);
                                    }
                                }
                            }
                        } else if models[fi].exists && std::str::from_utf8(&models[fi].bytes).is_err() {
                            assert!(
                                !rc.debug_entry_in_context(&root.join(rel)),
                                "seed={seed} step={step}: invalid UTF-8 binary file must never be cached"
                            );
                        }
                    }
                }
                // 1: read(offset, limit)
                1 => {
                    let rel = models[fi].rel;
                    let off = rng.gen_range(1, 20);
                    let lim = rng.gen_range(5, 25);
                    let args = json!({"path": rel, "offset": off, "limit": lim});
                    let hit = rc.lookup("read_file", &args);
                    if let Some(ref o) = hit {
                        assert!(o.output.starts_with(UNCHANGED_READ_PREFIX));
                        assert!(models[fi].exists && models[fi].in_context);
                        assert!(round.saturating_sub(models[fi].last_shown_round) < 4);
                        assert!(!models[fi].from_edit, "explicit window after edit must not stub");
                        let n_lines = models[fi].logical_lines().len();
                        if off <= n_lines {
                            let hi = (off + lim - 1).min(n_lines);
                            for ln in off..=hi {
                                assert!(
                                    models[fi].shown_unclipped.contains(&ln),
                                    "seed={seed} step={step}: ranged stub claimed unseen/clipped line {ln} of {rel}"
                                );
                            }
                        }
                    } else {
                        let mut out = read_file_for_test(root, &args, caps, &cancel);
                        let was_ok = out.ok;
                        let was_stub_or_collapse = out.output.starts_with(UNCHANGED_READ_PREFIX);
                        rc.observe("read_file", &args, &mut out, false);
                        if was_ok && models[fi].exists && !was_stub_or_collapse {
                            let ls = models[fi].logical_lines();
                            if models[fi].in_context && round.saturating_sub(models[fi].last_shown_round) >= 15 {
                                models[fi].shown_unclipped.clear();
                            }
                            if !out.output.starts_with(UNCHANGED_READ_PREFIX) {
                                models[fi].in_context = true;
                                models[fi].from_edit = false;
                                if !out.output.contains(" unchanged") {
                                    models[fi].last_shown_round = round;
                                }
                                let s = if off > ls.len() { 1 } else { off };
                                let e = (s + lim - 1).min(ls.len());
                                for ln in s..=e {
                                    models[fi].shown_unclipped.insert(ln);
                                }
                            }
                        }
                    }
                }
                // 2: edit(ok)
                2 => {
                    let ti = fi.min(1);
                    if !models[ti].exists {
                        continue;
                    }
                    let rel = models[ti].rel;
                    let text = String::from_utf8(models[ti].bytes.clone()).unwrap();
                    let Some(first_line) = text.lines().next() else { continue };
                    version += 1;
                    let replacement = format!("// edited_v{version} {first_line}");
                    let args = json!({"path": rel, "old_string": first_line, "new_string": replacement});
                    let mut out = edit_file(root, &args, &cancel);
                    if out.ok {
                        let was_in_ctx = models[ti].in_context;
                        let was_full = models[ti].shown_unclipped.len() == text.lines().count();
                        let new_bytes = fs::read(root.join(rel)).unwrap();
                        let new_sha = sha256_bytes(&new_bytes);
                        let new_n = String::from_utf8_lossy(&new_bytes).lines().count();
                        rc.observe("edit_file", &args, &mut out, true);
                        models[ti].bytes = new_bytes;
                        models[ti].sha = new_sha;
                        if was_in_ctx && was_full {
                            models[ti].shown_unclipped = (1..=new_n).collect();
                            models[ti].in_context = true;
                            models[ti].from_edit = true;
                        } else if was_in_ctx {
                            models[ti].shown_unclipped.insert(1);
                            models[ti].from_edit = true;
                        } else {
                            models[ti].shown_unclipped.clear();
                            models[ti].in_context = false;
                            models[ti].from_edit = false;
                        }
                    }
                }
                // 3: edit(fail-with-miss-hint)
                3 => {
                    let ti = fi.min(1);
                    if !models[ti].exists {
                        continue;
                    }
                    let rel = models[ti].rel;
                    let args = json!({"path": rel, "old_string": "NONEXISTENT_LINE_XYZ_999", "new_string": "REPL"});
                    let mut out = edit_file(root, &args, &cancel);
                    assert!(!out.ok);
                    rc.observe("edit_file", &args, &mut out, true);
                    // Failed edit invalidates prior full coverage; wide line (>450B) must NOT be cached!
                    models[ti].shown_unclipped.clear();
                    models[ti].in_context = false;
                    models[ti].from_edit = false;
                    if ti == 1 {
                        assert!(
                            rc.lookup("read_file", &json!({"path": rel})).is_none(),
                            "seed={seed} step={step}: failed edit miss-hint with >450B line must never stub unranged read"
                        );
                    }
                }
                // 4: edit/write with mutating-verify
                4 => {
                    let ti = fi.min(1);
                    let rel = models[ti].rel;
                    version += 1;
                    let content = if ti == 0 {
                        String::from_utf8(mk_code(version)).unwrap()
                    } else {
                        String::from_utf8(mk_wide(version)).unwrap()
                    };
                    let args = json!({"path": rel, "content": content, "verify": "true"});
                    let mut out = write_file(root, &args);
                    assert!(out.ok);
                    // Simulate verify command mutating the file on disk (exact execute_in_session path).
                    version += 1;
                    let mutated = format!("{content}// verify_mut_{version}\n");
                    fs::write(root.join(rel), &mutated).unwrap();
                    out.read_snapshots.retain(|s| file_matches_stamp(&s.path, s.stamp));
                    rc.observe("write_file", &args, &mut out, true);
                    models[ti].set_disk(root, mutated.into_bytes());
                    assert!(
                        rc.lookup("read_file", &json!({"path": rel})).is_none(),
                        "seed={seed} step={step}: mutating verify must invalidate ReadCache for {rel}"
                    );
                }
                // 5: write(ok)
                5 => {
                    let ti = fi.min(1);
                    let rel = models[ti].rel;
                    version += 1;
                    let bytes = if ti == 0 { mk_code(version) } else { mk_wide(version) };
                    let content = String::from_utf8(bytes.clone()).unwrap();
                    let args = json!({"path": rel, "content": content});
                    let mut out = write_file(root, &args);
                    assert!(out.ok);
                    rc.observe("write_file", &args, &mut out, true);
                    let n = content.lines().count();
                    models[ti].set_disk(root, bytes);
                    models[ti].in_context = true;
                    models[ti].from_edit = false;
                    models[ti].last_shown_round = round;
                    models[ti].shown_unclipped = (1..=n).collect();
                }
                // 6: bash-external-mutate
                6 => {
                    version += 1;
                    let bytes = match fi {
                        0 => mk_code(version),
                        1 => mk_wide(version),
                        _ => mk_bin(rng.gen_bool()),
                    };
                    models[fi].set_disk(root, bytes);
                    assert!(
                        rc.lookup("read_file", &json!({"path": models[fi].rel})).is_none(),
                        "seed={seed} step={step}: external bash mutation must immediately miss ReadCache"
                    );
                }
                // 7: sparse-grep (full on code.rs, clipped on wide.rs, binary/NUL on bin.dat)
                7 => {
                    let rel = models[fi].rel;
                    if !models[fi].exists {
                        continue;
                    }
                    let pat = match fi {
                        0 => "CODE_TOK_05",
                        1 => "WIDE_TOK_",
                        _ => "BIN_",
                    };
                    let args = json!({"pattern": pat, "path": rel});
                    let mut out = grep_tool(root, &args);
                    let snaps_empty = out.read_snapshots.is_empty();
                    let span_copy: Vec<(usize, usize)> = if !snaps_empty && fi == 0 {
                        // Track exact shown lines from output lines (`N: ` / `N- `).
                        out.output
                            .lines()
                            .filter_map(|l| {
                                let (n, _) = l.split_once(": ").or_else(|| l.split_once("- "))?;
                                let ln = n.parse::<usize>().ok()?;
                                Some((ln, ln))
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    rc.observe("grep", &args, &mut out, false);
                    if fi == 1 {
                        // >450B line clipped by sparse grep MUST NOT produce a ReadSnapshot!
                        assert!(
                            snaps_empty,
                            "seed={seed} step={step}: clipped >450B sparse grep must emit 0 snapshots"
                        );
                    } else if fi == 2 {
                        // Binary/NUL file MUST NOT produce a ReadSnapshot or enter ReadCache via grep!
                        assert!(
                            snaps_empty,
                            "seed={seed} step={step}: binary/NUL sparse grep must emit 0 snapshots"
                        );
                        assert!(
                            rc.lookup("bash", &json!({"command": format!("cat {rel}")})).is_none(),
                            "seed={seed} step={step}: binary/NUL file must never stub bash promotion"
                        );
                    } else if !snaps_empty {
                        if !models[0].in_context {
                            models[0].last_shown_round = round;
                        }
                        models[0].in_context = true;
                        for (a, b) in span_copy {
                            for ln in a..=b {
                                models[0].shown_unclipped.insert(ln);
                            }
                        }
                    }
                }
                // 8: delete (and check outlines_summary omits deleted file)
                8 => {
                    let ti = fi;
                    models[ti].delete_disk(root);
                    assert!(
                        rc.lookup("read_file", &json!({"path": models[ti].rel})).is_none(),
                        "seed={seed} step={step}: deleted file must never hit ReadCache"
                    );
                    let sum = rc.outlines_summary(4_096);
                    assert!(
                        !sum.contains(models[ti].rel),
                        "seed={seed} step={step}: deleted file {} appeared in outlines_summary: {sum}",
                        models[ti].rel
                    );
                    // Recreate occasionally in later steps via write/bash.
                }
                // 9: mark_epoch_archived
                9 => {
                    rc.mark_epoch_archived();
                    assert!(
                        rc.debug_all_archived_clean(),
                        "seed={seed} step={step}: mark_epoch_archived must clear post_edit_bases & seen_requests"
                    );
                    for m in &mut models {
                        m.in_context = false;
                        m.shown_unclipped.clear();
                        m.from_edit = false;
                    }
                }
                // 10: staleness jump (+16 rounds) -> verify stale intervals NEVER resurrect on partial read!
                _ => {
                    for _ in 0..16 {
                        rc.next_round();
                        round += 1;
                    }
                    for m in &mut models {
                        m.in_context = false;
                        m.shown_unclipped.clear();
                        m.from_edit = false;
                    }
                    if models[0].exists {
                        let part = json!({"path": models[0].rel, "offset": 1, "limit": 6});
                        let mut out = read_file_for_test(root, &part, caps, &cancel);
                        rc.observe("read_file", &part, &mut out, false);
                        assert!(
                            rc.lookup("read_file", &json!({"path": models[0].rel, "offset": 10, "limit": 15}))
                                .is_none(),
                            "seed={seed} step={step}: stale intervals must never be resurrected by partial read"
                        );
                        models[0].in_context = true;
                        models[0].last_shown_round = round;
                        models[0].shown_unclipped = (1..=6.min(models[0].logical_lines().len())).collect();
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T2-03: read_file Edge Truthfulness, Overflow Saturation & Remainder Outline
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_03_read_file_edge_truthfulness_overflow_and_outline_budget() {
    let tmp = TempDir::new("t2-03");
    let cancel = CancelToken::default();
    let mut rng = Rng::new(0x7203_0003);

    let line_counts = [0usize, 1, 2, 3, 15, 100, 260, 460, 820, 1200];
    for case in 0..400usize {
        let n = if case < 40 {
            line_counts[case % line_counts.len()]
        } else if rng.gen_range(0, 12) == 0 {
            0
        } else {
            rng.gen_range(1, 1_201)
        };
        let eol = match rng.gen_range(0, 3) {
            0 => "\n",
            1 => "\r\n",
            _ => "\n",
        };
        let trailing_nl = rng.gen_bool();
        let with_syms = n >= 50 && rng.gen_bool();
        let with_long = n > 0 && rng.gen_range(0, 5) == 0;

        let mut content = String::new();
        for i in 1..=n {
            let nl = if i == n && !trailing_nl { "" } else if eol == "\r\n" || (case % 7 == 0 && i % 2 == 0) { "\r\n" } else { "\n" };
            if with_syms && i % 10 == 1 {
                let _ = write!(content, "pub fn sym_{i:04}(x: usize) -> usize {{{nl}");
            } else if with_syms && i % 10 == 0 {
                let _ = write!(content, "}}{nl}");
            } else if with_long && i == n.min(3) {
                let _ = write!(content, "let long_{i} = \"{}🦀\";{nl}", "é".repeat(rng.gen_range(150, 400)));
            } else {
                let _ = write!(content, "let v_{i:04} = {i}; // 中🦀{nl}");
            }
        }
        let logical_lines = content.lines().count();
        assert_eq!(logical_lines, n, "generator mismatch");

        let rel = format!("f_{case}.rs");
        fs::write(tmp.join(&rel), &content).unwrap();

        let max_bytes = rng.gen_range(256, 32_769);
        let caps = OutputCaps {
            large_window: rng.gen_bool(),
            explicit_output_bytes: Some(max_bytes),
            ..Default::default()
        };
        let eff_max = caps.read_bytes(); // explicit_output_bytes.min(16384 or 65536)

        let mid = (n / 2).max(1);
        let off_pool = [0usize, 1, mid, n, n.saturating_add(1), usize::MAX - 1, usize::MAX];
        let lim_pool = [0usize, 1, 50, usize::MAX];

        let mode = rng.gen_range(0, 4);
        let (args_int, args_str) = match mode {
            0 => (json!({"path": rel}), json!({"path": rel})),
            1 => {
                let off = *rng.choose(&off_pool);
                let lim = *rng.choose(&lim_pool);
                (
                    json!({"path": rel, "offset": off, "limit": lim}),
                    json!({"path": rel, "offset": off.to_string(), "limit": lim.to_string()}),
                )
            }
            2 => {
                let s1 = *rng.choose(&[0usize, 1, mid, n.saturating_add(5), usize::MAX]);
                let e1 = if s1 == usize::MAX { usize::MAX } else { s1.saturating_add(rng.gen_range(0, 900)) };
                (
                    json!({"path": rel, "ranges": [[s1, e1]]}),
                    json!({"path": rel, "ranges": [[s1.to_string(), e1.to_string()]]}),
                )
            }
            _ => {
                let ll = *rng.choose(&[1usize, 10, 50, usize::MAX]);
                (
                    json!({"path": rel, "last_lines": ll}),
                    json!({"path": rel, "last_lines": ll.to_string()}),
                )
            }
        };

        let out_int = read_file_for_test(tmp.path(), &args_int, caps, &cancel);
        let out_str = read_file_for_test(tmp.path(), &args_str, caps, &cancel);

        // Stringified ints == JSON ints.
        assert_eq!(
            (out_int.ok, &out_int.output),
            (out_str.ok, &out_str.output),
            "case {case}: stringified int args diverged from JSON int args: {args_int} vs {args_str}"
        );
        assert!(out_int.ok, "case {case}: read_file failed unexpectedly: {}", out_int.output);

        if n == 0 {
            assert_eq!(out_int.output, "(empty file)", "case {case}: empty file mismatch");
            continue;
        }

        // Exact logical line count: no phantom N+1 numbered line or wrong `(file has M lines)`.
        for line in out_int.output.lines() {
            if let Some((num_s, _)) = line.split_once(' ') {
                if let Ok(ln) = num_s.parse::<usize>() {
                    assert!(
                        (1..=n).contains(&ln),
                        "case {case}: phantom/out-of-bounds line number {ln} (logical total={n})"
                    );
                }
            }
            if let Some((_, rest)) = line.split_once("(file has ") {
                if let Some((tot_s, _)) = rest.split_once(" lines") {
                    assert_eq!(
                        tot_s.parse::<usize>().ok(),
                        Some(n),
                        "case {case}: reported wrong total lines in trailer: {line} (expected {n})"
                    );
                }
            }
        }

        // Rendered output bounded by max_bytes:
        // - Whenever outline section (`--- outline (lines `) is included, total <= eff_max STRICTLY!
        // - Otherwise body is <= eff_max (+ small fixed trailer/EOF-clamp header <= 256 B).
        if out_int.output.contains("--- outline (lines ") {
            assert!(
                out_int.output.len() <= eff_max,
                "case {case}: outlined output ({} B) exceeded eff_max ({eff_max} B) [mode={mode}, n={n}]",
                out_int.output.len()
            );
        } else {
            assert!(
                out_int.output.len() <= eff_max + 256,
                "case {case}: read output ({} B) exceeded eff_max+256 ({} B)",
                out_int.output.len(),
                eff_max + 256
            );
        }
    }
}

// ---------------------------------------------------------------------------
// T2-04: grep & glob Determinism, Pattern Normalization, Dotfiles & Array Perms
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_04_grep_glob_determinism_normalization_dotfiles_and_array_perms() {
    let tmp = TempDir::new("t2-04");
    let root = tmp.join("project");
    let data = tmp.join("data");
    fs::create_dir_all(root.join(".git/objects")).unwrap();
    fs::create_dir_all(root.join(".openmax")).unwrap();
    fs::create_dir_all(root.join("src/sub")).unwrap();
    fs::create_dir_all(root.join("secrets")).unwrap();
    fs::create_dir_all(&data).unwrap();

    // Populate 50 files so grep hits MAX_GREP_RESULTS cap across threads.
    for i in 0..50 {
        let dir = if i % 2 == 0 { "src" } else { "src/sub" };
        let body: String = (1..=5).map(|k| format!("line {k} DET_NEEDLE_{i:02}_{k}\n")).collect();
        fs::write(root.join(format!("{dir}/file_{i:02}.rs")), body).unwrap();
    }
    fs::write(root.join(".git/config"), "DET_NEEDLE_IN_GIT\n").unwrap();
    fs::write(root.join(".git/objects/obj"), "DET_NEEDLE_IN_GIT_OBJ\n").unwrap();
    fs::write(root.join(".env"), "DET_NEEDLE_ENV=1\n").unwrap();
    fs::write(root.join("src/.env"), "DET_NEEDLE_SUB_ENV=2\n").unwrap();
    fs::write(root.join("secrets/token.txt"), "DET_NEEDLE_SECRET\n").unwrap();

    // 1. 10 repeated capped grep runs produce byte-identical (path, line) order and output.
    let first = grep_tool(&root, &json!({"pattern": "DET_NEEDLE"}));
    assert!(first.ok && first.output.contains("matches in "), "{}", first.output);
    assert!(!first.output.contains(".git/"), "grep must never return .git/ files");
    for run in 1..10 {
        let cur = grep_tool(&root, &json!({"pattern": "DET_NEEDLE"}));
        assert_eq!(cur.output, first.output, "capped grep run {run} diverged from run 0");
    }

    // 2. .git/ never returned while .env / dotfiles matched by *.env / **/*.env.
    let g_all = glob_tool(&root, &json!({"pattern": "**/*"}));
    assert!(g_all.ok && !g_all.output.contains(".git"), "glob **/* leaked .git: {}", g_all.output);
    let g_env = glob_tool(&root, &json!({"pattern": "**/*.env"}));
    assert!(
        g_env.ok && g_env.output.contains(".env") && g_env.output.contains("src/.env"),
        "glob **/*.env must match dotfiles: {}",
        g_env.output
    );
    let g_env_flat = glob_tool(&root, &json!({"pattern": "*.env"}));
    assert!(
        g_env_flat.ok && g_env_flat.output.contains(".env"),
        "glob *.env must match root .env: {}",
        g_env_flat.output
    );
    assert!(!grep_tool(&root, &json!({"pattern": "DET", "path": ".git"})).ok);
    assert!(!glob_tool(&root, &json!({"pattern": ".git/*"})).ok);

    // 3. normalize_pattern strips ./ and / idempotently without escaping root.
    let mut rng = Rng::new(0x7204_0004);
    let prefixes = ["/", "//", "./", ".//", "/./", "../", "../../", ""];
    let tails = ["*.rs", "src/**/*.rs", "../outside/*", "a/b/*.env", "", ".", "/.", "🦀/*.txt"];
    let root_canon = root.canonicalize().unwrap();
    for _ in 0..300 {
        let mut pat = String::new();
        for _ in 0..rng.gen_range(0, 6) {
            pat.push_str(rng.choose(&prefixes));
        }
        pat.push_str(rng.choose(&tails));
        let n1 = normalize_pattern(&pat);
        let n2 = normalize_pattern(n1);
        assert_eq!(n1, n2, "normalize_pattern not idempotent on {pat:?}");
        assert!(!n1.starts_with('/') && !n1.starts_with("./"), "unstripped prefix in {n1:?}");
        let wr = glob_walk_root(&root_canon, n1);
        assert!(wr.starts_with(&root_canon), "glob_walk_root escaped root for {pat:?}: {wr:?}");
    }

    // 4. evaluate_permissions on grep with path: [allowed, denied] ALWAYS returns Deny (even with aliases/symlinks).
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../secrets", root.join("src/lnk_sec")).unwrap();
        std::os::unix::fs::symlink(&root, tmp.join("root_alias")).unwrap();
    }
    fs::write(
        root.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntools = [\"grep\", \"read_file\", \"edit_file\", \"write_file\"]\narg_regex = \"^secrets\"\n",
    )
    .unwrap();
    let perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto));
    let mut denied_variants = vec![
        "secrets".to_string(),
        "./secrets/".to_string(),
        "src/../secrets".to_string(),
        "SECRETS".to_string(),
        root_canon.join("secrets").to_string_lossy().into_owned(),
    ];
    #[cfg(unix)]
    {
        denied_variants.push("src/lnk_sec".into());
        denied_variants.push(tmp.join("root_alias/secrets").to_string_lossy().into_owned());
    }
    for dv in &denied_variants {
        for paths in [json!(["src", dv]), json!([dv, "src"])] {
            let d = evaluate_permissions(&perms, "grep", &json!({"pattern": "x", "path": paths}));
            assert!(
                matches!(d, PermissionDecision::Deny { .. }),
                "grep with path={paths} must Deny, got {d:?}"
            );
        }
        // File alias (`file` key and `files[]` array) parity on read_file/edit_file/write_file.
        let sec_file = format!("{}/token.txt", dv.trim_end_matches('/'));
        assert!(
            matches!(
                evaluate_permissions(&perms, "read_file", &json!({"file": sec_file})),
                PermissionDecision::Deny { .. }
            ),
            "read_file file alias {sec_file} must Deny"
        );
        assert!(
            matches!(
                evaluate_permissions(&perms, "read_file", &json!({"files": ["src/file_00.rs", {"file": sec_file}]})),
                PermissionDecision::Deny { .. }
            ),
            "read_file files[] with file alias {sec_file} must Deny"
        );
        assert!(
            matches!(
                evaluate_permissions(&perms, "edit_file", &json!({"files": [{"path": "src/file_00.rs", "old_string": "a", "new_string": "b"}, {"file": sec_file, "old_string": "a", "new_string": "b"}]})),
                PermissionDecision::Deny { .. }
            ),
            "edit_file files[] with file alias {sec_file} must Deny"
        );
    }
}

// ---------------------------------------------------------------------------
// T2-05: Spill-Log Path Extraction & Bash Error Auto-Context Security
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t2_05_spill_log_extraction_and_bash_error_context_security() {
    let tmp = TempDir::new("t2-05");
    let root = tmp.join("project");
    let data = tmp.join("data");
    let outside = tmp.join("outside");
    let cmd_logs = data.join("cmd-logs");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".openmax")).unwrap();
    fs::create_dir_all(&cmd_logs).unwrap();
    fs::create_dir_all(&outside).unwrap();

    fs::write(root.join("src/allowed.rs"), "fn a() {}\nfn b() { /* ALLOWED_CANARY */ }\n").unwrap();
    fs::write(root.join("src/denied.rs"), "const S: &str = \"DENIED_CANARY_XYZ\";\n").unwrap();
    fs::write(root.join("src/asked.rs"), "const Q: &str = \"ASKED_CANARY_XYZ\";\n").unwrap();
    fs::write(outside.join("host_secret.rs"), "const H: &str = \"OUTSIDE_CANARY_XYZ\";\n").unwrap();
    let outside_spill = outside.join("spill_evil.log");
    fs::write(&outside_spill, "src/allowed.rs:2:1: error: FROM_OUTSIDE_SPILL\n").unwrap();
    let legit_spill = cmd_logs.join("cmd-legit.log");
    fs::write(&legit_spill, "src/allowed.rs:2:1: error: FROM_LEGIT_SPILL\n").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("host_secret.rs"), root.join("src/esc.rs")).unwrap();
        std::os::unix::fs::symlink(&outside_spill, cmd_logs.join("link.log")).unwrap();
    }

    fs::write(
        root.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"read_file\"\narg_regex = \"denied\\\\.rs\"\n\
         [[rules]]\neffect = \"ask\"\ntool = \"read_file\"\narg_regex = \"asked\\\\.rs\"\n\
         [[rules]]\neffect = \"allow\"\ntool = \"read_file\"\narg_regex = \"allowed\\\\.rs\"\n",
    )
    .unwrap();
    let perms = TurnPermissions::new(Permissions::discover(&root, &data));
    let rc = ReadCache::new(&root);
    let cancel = Arc::new(CancelToken::default());
    let mut rng = Rng::new(0x7205_0005);

    let spoof_paths = [
        "/etc/passwd".to_string(),
        outside_spill.display().to_string(),
        "../outside/spill_evil.log".to_string(),
        format!("{}/../../outside/spill_evil.log", cmd_logs.display()),
        cmd_logs.join("link.log").display().to_string(),
        format!("{}; rm -rf /\nnext", outside_spill.display()),
        legit_spill.display().to_string(), // even a real cmd-logs path SPOOFED in text must not be read when spill_log is None!
    ];
    let frame_paths = [
        "src/denied.rs".to_string(),
        "src/asked.rs".to_string(),
        "src/esc.rs".to_string(),
        "../outside/host_secret.rs".to_string(),
        outside.join("host_secret.rs").display().to_string(),
        "/etc/passwd".to_string(),
    ];
    let line_nums = [0usize, 1, 2, 999, usize::MAX - 1, usize::MAX];

    for case in 0..300usize {
        let sp = rng.choose(&spoof_paths);
        let fp = rng.choose(&frame_paths);
        let ln = *rng.choose(&line_nums);
        let fmt_kind = case % 4;
        let frame = match fmt_kind {
            0 => format!(" --> {fp}:{ln}:1\n"),
            1 => format!("  File \"{fp}\", line {ln}, in f\n"),
            2 => format!("{fp}({ln},1): error TS1234\n"),
            _ => format!("FAILED {fp}::test_x\n{fp}:{ln}: boom\n"),
        };
        let raw_out = format!(
            "[middle of output truncated; bounded output log saved to {sp}; tail or grep it with bash]\n{frame}"
        );
        // extract_spill_log_path must never panic and must stop before `;`.
        if let Some(ex) = extract_spill_log_path(&raw_out) {
            assert!(!ex.contains(';'), "extract_spill_log_path leaked past semicolon: {ex:?}");
        }

        let bad_spill_field = match case % 4 {
            0 => None,
            1 => Some(outside_spill.clone()),
            2 => Some(cmd_logs.join("link.log")),
            _ => Some(cmd_logs.join("../outside/spill_evil.log")),
        };
        let mut outcome = ToolOutcome {
            ok: false,
            output: raw_out,
            spill_log: bad_spill_field,
            ..Default::default()
        };
        rc.append_bash_error_context(&mut outcome, &data, case.is_multiple_of(2), Some(&perms), &cancel)
            .await;

        assert!(
            !outcome.output.contains("DENIED_CANARY_XYZ"),
            "case {case}: leaked Deny file: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("ASKED_CANARY_XYZ"),
            "case {case}: leaked Ask file: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("OUTSIDE_CANARY_XYZ"),
            "case {case}: leaked outside-root file: {}",
            outcome.output
        );
        assert!(
            !outcome.output.contains("ALLOWED_CANARY"),
            "case {case}: read spoofed/outside/symlink spill log: {}",
            outcome.output
        );
    }

    // Active hooks skip bash error context completely via `run_checked(..., skip=true)`.
    let (core, _rx) = Core::new(data.clone()).unwrap();
    let reg = Registry::builtin_only();
    let cmd = json!({"command": "printf 'src/allowed.rs:2:1: err\\n'; exit 1"});
    let skipped = rc
        .run_checked(&reg, "bash", &cmd, &core, OutputCaps::default(), &cancel, Some(&perms), true)
        .await;
    assert!(!skipped.ok && !skipped.output.contains("[error context:") && !skipped.output.contains("ALLOWED_CANARY"));

    // Positive control: legit regular spill file inside canonical cmd-logs works when allowed & hooks empty.
    let mut legit = ToolOutcome {
        ok: false,
        output: "failed\n".into(),
        spill_log: Some(legit_spill),
        ..Default::default()
    };
    rc.append_bash_error_context(&mut legit, &data, false, Some(&perms), &cancel).await;
    assert!(
        legit.output.contains("[error context: src/allowed.rs:2]") && legit.output.contains("ALLOWED_CANARY"),
        "legit spill failed: {}",
        legit.output
    );
}

// ---------------------------------------------------------------------------
// T2-06: Auto-Exec Creation Mode Scoping & Umask Respect
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn prop_t2_06_auto_exec_creation_mode_scoping_and_umask() {
    use std::os::unix::fs::PermissionsExt;

    struct UmaskGuard(libc::mode_t);
    impl Drop for UmaskGuard {
        fn drop(&mut self) {
            unsafe {
                libc::umask(self.0);
            }
        }
    }

    let _lock = crate::tools::tests::TEST_UMASK_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cancel = CancelToken::default();
    let mut rng = Rng::new(0x7206_0006);

    let dirs = [
        (".openmax/tools", true),
        (".openmax/hooks", true),
        ("sub/.openmax/tools", false),
        ("sub/.openmax/hooks", false),
        ("scripts", false),
        ("src", false),
    ];
    let exts = [
        ("", false),
        (".sh", false),
        (".py", false),
        (".toml", true),
        (".json", true),
        (".md", true),
        (".yaml", true),
        (".yml", true),
    ];
    let umasks: [libc::mode_t; 3] = [0o022, 0o077, 0o002];

    for (ui, &um) in umasks.iter().enumerate() {
        let tmp = TempDir::new("t2-06");
        let _ug = UmaskGuard(unsafe { libc::umask(um) });
        #[allow(clippy::unnecessary_cast)]
        let um_u32 = um as u32;
        let want_exec = 0o777 & !um_u32;
        let want_plain = 0o666 & !um_u32;

        for idx in 0..(dirs.len() * exts.len()) {
            let &(dir, is_root_ext) = &dirs[idx / exts.len()];
            let &(ext, is_manifest) = &exts[idx % exts.len()];
            let shebang = rng.gen_bool();
            let content = if shebang { "#!/bin/sh\necho hi\n" } else { "plain body\n" };
            let rel = format!("{dir}/f_{ui}_{idx}{ext}");
            let abs = tmp.join(&rel);

            let state = idx % 6;
            match state {
                0..=2 => {
                    // New file via write_file, edit_file(content), or edit_file(old_string="").
                    let out = match state {
                        0 => write_file(tmp.path(), &json!({"path": rel, "content": content})),
                        1 => edit_file(tmp.path(), &json!({"path": rel, "content": content}), &cancel),
                        _ => edit_file(
                            tmp.path(),
                            &json!({"path": rel, "old_string": "", "new_string": content}),
                            &cancel,
                        ),
                    };
                    assert!(out.ok, "create {rel} failed: {}", out.output);
                    let mode = fs::metadata(&abs).unwrap().permissions().mode() & 0o777;
                    if is_root_ext && !is_manifest {
                        assert_eq!(
                            mode, want_exec,
                            "new root ext file {rel} with umask {um:03o} expected {want_exec:03o}, got {mode:03o}"
                        );
                    } else {
                        assert_eq!(
                            mode & 0o111,
                            0,
                            "non-exec target {rel} (shebang={shebang}) must NEVER gain 0o111, got {mode:03o}"
                        );
                        assert_eq!(mode, want_plain, "plain mode mismatch on {rel}");
                    }
                }
                _ => {
                    // Pre-existing file with mode 0o200 / 0o600 / 0o644 must KEEP its exact mode!
                    let init_mode = [0o200u32, 0o600, 0o644][state - 3];
                    fs::create_dir_all(abs.parent().unwrap()).unwrap();
                    fs::write(&abs, "old\n").unwrap();
                    fs::set_permissions(&abs, fs::Permissions::from_mode(init_mode)).unwrap();
                    let out = write_file(tmp.path(), &json!({"path": rel, "content": content}));
                    let got_mode = fs::metadata(&abs).unwrap().permissions().mode() & 0o777;
                    let _ = fs::set_permissions(&abs, fs::Permissions::from_mode(0o644));
                    if init_mode != 0o200 {
                        assert!(out.ok, "overwrite pre-existing {rel} ({init_mode:03o}) failed: {}", out.output);
                    }
                    assert_eq!(
                        got_mode, init_mode,
                        "pre-existing {rel} mode {init_mode:03o} mutated to {got_mode:03o}"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T2-07: Multi-Language Symbol Outline Scanner & Brace Lexer O(N) Safety
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_07_symbol_outline_scanner_and_brace_lexer_linear_safety() {
    let mut rng = Rng::new(0x7207_0007);

    // 1. 500 random multi-lang lines: zero panics, strings/comments -> (0,0), Rust 'a doesn't swallow `{`.
    for case in 0..500usize {
        let nlen = rng.gen_range(0, 60);
        let noise = rng.gen_unicode(nlen);
        let safe_str: String = noise
            .chars()
            .filter(|&c| !matches!(c, '"' | '\'' | '`' | '\\' | '\n' | '\r'))
            .collect();
        match case % 6 {
            0 => {
                // Single/double/backtick strings containing `{` and `}` + escaped quotes -> (0, 0).
                let q = *rng.choose(&['\'', '"', '`']);
                let line = format!("const s = {q}{safe_str}{{{{{safe_str}\\'{q} + {q}}}{q};");
                // Only construct valid escaped quote matching q.
                let line_clean = format!("const s = {q}{safe_str}{{{{{safe_str}\\{q}}}{q};");
                assert_eq!(
                    line_brace_counts(&line_clean),
                    (0, 0),
                    "string literal contributed braces: {line_clean:?}"
                );
                let _ = line_brace_counts(&line); // fuzz safety
            }
            1 => {
                // `//` and leading `#` comments with `{` / `}` -> (0, 0).
                let line = if rng.gen_bool() {
                    format!("  // comment {{{safe_str}}}}} {{{{")
                } else {
                    format!("  # py comment {{{safe_str}}}}} {{{{")
                };
                assert_eq!(
                    line_brace_counts(&line),
                    (0, 0),
                    "comment contributed braces: {line:?}"
                );
            }
            2 => {
                // Rust char literal `'{'` / `'}'` -> (0, 0).
                let line = format!("let ch = '{}'; let other = '{}';", '{', '}');
                assert_eq!(line_brace_counts(&line), (0, 0), "char literal broke: {line}");
            }
            3 => {
                // Rust `'a` lifetime(s) before `{`, including second lifetime or char literal after `{`!
                let variants = [
                    format!("pub fn f_{case}<'a>(x: &'a str) {{"),
                    format!("impl<'a> S_{case}<'a> {{"),
                    format!("fn g_{case}<'a>() {{ let x: &'b str = \"{{}}\"; }}"),
                    format!("fn h_{case}<'a, 'b>(x: &'a str) {{ let c = '{{'; }}"),
                    format!("fn k_{case}<'a>() {{ let c = 'x'; }}"),
                ];
                let idx = case % variants.len();
                let expected = if idx <= 1 { (1, 0) } else { (1, 1) };
                assert_eq!(
                    line_brace_counts(&variants[idx]),
                    expected,
                    "Rust lifetime swallowed brace on: {:?}",
                    variants[idx]
                );
            }
            4 => {
                // Over-512-byte Unicode lines must never panic on char boundaries.
                let long_u = format!("fn u_{case}() {{ // {} }}", "🦀中é".repeat(120));
                let _ = line_brace_counts(&long_u);
            }
            _ => {
                // Pure random Unicode fuzzing.
                let _ = line_brace_counts(&noise);
            }
        }
    }

    // 2. 100 random multi-lang files: scan_structural_symbols satisfies 1 <= start <= end <= lines.len().
    let templates = [
        "pub fn alpha(x: &'a str) {",
        "    let s = 'hello {';",
        "    let c = '{';",
        "}",
        "def py_fn(a, b):",
        "    # { comment",
        "    return a + b",
        "@decorator",
        "class MyCls:",
        "    def method(self):",
        "        pass",
        "export async function run(id: string) {",
        "  const tpl = `a { b`;",
        "  return tpl;",
        "}",
        "func (s *Srv) Handle() {",
        "    // }",
        "}",
        "",
        "   🦀 random unicode { 'a' \"}\" ",
    ];
    for _ in 0..100 {
        let n = rng.gen_range(0, 80);
        let owned: Vec<String> = (0..n)
            .map(|_| {
                if rng.gen_range(0, 5) == 0 {
                    rng.gen_unicode(80)
                } else {
                    (*rng.choose(&templates)).to_string()
                }
            })
            .collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let syms = scan_structural_symbols(&refs);
        for s in &syms {
            assert!(
                1 <= s.start && s.start <= s.end && s.end <= refs.len(),
                "invalid SymbolSpan {}-{} for len={} header={:?}",
                s.start,
                s.end,
                refs.len(),
                s.header
            );
        }
    }

    // 3. 10,000-line unclosed-`{` input completes in O(N) (< 50 ms).
    let line = format!("pub fn unclosed() {{ // {}", "x".repeat(200));
    let dos: Vec<&str> = vec![line.as_str(); 10_000];
    let t0 = Instant::now();
    let syms = scan_structural_symbols(&dos);
    let elapsed = t0.elapsed();
    assert!(!syms.is_empty());
    for s in &syms {
        assert!(1 <= s.start && s.start <= s.end && s.end <= dos.len());
    }
    assert!(
        elapsed < Duration::from_millis(50),
        "10k-line unclosed-{{ scan exceeded 50 ms budget: {elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// T2-08: Corrupt/Truncated PNG & JPEG Pre-Validation & Downscaling Bounds
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_08_corrupt_truncated_image_validation_and_downscale_bounds() {
    use base64::Engine as _;

    let min_png = encode_png_rgb(4, 4, &synthetic_rgb(4, 4));
    let min_jpg = encode_jpeg_rgb(8, 8, &synthetic_rgb(8, 8), 75);
    assert!(validate_image_payload("image/png", &min_png).is_ok());
    assert!(validate_image_payload("image/jpeg", &min_jpg).is_ok());

    // 1. Valid minimal PNG & JPEG truncated at EVERY byte offset 0..len-1 MUST be rejected with 0 panics!
    for cut in 0..min_png.len() {
        let slice = &min_png[..cut];
        let mut orig = None;
        let res = prepare_single_image_bytes(
            "trunc.png",
            slice.to_vec(),
            &mut orig,
            (IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
        );
        assert!(
            res.is_err(),
            "truncated PNG at offset {cut}/{} MUST be rejected, got Ok",
            min_png.len()
        );
        if image_mime(slice) == Some("image/png") && image_size(slice).is_some() {
            assert!(
                validate_image_payload("image/png", slice).is_err(),
                "validate_image_payload accepted truncated PNG at offset {cut}/{}",
                min_png.len()
            );
        }
    }
    for cut in 0..min_jpg.len() {
        let slice = &min_jpg[..cut];
        let mut orig = None;
        let res = prepare_single_image_bytes(
            "trunc.jpg",
            slice.to_vec(),
            &mut orig,
            (IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
        );
        assert!(
            res.is_err(),
            "truncated JPEG at offset {cut}/{} MUST be rejected, got Ok",
            min_jpg.len()
        );
        if image_mime(slice) == Some("image/jpeg") && image_size(slice).is_some() {
            assert!(
                validate_image_payload("image/jpeg", slice).is_err(),
                "validate_image_payload accepted truncated JPEG at offset {cut}/{}",
                min_jpg.len()
            );
        }
    }

    // 2. 300 random corrupted payloads (missing IDAT/SOS, bad chunk lengths, flipped scan bytes).
    let mut rng = Rng::new(0x7208_0008);
    for case in 0..300usize {
        let (name, payload) = match case % 6 {
            0 => {
                // PNG with IHDR only (missing IDAT) + optional random tail.
                let w = rng.gen_range(1, 512) as u32;
                let h = rng.gen_range(1, 512) as u32;
                let mut b = [
                    &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..],
                    b"IHDR",
                    &w.to_be_bytes(),
                    &h.to_be_bytes(),
                    &[8, 2, 0, 0, 0],
                ]
                .concat();
                let extra = rng.gen_range(0, 64);
                for _ in 0..extra {
                    b.push((rng.next_u64() & 0xFF) as u8);
                }
                ("no_idat.png", b)
            }
            1 => {
                // PNG with bad chunk length before IDAT (u32::MAX / huge / non-ASCII chunk type).
                let mut b = min_png.clone();
                let bad_len: u32 = *rng.choose(&[u32::MAX, 0x7FFF_FFFF, 0x00FF_0000, 12_345]);
                b[33..37].copy_from_slice(&bad_len.to_be_bytes());
                if rng.gen_bool() {
                    b[37..41].copy_from_slice(&[0x00, 0xFF, b'X', b'Y']);
                }
                ("bad_chunk.png", b)
            }
            2 => {
                // PNG with corrupted IDAT / CRC bytes.
                let mut b = min_png.clone();
                let pos = rng.gen_range(8, b.len());
                b[pos] ^= 0xFF;
                ("corrupt_png.png", b)
            }
            3 => {
                // JPEG with SOI + SOF0 + EOI (missing SOS 0xDA).
                let w = rng.gen_range(8, 512) as u16;
                let h = rng.gen_range(8, 512) as u16;
                let mut b = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 8];
                b.extend_from_slice(&h.to_be_bytes());
                b.extend_from_slice(&w.to_be_bytes());
                b.extend_from_slice(&[1, 1, 0x11, 0, 0xFF, 0xD9]);
                ("no_sos.jpg", b)
            }
            4 => {
                // JPEG with bad segment length (0, 1, 0xFFFF) inserted before SOS.
                let mut b = min_jpg.clone();
                let bad_len: u16 = *rng.choose(&[0, 1, 0xFFFF]);
                if b.len() > 6 {
                    b[4..6].copy_from_slice(&bad_len.to_be_bytes());
                }
                ("bad_seg.jpg", b)
            }
            _ => {
                // Truncated JPEG scan body after SOS (strip last 1..20 bytes).
                let strip = rng.gen_range(1, 20.min(min_jpg.len()));
                ("cut_scan.jpg", min_jpg[..min_jpg.len() - strip].to_vec())
            }
        };
        let mut orig = None;
        let res = prepare_single_image_bytes(
            name,
            payload.clone(),
            &mut orig,
            (IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
        );
        assert!(
            res.is_err(),
            "case {case} ({name}, len={}) corrupt payload MUST be rejected",
            payload.len()
        );
    }

    // 3. Valid images up to 2400x1800: downscales to w<=1024, h<=1024, w*h<=786_432 and validates.
    for &(w, h, as_jpg) in &[
        (2400u32, 1800u32, true),
        (2000, 200, false),
        (200, 2000, true),
        (1400, 1400, false),
        (64, 48, false),
        (64, 48, true),
    ] {
        let rgb = synthetic_rgb(w, h);
        let raw = if as_jpg {
            encode_jpeg_rgb(w, h, &rgb, 75)
        } else {
            encode_png_rgb(w, h, &rgb)
        };
        let mut orig = None;
        let img = prepare_single_image_bytes(
            if as_jpg { "ok.jpg" } else { "ok.png" },
            raw.clone(),
            &mut orig,
            (IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
        )
        .expect("valid image must succeed");
        assert!(img.width > 0 && img.width <= MAX_IMAGE_DIM, "width={}", img.width);
        assert!(img.height > 0 && img.height <= MAX_IMAGE_DIM, "height={}", img.height);
        assert!(
            u64::from(img.width) * u64::from(img.height) <= MAX_IMAGE_AREA,
            "area {}x{} > {MAX_IMAGE_AREA}",
            img.width,
            img.height
        );
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&img.data)
            .expect("valid base64");
        assert!(
            validate_image_payload(&img.mime, &decoded).is_ok(),
            "output image {w}x{h} -> {}x{} failed validate_image_payload",
            img.width,
            img.height
        );
        let oversized = w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM || u64::from(w) * u64::from(h) > MAX_IMAGE_AREA;
        if oversized {
            assert_eq!(orig, Some((w, h)), "oversized {w}x{h} must report original size");
        }
        if (w, h) == (2000, 200) {
            let (om, ob, [nw, nh, ow, oh]) = downscale_image(
                "image/png",
                &raw,
                (w, h),
                (IMAGE_BUDGET, MAX_IMAGE_DIM, MAX_IMAGE_AREA),
            )
            .expect("oversized valid image must downscale");
            assert_eq!((ow, oh), (w, h));
            assert!(nw <= MAX_IMAGE_DIM && nh <= MAX_IMAGE_DIM && u64::from(nw) * u64::from(nh) <= MAX_IMAGE_AREA);
            assert!(validate_image_payload(om, &ob).is_ok());
        }
    }
}

// ---------------------------------------------------------------------------
// T2-09: Terminal Output Cleaning & Chunk-Split Progress Redaction
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_09_terminal_output_cleaning_and_progress_redaction() {
    let mut rng = Rng::new(0x7209_0009);

    // 1. 400 random outputs: strip_ansi idempotency, collapse_cr_line no bare \r,
    //    collapse_repeated_lines never grows & preserves pytest F/E/e/X lines.
    let ansi_pieces = [
        "\x1b[31m",
        "\x1b[0m",
        "\x1b[1;32;40m",
        "\x1b]0;title\x07",
        "\x1b]8;;https://x\x1b\\",
        "\x1b",
        "\x1b[",
        "[0m",
        "m",
        "\x07",
        "plain",
        "🦀",
        "é",
        "\n",
    ];
    for case in 0..400usize {
        // (a) strip_ansi idempotent (including adversarial nested/adjacent ESC sequences!).
        let mut s = String::new();
        for _ in 0..rng.gen_range(0, 24) {
            s.push_str(rng.choose(&ansi_pieces));
        }
        if case == 0 {
            s = "\x1b\x1b[0m[0m".into();
        } else if case == 1 {
            s = "\x1b[\x1b[0mm".into();
        }
        let once = strip_ansi(&s);
        let twice = strip_ansi(&once);
        assert_eq!(
            twice.as_ref(),
            once.as_ref(),
            "strip_ansi not idempotent on {s:?}: once={once:?}, twice={twice:?}"
        );

        // (b) collapse_cr_line leaves NO bare `\r` (for segments <= 8 KiB).
        let mut cr_line = String::new();
        for _ in 0..rng.gen_range(1, 12) {
            if rng.gen_bool() {
                cr_line.push('\r');
            }
            cr_line.push_str(&rng.gen_ascii(0, 12));
            if rng.gen_range(0, 4) == 0 {
                cr_line.push('🦀');
            }
        }
        if rng.gen_bool() {
            cr_line.push_str(if rng.gen_bool() { "\r\n" } else { "\n" });
        }
        let cr_out = collapse_cr_line(&cr_line);
        let body = cr_out.strip_suffix("\r\n").or_else(|| cr_out.strip_suffix('\n')).unwrap_or(&cr_out);
        assert!(
            !body.contains('\r'),
            "collapse_cr_line left bare \\r: in={cr_line:?}, out={cr_out:?}"
        );

        // (c) collapse_repeated_lines NEVER grows (out.len() <= in.len()) & preserves pytest F/E/e/X lines.
        let mut text = String::new();
        match case % 4 {
            0 => {
                // Short passing runs (e.g. 5..10 lines of "PASS 1\n" or "✓ 1\n").
                let n = rng.gen_range(4, 12);
                let pfx = *rng.choose(&["PASS ", "✓ ", "✔ ", "test a ... ok"]);
                for k in 0..n {
                    if pfx == "test a ... ok" {
                        let _ = writeln!(text, "test t{k} ... ok");
                    } else {
                        let _ = writeln!(text, "{pfx}{k}");
                    }
                }
            }
            1 => {
                // Repeated identical lines of varied lengths (1..40 B).
                let unit = rng.gen_ascii(1, 35);
                let reps = rng.gen_range(1, 15);
                for _ in 0..reps {
                    text.push_str(&unit);
                    text.push('\n');
                }
            }
            2 => {
                // Pytest dot progress with F / E / e / X failure indicators must NEVER be collapsed!
                let fail_ch = *rng.choose(&['F', 'E', 'e', 'X']);
                let fail_line = format!("...............{fail_ch}.... [ 50%]\n");
                for _ in 0..3 {
                    text.push_str(".................... [ 20%]\n");
                }
                text.push_str(&fail_line);
                for _ in 0..3 {
                    text.push_str(".................... [ 90%]\n");
                }
                let collapsed = collapse_repeated_lines(&text);
                assert!(
                    collapsed.len() <= text.len(),
                    "collapse_repeated_lines grew pytest output: {} > {}",
                    collapsed.len(),
                    text.len()
                );
                assert!(
                    collapsed.contains(fail_line.trim()),
                    "collapse_repeated_lines dropped pytest '{fail_ch}' line:\nin:\n{text}\nout:\n{collapsed}"
                );
                continue;
            }
            _ => {
                for _ in 0..rng.gen_range(1, 16) {
                    let _ = writeln!(text, "{}", rng.gen_unicode(20).replace(['\n', '\r'], ""));
                }
            }
        }
        let collapsed = collapse_repeated_lines(&text);
        assert!(
            collapsed.len() <= text.len(),
            "collapse_repeated_lines grew input ({} -> {} B):\nin: {text:?}\nout: {collapsed:?}",
            text.len(),
            collapsed.len()
        );
    }

    // 2. render_process_output preserves stdout AND >= 25% stderr share on failing runs.
    let fail_status = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 1"])
        .status()
        .unwrap();
    for trial in 0..40usize {
        let max_bytes = rng.gen_range(1_024, 8_192);
        let stdout_data: String = (0..180)
            .map(|i| format!("STDOUT_LINE_{trial}_{i:03} {}\n", "s".repeat(40)))
            .collect();
        let stderr_data: String = (0..120)
            .map(|i| format!("STDERR_LINE_{trial}_{i:03} {}\n", "e".repeat(40)))
            .collect();
        let sb = stdout_data.as_bytes();
        let eb = stderr_data.as_bytes();
        let po = ProcessOutput {
            termination: Termination::Exited(fail_status),
            stdout: CapturedStream {
                total_bytes: sb.len() as u64,
                head: sb[..sb.len().min(4096)].to_vec(),
                tail: sb[sb.len().saturating_sub(4096)..].to_vec(),
            },
            stderr: CapturedStream {
                total_bytes: eb.len() as u64,
                head: eb[..eb.len().min(4096)].to_vec(),
                tail: eb[eb.len().saturating_sub(4096)..].to_vec(),
            },
            log_path: None,
            log_truncated: false,
            left_running: None,
            woke_sleep: None,
            detached_pids: Vec::new(),
            oom_killed: false,
            oom_kills_after: None,
            silent_before_timeout: None,
            had_output: true,
            spam_loop: None,
            elapsed: Duration::from_millis(10),
            peak_rss_bytes: None,
            proc_walked: false,
        };
        let (rendered, trunc) = render_process_output(&po, max_bytes);
        assert!(trunc, "large failing output must mark truncated");
        let (stdout_part, stderr_part) = rendered
            .split_once("\n[stderr]\n")
            .expect("failing output with both streams must contain [stderr]");
        assert!(stdout_part.contains("STDOUT_LINE_"), "stdout dropped: {stdout_part}");
        assert!(stderr_part.contains("STDERR_LINE_"), "stderr dropped: {stderr_part}");
        let budget = max_bytes.saturating_sub("\n[stderr]\n".len());
        // Allow small line-alignment slack (up to 1 line ~64 B) under 25% stderr target.
        let min_stderr = (budget / 4).saturating_sub(80);
        assert!(
            stderr_part.len() >= min_stderr,
            "trial {trial}: stderr share too small ({} < {min_stderr} for max_bytes={max_bytes})",
            stderr_part.len()
        );
    }

    // 3. Chunk-split Progress::saw redaction NEVER leaks multi-line secret lines!
    for case in 0..100usize {
        let long_l1 = format!("BEGIN_SECRET_HEADER_{case:03}_ABCDEF");
        let short_l2 = format!("S3C_{case:03}"); // < 12 chars!
        let long_l3 = format!("PRIVATE_KEY_BODY_{case:03}_987654321");
        let short_l4 = format!("END_{case:02}"); // < 12 chars!
        let full_secret = format!("{long_l1}\n{short_l2}\n{long_l3}\n{short_l4}");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let prog = Progress {
            events: tx,
            ids: ("sid".into(), "cid".into()),
            found: vec![("TEST_SECRET".into(), full_secret.clone())],
            seen: Mutex::new((None, 0, String::new(), false)),
        };

        let stream = format!(
            "safe start {case}\n{long_l1}\n{short_l2}\n{long_l3}\n{short_l4}\nsafe end {case}\n"
        );
        let bytes = stream.as_bytes();
        let mut pos = 0usize;
        let mut mid = false;
        while pos < bytes.len() {
            let step = rng.gen_range(1, 17).min(bytes.len() - pos);
            // Force emission on every chunk by clearing throttle timestamp (`seen.0 = None`).
            prog.seen.lock().unwrap().0 = None;
            prog.saw(&bytes[pos..pos + step], &mut mid, false);
            pos += step;
        }
        prog.saw(&[], &mut mid, true);

        let forbidden = [&long_l1, &short_l2, &long_l3, &short_l4];
        while let Ok(env) = rx.try_recv() {
            if let AgentEvent::ToolProgress { line, .. } = env.event {
                for &part in &forbidden {
                    assert!(
                        !line.contains(part),
                        "case {case}: chunk-split Progress leaked secret fragment {part:?} in {line:?}"
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T2-10: Cgroup memory.events / oom_kill 64B Buffer Split & Short-Read Parser
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_10_cgroup_oom_kill_buffer_split_and_short_reads() {
    let tmp = TempDir::new("t2-10");
    let mut rng = Rng::new(0x7210_0010);
    let edge_vals = [0u64, 1, 7, 42, 987_654_321, u32::MAX as u64, u64::MAX];

    // 1. 300 random memory.events files placing `oom_kill <u64>\n` across offsets around 64B / 512B / 4096B.
    for case in 0..300usize {
        let val = if case < edge_vals.len() {
            edge_vals[case]
        } else {
            rng.next_u64()
        };
        let target_off = match case % 3 {
            0 => 40 + (case % 50),        // spans 64B boundary
            1 => 485 + (case % 55),       // spans 512B boundary
            _ => 4_065 + (case % 65),     // spans 4096B boundary
        };
        let mut prefix = String::new();
        let mut k = 0usize;
        while prefix.len() + 14 < target_off {
            let _ = writeln!(prefix, "low_{k:04} 0");
            k += 1;
        }
        let pad_len = target_off.saturating_sub(prefix.len()).saturating_sub(2);
        if pad_len > 0 {
            let _ = writeln!(prefix, "h{}", "x".repeat(pad_len));
        }
        let eol = if rng.gen_bool() { "\n" } else { "" };
        let payload = format!("{prefix}oom_kill {val}{eol}");
        let p = tmp.join(format!("me_{case}"));
        fs::write(&p, payload.as_bytes()).unwrap();

        let r64 = read_proc_small::<64, _>(&p, |b| parse_oom_kill(std::str::from_utf8(b).ok()?));
        assert_eq!(r64, Some(val), "case {case} (off={target_off}): 64B buffer split misparsed");
        let r512 = read_memory_kills(&p);
        assert_eq!(r512, Some(val), "case {case} (off={target_off}): read_memory_kills misparsed");
    }

    // 2. Chunked short-reads over Unix FIFO splitting inside `oom_kill <u64>`.
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::ffi::OsStrExt;
        for trial in 0..5usize {
            let val = edge_vals[trial % edge_vals.len()] ^ (trial as u64 * 123_456);
            let fifo = tmp.join(format!("oom_fifo_{trial}"));
            let cname = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cname.as_ptr(), 0o600) }, 0);
            let fw = fifo.clone();
            let payload = format!(
                "{}\noom_kill {val}\noom_group_kill 0\n",
                "high 0\n".repeat(12 + trial * 3)
            );
            let writer = std::thread::spawn(move || {
                let mut f = fs::OpenOptions::new().write(true).open(&fw).unwrap();
                let b = payload.as_bytes();
                let mut i = 0;
                let mut step = 5usize + trial;
                while i < b.len() {
                    let end = (i + step).min(b.len());
                    let _ = f.write_all(&b[i..end]);
                    let _ = f.flush();
                    i = end;
                    step = (step % 11) + 1;
                }
            });
            let got = read_proc_small::<64, _>(&fifo, |b| parse_oom_kill(std::str::from_utf8(b).ok()?));
            writer.join().unwrap();
            assert_eq!(got, Some(val), "FIFO short-read trial {trial} failed");
        }
    }

    // 3. 500 fuzz inputs into parse_oom_kill: zero panics & exact oracle.
    let fuzz_tokens = [
        "oom_kill ",
        "oom_kill",
        "oom_kill -1",
        "oom_kill 99999999999999999999999999999",
        "oom_kill 0",
        "oom_kill  42 ",
        "oom_kill_fake 9",
        "low 0",
        "\n",
        "\r\n",
        "🦀",
    ];
    for _ in 0..500 {
        let mut s = String::new();
        for _ in 0..rng.gen_range(0, 8) {
            s.push_str(rng.choose(&fuzz_tokens));
            if rng.gen_bool() {
                s.push('\n');
            }
        }
        let got = parse_oom_kill(&s);
        let want = s
            .lines()
            .find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse::<u64>().ok());
        assert_eq!(got, want, "parse_oom_kill diverged on {s:?}");
    }
}

// ---------------------------------------------------------------------------
// T2-11: SpamWatch / SpamChunker Retry False-Positive Immunity & Progress Reset
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn prop_t2_11_spam_watch_retry_immunity_and_progress_reset() {
    let mut rng = Rng::new(0x7211_0011);
    let feed_chunked = |w: Arc<SpamWatch>, payload: &[u8], rng: &mut Rng| {
        let mut feeder = SpamChunker::new(w);
        let mut pos = 0;
        while pos < payload.len() {
            let step = rng.gen_range(1, 257).min(payload.len() - pos);
            feeder.push(&payload[pos..pos + step]);
            pos += step;
        }
    };

    // 250 random chunk-split streams across all 3 invariants (paused tokio clock = 100% deterministic).
    for case in 0..250usize {
        let now = tokio::time::Instant::now();
        let make_watch = |min_b: u64| {
            Arc::new(SpamWatch::with_disabled(
                now,
                min_b,
                Duration::ZERO,
                Duration::from_secs(5),
                Duration::ZERO,
                false,
            ))
        };

        match case % 3 {
            0 => {
                // Passing tests with "retry" / "timeout" / "connection refused" MUST NEVER trigger!
                let mut stream = String::new();
                let n = rng.gen_range(15, 40);
                for i in 0..n {
                    match (case + i) % 4 {
                        0 => {
                            let _ = writeln!(
                                stream,
                                "tests/test_retry_timeout.py::test_retry_case[{i}] PASSED"
                            );
                        }
                        1 => {
                            let _ = writeln!(stream, "--- PASS: TestTimeoutRetry_{i} (0.01s)");
                        }
                        2 => {
                            let _ = writeln!(stream, "test net::retry_timeout_{i} ... ok");
                        }
                        _ => {
                            // Even >512-byte passing test line with "retry" must never false-trigger!
                            let _ = writeln!(
                                stream,
                                "tests/test_retry.py::test_long_{i}_{} PASSED",
                                "x".repeat(520)
                            );
                        }
                    }
                }
                let w = make_watch(SPAM_MIN_BYTES);
                feed_chunked(w.clone(), stream.as_bytes(), &mut rng);
                assert!(
                    w.info().is_none(),
                    "case {case}: passing test lines with retry/timeout false-triggered SpamWatch: {:?}",
                    w.info()
                );
            }
            1 => {
                // Intermittent errors reset by passing lines OR >12 unique progress lines NEVER trigger!
                let mut stream = String::new();
                let use_passing = rng.gen_bool();
                for cycle in 0..16usize {
                    let burst = rng.gen_range(1, 6); // < 10 consecutive errors
                    for b in 0..burst {
                        let _ = writeln!(
                            stream,
                            "2026-12-05T10:00:{:02}Z WARN ECONNREFUSED retry attempt {}",
                            (cycle * 5 + b) % 60,
                            cycle * 10 + b
                        );
                    }
                    if use_passing {
                        let _ = writeln!(stream, "tests/test_net.py::test_step_{cycle} PASSED");
                    } else {
                        for p in 0..14usize {
                            let _ = writeln!(
                                stream,
                                "compiling module_{case}_{cycle}_{p} progress={}%",
                                (cycle * 14 + p) % 100
                            );
                        }
                    }
                }
                let w = make_watch(SPAM_MIN_BYTES);
                feed_chunked(w.clone(), stream.as_bytes(), &mut rng);
                assert!(
                    w.info().is_none(),
                    "case {case}: intermittent errors reset by progress false-triggered SpamWatch: {:?}",
                    w.info()
                );
            }
            _ => {
                // Genuine identical spam floods ALWAYS trigger regardless of chunk boundaries!
                let (min_b, payload) = match (case / 3) % 3 {
                    0 => {
                        // Low-bw error keyword flood (>= 10 normalized lines).
                        let mut s = String::new();
                        for i in 1..=14 {
                            let _ = writeln!(
                                s,
                                "2026-12-05T12:00:{i:02}Z ERROR connect ECONNREFUSED 127.0.0.1:5432 (try {i})"
                            );
                        }
                        (SPAM_MIN_BYTES, s.into_bytes())
                    }
                    1 => {
                        // Low-bw identical plain-line flood (>= 20 lines AND >= 1024 B CE-4C byte floor, <= 2 distinct).
                        let mut s = String::new();
                        for i in 1..=36 {
                            let _ = writeln!(s, "[12:00:{:02}] waiting for lock...", i % 60);
                        }
                        (SPAM_MIN_BYTES, s.into_bytes())
                    }
                    _ => {
                        // High-bw repeated chunk flood (exceeds 64 KiB threshold).
                        let unit = b"SPAM_BLOCK_LINE_0123456789\n";
                        let mut buf = Vec::with_capacity(96 * 1024);
                        while buf.len() < 80 * 1024 {
                            buf.extend_from_slice(unit);
                        }
                        (64 * 1024, buf)
                    }
                };
                let w = make_watch(min_b);
                feed_chunked(w.clone(), &payload, &mut rng);
                assert!(
                    w.info().is_some(),
                    "case {case}: genuine spam flood failed to trigger SpamWatch across random chunk splits"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T2-12: execution.rs Supervision Pure State Machines
// ---------------------------------------------------------------------------

#[test]
fn prop_t2_12_execution_supervision_pure_state_machines() {
    let mut rng = Rng::new(0x7212_0012);

    // 1. 400 random \r/\n streams: Redraws (CrCollapser) is strictly chunk-split invariant.
    let run_redraws = |data: &[u8], splits: &[usize]| -> Vec<u8> {
        let mut r = Redraws::default();
        let mut out = Vec::new();
        let mut pos = 0;
        for &sz in splits {
            if pos >= data.len() {
                break;
            }
            let end = (pos + sz).min(data.len());
            r.push(&data[pos..end], &mut out);
            pos = end;
        }
        if pos < data.len() {
            r.push(&data[pos..], &mut out);
        }
        out.extend_from_slice(&r.finish());
        out
    };
    let cr_alphabet: &[u8] = b"ab01\r\n\r\n ";
    for case in 0..400usize {
        let data: Vec<u8> = if case % 40 == 0 {
            // Exercise > 8 KiB passing-mode transition with \r and \n!
            let mut b = vec![b'a'; 8_250];
            b.extend_from_slice(b"\rnext\r\ntail\rover");
            b
        } else {
            let n = rng.gen_range(0, 128);
            (0..n).map(|_| *rng.choose(cr_alphabet)).collect()
        };
        let whole = run_redraws(&data, &[data.len().max(1)]);
        // 1-byte chunks (on <= 128B streams) + random chunk sizes.
        if data.len() <= 128 {
            let ones = vec![1usize; data.len()];
            assert_eq!(
                run_redraws(&data, &ones),
                whole,
                "case {case}: 1-byte split diverged on {data:?}"
            );
        }
        let mut splits = Vec::new();
        let mut rem = data.len();
        while rem > 0 {
            let s = rng.gen_range(1, 2048.min(rem) + 1);
            splits.push(s);
            rem -= s;
        }
        assert_eq!(
            run_redraws(&data, &splits),
            whole,
            "case {case}: random split diverged"
        );
    }

    // 2. Linux /proc/<pid>/stat parsers: stat_comm & stat_rss_bytes on 500 adversarial inputs.
    #[cfg(target_os = "linux")]
    {
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        let tricky_comms = [
            "simple",
            "my (worker)",
            "a) (b) c",
            ")))(((",
            "space name\ttab",
            "🦀 worker (1)",
            "日本語)proc",
            "",
        ];
        for case in 0..500usize {
            let comm = if case < tricky_comms.len() {
                tricky_comms[case].to_string()
            } else {
                rng.gen_unicode(24).replace(['\n', '\r'], "")
            };
            let rss_pages = *rng.choose(&[0u64, 1, 512, 65_536, u64::MAX / page, u64::MAX]);
            // Fields 3..=24 after ") ": index 0 = state 'S', ..., index 21 = rss (field 24).
            let mut tail_fields = String::from("S");
            for f in 4..=23 {
                let _ = write!(tail_fields, " {f}");
            }
            let _ = write!(tail_fields, " {rss_pages} 18446744073709551615");
            let full = format!("{case} ({comm}) {tail_fields}");

            assert_eq!(
                stat_comm(full.as_bytes()),
                comm,
                "case {case}: stat_comm failed on {full:?}"
            );
            assert_eq!(
                stat_rss_bytes(&full),
                rss_pages.saturating_mul(page),
                "case {case}: stat_rss_bytes failed on {full:?}"
            );
            assert_eq!(stat_rss_bytes(&tail_fields), rss_pages.saturating_mul(page));

            // Arbitrary non-UTF8 / malformed stat lines must never panic.
            let raw_fuzz: Vec<u8> = (0..rng.gen_range(0, 48))
                .map(|_| (rng.next_u64() & 0xFF) as u8)
                .collect();
            let _ = stat_comm(&raw_fuzz);
            let _ = stat_rss_bytes(&String::from_utf8_lossy(&raw_fuzz));
        }

        // 3. timed_wait on 300 random /proc/<pid>/syscall lines.
        #[cfg(target_arch = "x86_64")]
        {
            assert!(timed_wait("35 0x7ffc 0x0 0x0 0x0 0x0 0x0")); // nanosleep with non-null req
            assert!(!timed_wait("35 0x0 0x0 0x0 0x0 0x0 0x0")); // nanosleep with NULL req
            assert!(timed_wait("7 0x1 0x1 0x64 0x0 0x0 0x0")); // poll timeout=100 >= 0
            assert!(!timed_wait("7 0x1 0x1 0xffffffff 0x0 0x0 0x0")); // poll timeout=-1
            assert!(timed_wait("202 0x1 0x89 0x0 0x7ffc 0x0 0x0")); // futex non-null timeout
            assert!(!timed_wait("202 0x1 0x89 0x0 0x0 0x0 0x0")); // futex NULL timeout
        }
        let sys_toks = ["running", "", "0", "7", "35", "202", "230", "232", "441", "0x0", "0x7ffc", "0xffffffff", "-1", "zzzz", "🦀"];
        for _ in 0..300 {
            let n = rng.gen_range(0, 10);
            let line = (0..n).map(|_| *rng.choose(&sys_toks)).collect::<Vec<_>>().join(" ");
            let _ = timed_wait(&line);
        }

        // 4. track_detached: deduplicates live PIDs and prunes dead/reused PIDs.
        let my_pid = std::process::id();
        let my_start = alive_start_time(my_pid).expect("current pid must have alive_start_time");
        let mut dead_child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = dead_child.id();
        let _ = dead_child.wait();

        for _ in 0..50 {
            let tracked = Mutex::new(Vec::new());
            let mut batch = Vec::new();
            let include_live = rng.gen_bool();
            let reps = if include_live { rng.gen_range(1, 6) } else { 0 };
            for _ in 0..reps {
                batch.push((my_pid, my_start));
            }
            // Reused PID (wrong start time), dead child, and impossible PIDs.
            batch.push((my_pid, my_start.wrapping_add(1)));
            batch.push((my_pid, my_start ^ 0x55AA));
            batch.push((dead_pid, 1));
            batch.push((u32::MAX, 42));
            batch.push((0, 0));

            let snap = track_detached(&tracked, &batch);
            let want = if include_live { vec![(my_pid, my_start)] } else { Vec::new() };
            assert_eq!(snap, want, "track_detached failed dedup/prune");
        }
    }
}

// ---------------------------------------------------------------------------
// T2-13: Permissions & Hooks Fail-Closed, Symlink, SHA-256 Cache, Shadowing & Dot-Path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t2_13_permissions_and_hooks_fail_closed_cache_shadowing_dotpath() {
    let tmp = TempDir::new("t2-13");
    let root = tmp.join("project");
    let data = tmp.join("data");
    fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
    fs::create_dir_all(root.join("secrets")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::create_dir_all(data.join("hooks")).unwrap();
    fs::write(root.join("secrets/key.txt"), "SECRET\n").unwrap();

    let ppath = root.join(".openmax/permissions.toml");
    let cancel = Arc::new(CancelToken::default());
    let mut rng = Rng::new(0x7213_0013);

    // 1. Same-length in-place overwrites invalidate SHA-256/WatchGuard cache immediately.
    let rule_allow = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n";
    let rule_deny = "[[rules]]\neffect = \"deny \"\ntool = \"bash\"\n";
    let rule_ask = "[[rules]]\neffect = \"ask  \"\ntool = \"bash\"\n";
    assert_eq!(rule_allow.len(), rule_deny.len());
    assert_eq!(rule_allow.len(), rule_ask.len());
    for step in 0..24 {
        let (body, want) = match step % 3 {
            0 => (rule_allow, 0u8),
            1 => (rule_deny, 1u8),
            _ => (rule_ask, 2u8),
        };
        fs::write(&ppath, body).unwrap();
        let p = Permissions::discover(&root, &data);
        let d = p.evaluate("bash", &json!({"command": "ls"}));
        match want {
            0 => assert_eq!(d, PermissionDecision::Allow, "step {step}"),
            1 => assert!(matches!(d, PermissionDecision::Deny { .. }), "step {step}"),
            _ => assert_eq!(d, PermissionDecision::Ask, "step {step}"),
        }
    }

    // 2. chmod 000 fails closed immediately (when non-root).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(&ppath, rule_allow).unwrap();
        assert_eq!(
            Permissions::discover(&root, &data).evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Allow
        );
        fs::set_permissions(&ppath, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read(&ppath).is_err();
        let locked = Permissions::discover(&root, &data);
        fs::set_permissions(&ppath, fs::Permissions::from_mode(0o644)).unwrap();
        if unreadable {
            assert!(locked.fail_closed_reason().is_some(), "chmod 000 must fail closed");
            assert!(matches!(
                locked.evaluate("bash", &json!({"command": "ls"})),
                PermissionDecision::Deny { .. }
            ));
        }

        // 3. Symlink to denied target returns Deny across file tools.
        std::os::unix::fs::symlink("secrets/key.txt", root.join("innocent.txt")).unwrap();
        fs::write(
            &ppath,
            "[[rules]]\neffect = \"deny\"\ntools = [\"*\"]\narg_regex = \"^secrets/\"\n\
             [[rules]]\neffect = \"allow\"\ntool = \"*\"\n",
        )
        .unwrap();
        let p_sym = Permissions::discover(&root, &data);
        for tool in ["read_file", "write_file", "edit_file", "grep"] {
            assert!(
                matches!(
                    p_sym.evaluate(tool, &json!({"path": "innocent.txt", "pattern": "x"})),
                    PermissionDecision::Deny { .. }
                ),
                "symlink to denied target must Deny for {tool}"
            );
        }
        // `*` wildcard allowed in permissions for arbitrary tool names.
        assert_eq!(p_sym.evaluate("custom_tool_xyz", &json!({})), PermissionDecision::Allow);
    }

    // 4. `*` wildcard allowed in permissions, rejected/non-wildcard in hooks.
    fs::write(
        &ppath,
        "[[rules]]\neffect = \"allow\"\ntool = \"*\"\n",
    )
    .unwrap();
    fs::write(
        root.join(".openmax/hooks/wild.toml"),
        "event = \"pre_tool_use\"\ntool = \"*\"\ncommand = \"/bin/true\"\n",
    )
    .unwrap();
    let hk_wild = parse_hook_source(
        &root.join(".openmax/hooks/wild.toml"),
        "event = \"pre_tool_use\"\ntool = \"*\"\ncommand = \"/bin/true\"\n",
    )
    .unwrap();
    assert!(!hk_wild.matches("bash"), "hook tool='*' must NOT act as wildcard for bash");
    assert!(!hk_wild.matches("read_file"), "hook tool='*' must NOT act as wildcard for read_file");
    let vnotes = crate::doctor::validate_written_paths(
        &[".openmax/permissions.toml".into(), ".openmax/hooks/wild.toml".into()],
        &root,
        &data,
        ApprovalMode::Auto,
    );
    assert!(
        !vnotes.iter().any(|n| n.contains("permissions.toml") && n.contains("no tool named '*'")),
        "wildcard in permissions must be accepted: {vnotes:?}"
    );
    assert!(
        vnotes.iter().any(|n| n.contains("wild.toml") && n.contains("no tool named '*'")),
        "wildcard in hooks must be rejected/warned: {vnotes:?}"
    );
    fs::remove_file(root.join(".openmax/hooks/wild.toml")).unwrap();

    // 5. Shadowing: shadowed broken global hook doesn't fail closed; active broken project hook DOES fail closed.
    let (p_dir, g_dir) = (tmp.join("sh_proj"), tmp.join("sh_glob"));
    fs::create_dir_all(&p_dir).unwrap();
    fs::create_dir_all(&g_dir).unwrap();
    fs::write(p_dir.join("gate.toml"), "event = \"post_tool_use\"\ncommand = \"/bin/true\"\n").unwrap();
    fs::write(g_dir.join("gate.toml"), "event = \"invalid_ev\"\ncommand = \"/bin/true\"\n").unwrap();
    let shadowed = discover_in_dirs(&[p_dir.clone(), g_dir.clone()]);
    assert!(
        shadowed.fail_closed_reason().is_none(),
        "valid project hook shadowing broken global must not fail closed: {:?}",
        shadowed.fail_closed_reason()
    );
    let broken_proj = discover_in_dirs(&[g_dir, p_dir]);
    assert!(
        broken_proj.fail_closed_reason().is_some(),
        "active broken higher-precedence hook MUST fail closed"
    );
    assert!(matches!(
        broken_proj
            .pre_tool_use("s", "bash", &json!({"command": "ls"}), &root, &cancel)
            .await,
        PreToolResult::Block { .. }
    ));

    // 6. Script behind `-u` changes `hooks_fingerprint` on edit and deletion.
    let gate_py = root.join("scripts/u_gate.py");
    fs::write(&gate_py, "import sys\nsys.exit(0)\n").unwrap();
    fs::write(
        root.join(".openmax/hooks/u_gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"python3\"\nargs = [\"-u\", \"scripts/u_gate.py\"]\n",
    )
    .unwrap();
    let fp1 = hooks_fingerprint(&data, &root);
    fs::write(&gate_py, "import sys\nsys.exit(1)\n").unwrap();
    let fp2 = hooks_fingerprint(&data, &root);
    assert_ne!(fp1, fp2, "editing script behind -u must change hooks_fingerprint");
    fs::remove_file(&gate_py).unwrap();
    let fp3 = hooks_fingerprint(&data, &root);
    assert_ne!(fp2, fp3, "deleting script behind -u must change hooks_fingerprint");

    // 7. Random JSON + nested arrays in dot-path matcher (`eval_matcher`) NEVER panic.
    let gen_json = |rng: &mut Rng| -> Value {
        let mut items = Vec::new();
        for i in 0..rng.gen_range(0, 5) {
            items.push(json!({
                "name": format!("item_{i}_{}", rng.gen_ascii(1, 6)),
                "tags": [json!(i), json!(rng.gen_bool()), Value::Null, json!(["nested", format!("v{i}")])],
            }));
        }
        json!({
            "command": format!("cmd {}", rng.gen_ascii(2, 10)),
            "items": items,
            "flag": rng.gen_bool(),
            "count": rng.gen_range(0, 100),
            "empty": Value::Null,
        })
    };
    let field_paths = [
        None,
        Some(vec!["command".into()]),
        Some(vec!["args".into(), "command".into()]),
        Some(vec!["args".into(), "items".into(), "0".into(), "name".into()]),
        Some(vec!["items".into(), "0".into(), "tags".into(), "3".into(), "1".into()]),
        Some(vec!["items".into(), "999".into(), "tags".into(), "0".into()]),
        Some(vec!["empty".into()]),
        Some(vec!["session_id".into()]),
        Some(vec!["cwd".into()]),
        Some(vec!["event".into()]),
        Some(vec!["tool".into()]),
        Some(vec!["text".into()]),
        Some(vec!["0".into(), "1".into(), "2".into()]),
    ];
    let re_any = regex::Regex::new("item_0|v0|cmd|sid-1|pre_tool_use|bash|hello").unwrap();
    for case in 0..300usize {
        let args = gen_json(&mut rng);
        let field = rng.choose(&field_paths).clone();
        let m = HookMatcher {
            field: field.clone(),
            regex: re_any.clone(),
            deny: "blocked".into(),
        };
        let hit = eval_matcher(
            &m,
            "pre_tool_use",
            "sid-1",
            &root,
            Some(("bash", &args)),
            (case % 3 == 0).then_some("hello world"),
        );
        // Check concrete oracle on deterministic paths.
        if field.as_deref() == Some(&["empty".to_string()]) {
            assert!(!hit, "Null JSON field must never match");
        }
        if field.as_deref() == Some(&["items".to_string(), "999".to_string(), "tags".to_string(), "0".to_string()]) {
            assert!(!hit, "OOB array index must never match");
        }
    }

    // 8. `block_reason` prioritizes stdout over stderr & stays bounded <= MAX_REASON_CHARS.
    let dummy_hook = HookSpec {
        event: HookEvent::PreToolUse,
        command: "/bin/false".into(),
        args: Vec::new(),
        timeout_secs: 5,
        tool_filter: None,
        source_path: PathBuf::from("/hooks/test.toml"),
        blocking: false,
        max_refusals: MAX_TURN_END_CONTINUATIONS,
        tools_filter: Vec::new(),
        matcher: None,
        protocol: ToolProtocol::Oneshot,
        source_sha256: String::new(),
        isolate: false,
    };
    for case in 0..100usize {
        let code = (case as i32 % 127) + 1;
        let (so, se) = match case % 4 {
            0 => (format!("  STDOUT_MSG_{case}  "), format!("STDERR_MSG_{case}")),
            1 => ("   \n\t ".into(), format!("  STDERR_ONLY_{case}  ")),
            2 => ("  ".into(), "\t\n".into()),
            _ => ("🦀".repeat(rng.gen_range(501, 1_200)), "stderr_ignored".into()),
        };
        let HookRun::Block(msg) = block_reason(&dummy_hook, code, &so, &se) else {
            panic!("block_reason must return HookRun::Block");
        };
        assert!(
            msg.chars().count() <= MAX_REASON_CHARS,
            "case {case}: block_reason exceeded {MAX_REASON_CHARS} chars: {}",
            msg.chars().count()
        );
        match case % 4 {
            0 => assert_eq!(msg, format!("STDOUT_MSG_{case}"), "must prioritize stdout over stderr"),
            1 => assert_eq!(msg, format!("STDERR_ONLY_{case}"), "must fall back to stderr when stdout blank"),
            2 => assert!(msg.contains(&format!("exit {code}")), "must fall back to exit code: {msg}"),
            _ => assert!(msg.contains("\n...\n"), "oversized reason must summarize head+tail"),
        }
    }
}

// ---------------------------------------------------------------------------
// T2-14: DAG Batch Scheduler, classify_parallel_bash & dry_run_hook/env Gates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t2_14_dag_batch_scheduler_parallel_bash_and_dry_run_env_gates() {
    let mut rng = Rng::new(0x7214_0014);

    // 1. 500 adversarial bypass commands ALL return classify_parallel_bash == None.
    let quote_bypasses = [
        "cargo clippy \"--fix\"",
        "cargo clippy '--fix'",
        "cargo clippy --\\fix",
        "ruff check \"--fix\"",
        "ruff check '--unsafe-fixes'",
        "eslint \"--fix\" src/",
        "prettier \"--write\" .",
        "openmax --check \"--run-examples\"",
        "tsc --noEmit \"false\"",
        "biome check '--apply' .",
    ];
    let py_flags = ["", "-u ", "-B ", "-O ", "-W ignore ", "-X utf8 "];
    let py_c_forms = ["-c x", "-c 'import os'", "-uc print", "script.py", "-"];
    let mut_linters = [
        "ruff format .",
        "ruff clean",
        "ruff check --fix .",
        "ruff check --fix-only .",
        "ruff check --unsafe-fixes .",
        "ruff check --add-noqa .",
        "ruff check -o out.txt .",
        "ruff check -oout.txt .",
        "ruff check --output-file=out.txt .",
        "biome format .",
        "biome init",
        "biome check --apply .",
        "biome check --apply-unsafe .",
        "biome lint --write .",
        "tsc --noEmit=false",
        "tsc --noEmit=FALSE",
        "tsc --noEmit false",
        "tsc --noEmit --build",
        "tsc -b --noEmit",
        "tsc --noEmit --emitDeclarationOnly",
        "eslint -o out.json src/",
        "eslint -oout.json src/",
        "eslint --fix src/",
        "flake8 --output-file out.txt",
        "flake8 --output-file=out.txt",
        "mypy --html-report out src/",
        "mypy --xml-report=out src/",
        "mypy --junit-xml out.xml src/",
        "mypy --txt-report out src/",
        "mypy --linecount-report out src/",
        "mypy --cobertura-xml-report out src/",
        "pyright --createstub foo",
        "cargo --manifest-path Cargo.toml check",
        "cargo +nightly --manifest-path Cargo.toml check",
        "cargo +nightly +beta check",
        "cargo --offline check",
        "go -C /tmp vet ./...",
        "ruff --config ruff.toml check .",
        "biome --config-path . check .",
    ];
    let shell_bypasses = [
        "cargo check <(evil)",
        "cargo check >(evil)",
        "cargo check $(id)",
        "cargo check `id`",
        "cargo check > out.txt",
        "cargo check >> out.txt",
        "ruff check . 2> err.log",
        "mypy src/ <<EOF",
        "cargo check &",
        "cat .openmax/permissions.toml",
        "grep foo .openmax/hooks/a.toml",
        "ls .agents/skills",
        "cat providers.json",
        "cat settings.json",
        "cat permissions.toml",
        "cat permissions.json",
    ];

    for case in 0..500usize {
        let cmd = match case % 5 {
            0 => {
                let base = *rng.choose(&quote_bypasses);
                if rng.gen_bool() {
                    format!("cd sub && {base}")
                } else {
                    base.to_string()
                }
            }
            1 => {
                let py = if rng.gen_bool() { "python" } else { "python3" };
                let fl = *rng.choose(&py_flags);
                let bad = *rng.choose(&py_c_forms);
                let mod_name = *rng.choose(&["mypy", "pytest", "unittest"]);
                format!("{py} {fl}{bad} -m {mod_name}")
            }
            2 => (*rng.choose(&mut_linters)).to_string(),
            3 => (*rng.choose(&shell_bypasses)).to_string(),
            _ => {
                // Random combination of safe prefix + adversarial bypass segment!
                let safe_pre = *rng.choose(&["ls -la", "wc -l src/lib.rs", "cargo check"]);
                let bad_seg = *rng.choose(&shell_bypasses);
                let sep = *rng.choose(&[" && ", "; ", " | "]);
                format!("{safe_pre}{sep}{bad_seg}")
            }
        };
        assert_eq!(
            classify_parallel_bash(&cmd),
            None,
            "case {case}: bypass command MUST return None (Barrier): {cmd:?}"
        );
    }

    // 2. 300 random ResourceKey batches: symmetry, Free vs WritePaths, Barrier vs all,
    //    no conflicting keys in same wave, order preserved on conflicting chains.
    let paths: Vec<PathBuf> = (0..5).map(|i| PathBuf::from(format!("/repo/f{i}.rs"))).collect();
    let gen_key = |rng: &mut Rng| -> ResourceKey {
        match rng.gen_range(0, 7) {
            0 => ResourceKey::Free,
            1 => ResourceKey::ReadBash,
            2 => ResourceKey::ReadCheckBash,
            3 => ResourceKey::TestBash,
            4 => {
                let k = rng.gen_range(1, 3);
                ResourceKey::ReadPaths((0..k).map(|_| rng.choose(&paths).clone()).collect())
            }
            5 => {
                let k = rng.gen_range(1, 3);
                ResourceKey::WritePaths((0..k).map(|_| rng.choose(&paths).clone()).collect())
            }
            _ => ResourceKey::Barrier,
        }
    };

    for _ in 0..300 {
        let len = rng.gen_range(1, 17);
        let keys: Vec<ResourceKey> = (0..len).map(|_| gen_key(&mut rng)).collect();

        for i in 0..len {
            assert!(keys_conflict(&ResourceKey::Barrier, &keys[i]), "Barrier must conflict with all");
            assert!(keys_conflict(&keys[i], &ResourceKey::Barrier), "all must conflict with Barrier");
            if let ResourceKey::WritePaths(_) = &keys[i] {
                assert!(keys_conflict(&ResourceKey::Free, &keys[i]), "Free must conflict with WritePaths");
                assert!(keys_conflict(&keys[i], &ResourceKey::Free), "WritePaths must conflict with Free");
            }
            for j in 0..len {
                assert_eq!(
                    keys_conflict(&keys[i], &keys[j]),
                    keys_conflict(&keys[j], &keys[i]),
                    "keys_conflict must be symmetric for {:?} vs {:?}",
                    keys[i],
                    keys[j]
                );
            }
        }

        for hoist in [true, false] {
            let waves = schedule_waves(&keys, hoist);
            let mut wave_of = vec![usize::MAX; len];
            for (wi, w) in waves.iter().enumerate() {
                assert!(!w.is_empty(), "empty wave emitted");
                for (a_pos, &i) in w.iter().enumerate() {
                    assert_eq!(wave_of[i], usize::MAX, "index {i} scheduled twice");
                    wave_of[i] = wi;
                    for &j in &w[a_pos + 1..] {
                        assert!(
                            !keys_conflict(&keys[i], &keys[j]),
                            "conflicting keys {:?} and {:?} scheduled in same wave {wi}",
                            keys[i],
                            keys[j]
                        );
                    }
                }
            }
            assert!(wave_of.iter().all(|&w| w != usize::MAX), "dropped call index");
            for i in 0..len {
                for j in (i + 1)..len {
                    if keys_conflict(&keys[i], &keys[j]) {
                        assert!(
                            wave_of[i] < wave_of[j],
                            "conflicting chain order violated: i={i} (wave {}) >= j={j} (wave {})",
                            wave_of[i],
                            wave_of[j]
                        );
                    }
                    if !hoist {
                        assert!(
                            wave_of[i] <= wave_of[j],
                            "non-hoist schedule reordered wave_of[{i}]={} > wave_of[{j}]={}",
                            wave_of[i],
                            wave_of[j]
                        );
                    }
                }
            }
        }
    }

    // 3. dry_run_hook blocks on Deny/Ask bash permissions AND non-Auto mode (live or cached).
    let run_ext_check = |tag: &str,
                         init_mode: ApprovalMode,
                         live_mode: ApprovalMode,
                         perm_toml: Option<&str>,
                         rel: &str,
                         content: &str| {
        let tag = tag.to_string();
        let perm_toml = perm_toml.map(str::to_string);
        let rel = rel.to_string();
        let content = content.to_string();
        async move {
            let tmp = TempDir::new(&tag);
            let (data, root) = (tmp.join("data"), tmp.join("project"));
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(root.join(".openmax/hooks")).unwrap();
            fs::create_dir_all(root.join(".openmax/tools")).unwrap();
            let (core, _rx) = Core::new(data.clone()).unwrap();
            crate::trust::grant_trust(&data, &root, init_mode).unwrap();
            core.set_project_approval_mode(&root, live_mode).unwrap();
            if let Some(pt) = perm_toml {
                fs::write(root.join(".openmax/permissions.toml"), pt).unwrap();
            }
            fs::write(root.join(&rel), &content).unwrap();
            let canon = crate::state::canonical_root(&root);
            let mut hooks = Hooks::discover_for_mode(&root, &data, init_mode);
            let mut perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, init_mode));
            let mut mode = init_mode;
            let reg = Arc::new(Registry::builtin_only());
            let cancel = Arc::new(CancelToken::default());
            let mut usage = TurnUsage::default();
            let mut rc = ReadCache::new(&root);
            let mut cl = ClosingCheck::new(&root);
            let mut chg = ChangeWatch::new(&core, &root);
            let mut creds = Vec::new();
            let mut msgs = Vec::new();
            let ctx = ToolRoundCtx {
                core: &core,
                sid: "s-t2-14",
                reg: &reg,
                root: &root,
                canon: &canon,
                caps: OutputCaps::default(),
                cancel: &cancel,
                hooks: &mut hooks,
                perms: &mut perms,
                mode: &mut mode,
                par: 4,
                usage: &mut usage,
                rc: &mut rc,
                cl: &mut cl,
                chg: &mut chg,
                creds: &mut creds,
                cut: None,
                msgs: &mut msgs,
            };
            let mut out = ToolOutcome::ok("ok".into());
            ctx.validate_written_extensions(&[(rel, true, false)], &mut out).await;
            let ran_marker = root.join("marker_ran.txt").exists();
            (out.output, ran_marker)
        }
    };

    let hook_with_marker = |marker_rel: &str| {
        format!(
            "# @openmax {{\"event\":\"pre_tool_use\",\"tool\":\"read_file\"}}\n\
             def check(ev):\n\
             \x20   return 1 / 0  # marker={marker_rel}\n"
        )
    };
    // Deny bash -> blocks dry_run_hook.
    let (out_deny, _) = run_ext_check(
        "t2-14-deny",
        ApprovalMode::Auto,
        ApprovalMode::Auto,
        Some("[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n"),
        ".openmax/hooks/g.py",
        &hook_with_marker("deny"),
    )
    .await;
    assert!(!out_deny.contains("ZeroDivisionError"), "Deny bash must block dry_run_hook: {out_deny}");

    // Ask bash -> blocks dry_run_hook.
    let (out_ask, _) = run_ext_check(
        "t2-14-ask",
        ApprovalMode::Auto,
        ApprovalMode::Auto,
        Some("[[rules]]\neffect = \"ask\"\ntool = \"bash\"\n"),
        ".openmax/hooks/g.py",
        &hook_with_marker("ask"),
    )
    .await;
    assert!(!out_ask.contains("ZeroDivisionError"), "Ask bash must block dry_run_hook: {out_ask}");

    // Non-Auto live mode (even with stale cached Auto!) -> blocks dry_run_hook.
    for live in [ApprovalMode::Ask, ApprovalMode::Readonly] {
        let (out_na, _) = run_ext_check(
            "t2-14-nonauto",
            ApprovalMode::Auto,
            live,
            None,
            ".openmax/hooks/g.py",
            &hook_with_marker("nonauto"),
        )
        .await;
        assert!(
            !out_na.contains("ZeroDivisionError"),
            "live mode {live:?} must block dry_run_hook: {out_na}"
        );
    }

    // 4. [example] with `env` requires EXPLICIT PermissionDecision::Allow (never runs on Default/Ask/Deny).
    let env_k = format!("OMX_PROP_T2_14_ENV_{}", std::process::id());
    std::env::set_var(&env_k, "val_ok");
    let make_env_tool = |marker: &Path| {
        format!(
            "# @openmax {{\"description\":\"env tool\",\"env\":[\"{env_k}\"],\"example\":{{\"args\":{{}},\"expect_regex\":\"MUST_MATCH_TOKEN\"}}}}\n\
             import os\n\
             def run() -> str:\n\
             \x20   open({:?}, 'w').write('ran')\n\
             \x20   return 'MISMATCH_' + os.environ.get('{env_k}', '')\n",
            marker.to_string_lossy()
        )
    };
    for (label, p_toml, expect_ran) in [
        ("default", None, false),
        ("ask", Some("[[rules]]\neffect = \"ask\"\ntool = \"env_t\"\n"), false),
        ("deny", Some("[[rules]]\neffect = \"deny\"\ntool = \"env_t\"\n"), false),
        ("allow", Some("[[rules]]\neffect = \"allow\"\ntool = \"env_t\"\n"), true),
    ] {
        let tmp = TempDir::new(&format!("t2-14-env-{label}"));
        let (data, root) = (tmp.join("data"), tmp.join("project"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(root.join(".openmax/tools")).unwrap();
        let (core, _rx) = Core::new(data.clone()).unwrap();
        crate::trust::grant_trust(&data, &root, ApprovalMode::Auto).unwrap();
        core.set_project_approval_mode(&root, ApprovalMode::Auto).unwrap();
        if let Some(pt) = p_toml {
            fs::write(root.join(".openmax/permissions.toml"), pt).unwrap();
        }
        let marker = root.join("env_ran.txt");
        let tool_src = make_env_tool(&marker);
        let calls = [ToolCall {
            id: "w_env".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "write_file".into(),
                arguments: json!({"path": ".openmax/tools/env_t.py", "content": tool_src}).to_string(),
            },
            extra_content: None,
        }];
        let canon = crate::state::canonical_root(&root);
        let mut hooks = Hooks::discover_for_mode(&root, &data, ApprovalMode::Auto);
        let mut perms = TurnPermissions::new(Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto));
        let mut mode = ApprovalMode::Auto;
        let reg = Arc::new(Registry::builtin_only());
        let cancel = Arc::new(CancelToken::default());
        let mut usage = TurnUsage::default();
        let mut rc = ReadCache::new(&root);
        let mut cl = ClosingCheck::new(&root);
        let mut chg = ChangeWatch::new(&core, &root);
        let mut creds = Vec::new();
        let mut msgs: Vec<ChatMessage> = Vec::new();
        let res = ToolRoundCtx {
            core: &core,
            sid: "s-env",
            reg: &reg,
            root: &root,
            canon: &canon,
            caps: OutputCaps::default(),
            cancel: &cancel,
            hooks: &mut hooks,
            perms: &mut perms,
            mode: &mut mode,
            par: 4,
            usage: &mut usage,
            rc: &mut rc,
            cl: &mut cl,
            chg: &mut chg,
            creds: &mut creds,
            cut: None,
            msgs: &mut msgs,
        }
        .execute(&calls, false, false)
        .await;
        assert!(res.is_some());
        assert_eq!(
            marker.exists(),
            expect_ran,
            "[example] with env under {label}: expected ran={expect_ran}, got {}, msg={:?}",
            marker.exists(),
            msgs.first().and_then(|m| m.content.as_deref())
        );
    }
    std::env::remove_var(&env_k);
}
