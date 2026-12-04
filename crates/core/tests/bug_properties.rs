//! Deterministic, zero-dependency property-based regression suite for Open Max's
//! historical bug classes.
//!
//! Each property runs a SplitMix64 PRNG over generated + adversarial inputs and
//! shrinks any counterexample before panicking, so fixed bug classes cannot
//! silently regress.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use open_max_core::client::{self, ChatClient, StreamDelta};
use open_max_core::permissions::{PermissionDecision, Permissions, TurnPermissions};
use open_max_core::state::{CancelToken, Core};
use open_max_core::text;
use open_max_core::tools::{self, OutputCaps};
use open_max_core::types::{AgentEvent, ChatMessage};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG + Delta-Debugging Shrinkers
// ---------------------------------------------------------------------------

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

    fn gen_unicode(&mut self, max_chars: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '\0', '\x1b', '\u{0085}',
            '\u{2028}', '\u{2029}', '/', '\\', '.', '"', '\'', '|', '&', ';',
            '>', '<', '$', 'é', 'Ω', 'Ж', '中', '日', '…', '\u{0301}',
            '\u{200D}', '🦀', '🧪', '👩', '🚀',
        ];
        let len = self.gen_range(0, max_chars + 1);
        let mut out = String::with_capacity(len * 2);
        for _ in 0..len {
            out.push(*self.choose(ALPHABET));
        }
        out
    }

    fn gen_ascii_ident(&mut self, min_len: usize, max_len: usize) -> String {
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_-";
        let len = self.gen_range(min_len, max_len + 1);
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            out.push(*self.choose(CHARS) as char);
        }
        out
    }
}

/// Shrink a failing string on valid char boundaries until no single-char
/// deletion or half-slice still triggers `fails`.
fn shrink_string(input: &str, fails: impl Fn(&str) -> bool) -> String {
    let mut best = input.to_string();
    loop {
        let chars: Vec<char> = best.chars().collect();
        if chars.is_empty() {
            return best;
        }
        let mut improved = false;
        // Try halves first for O(log n) reduction on long inputs.
        if chars.len() >= 4 {
            let mid = chars.len() / 2;
            let left: String = chars[..mid].iter().collect();
            if fails(&left) {
                best = left;
                continue;
            }
            let right: String = chars[mid..].iter().collect();
            if fails(&right) {
                best = right;
                continue;
            }
        }
        for i in 0..chars.len() {
            let cand: String = chars
                .iter()
                .enumerate()
                .filter_map(|(idx, &c)| (idx != i).then_some(c))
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

/// Shrink a failing slice of items until no element removal still triggers `fails`.
fn shrink_vec<T: Clone>(input: &[T], fails: impl Fn(&[T]) -> bool) -> Vec<T> {
    let mut best = input.to_vec();
    loop {
        if best.len() <= 1 {
            return best;
        }
        let mut improved = false;
        for i in 0..best.len() {
            let mut cand = best.clone();
            cand.remove(i);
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

fn temp_sandbox(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omx-proptest-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

// ---------------------------------------------------------------------------
// 1. UTF-8 Char-Boundary Truncation & One-Line Neutralization Properties
// ---------------------------------------------------------------------------

#[test]
fn prop_utf8_truncate_and_one_line_invariants() {
    let mut rng = Rng::new(0x5EED_0001);

    let check_truncate = |s: &str, max: usize| -> Result<(), String> {
        let out = client::truncate(s, max);
        if s.len() <= max {
            if out != s {
                return Err(format!("expected identity for len={} <= max={max}", s.len()));
            }
            return Ok(());
        }
        let Some(prefix) = out.strip_suffix('…') else {
            return Err(format!("truncated output missing ellipsis: {out:?}"));
        };
        if !s.starts_with(prefix) {
            return Err(format!("truncated prefix {prefix:?} is not a prefix of input"));
        }
        if prefix.len() > max {
            return Err(format!("prefix len {} > max {max}", prefix.len()));
        }
        // Tightness: advancing by one more char from prefix must exceed `max`.
        if let Some(next_ch) = s[prefix.len()..].chars().next() {
            if prefix.len() + next_ch.len_utf8() <= max {
                return Err(format!(
                    "not tightest char boundary: prefix={} + next={} <= max={max}",
                    prefix.len(),
                    next_ch.len_utf8()
                ));
            }
        }
        if out.len() > max.saturating_add('…'.len_utf8()) {
            return Err(format!("output len {} > max + 3", out.len()));
        }
        Ok(())
    };

    let check_one_line = |s: &str| -> Result<(), String> {
        let out = text::one_line(s);
        if out.chars().count() != s.chars().count() {
            return Err(format!(
                "char count changed: {} -> {}",
                s.chars().count(),
                out.chars().count()
            ));
        }
        if out.chars().any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}') {
            return Err(format!("control or line-separator survived: {out:?}"));
        }
        if text::one_line(&out) != out {
            return Err(format!("one_line is not idempotent on {out:?}"));
        }
        Ok(())
    };

    // Adversarial edge cases: empty, single 4-byte char, huge string, all controls.
    let adversarial = [
        "",
        "a",
        "é",
        "中",
        "🦀",
        "🦀🧪👩\u{200D}🚀",
        "\n\r\t\0\x1b[31m\u{0085}\u{2028}\u{2029}",
        &"🦀".repeat(4096),
    ];
    for s in adversarial {
        for max in [0, 1, 2, 3, 4, 5, 7, 16, s.len().saturating_sub(1), s.len(), s.len() + 1] {
            if let Err(msg) = check_truncate(s, max) {
                let shrunk = shrink_string(s, |cand| check_truncate(cand, max).is_err());
                panic!("truncate invariant failed (max={max}): {msg}; shrunk={shrunk:?}");
            }
        }
        if let Err(msg) = check_one_line(s) {
            let shrunk = shrink_string(s, |cand| check_one_line(cand).is_err());
            panic!("one_line invariant failed: {msg}; shrunk={shrunk:?}");
        }
    }

    // 1,000 generated random Unicode strings with random byte budgets.
    for _ in 0..1_000 {
        let s = rng.gen_unicode(96);
        let max = if rng.gen_bool() {
            rng.gen_range(0, 12)
        } else {
            rng.gen_range(0, s.len() + 8)
        };
        if let Err(msg) = check_truncate(&s, max) {
            let shrunk = shrink_string(&s, |cand| check_truncate(cand, max).is_err());
            panic!("truncate invariant failed (max={max}): {msg}; shrunk={shrunk:?}");
        }
        if let Err(msg) = check_one_line(&s) {
            let shrunk = shrink_string(&s, |cand| check_one_line(cand).is_err());
            panic!("one_line invariant failed: {msg}; shrunk={shrunk:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Path & Symlink Confinement + FIFO / Trailing-Slash Properties
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_tools_path_confinement_and_special_files() {
    let base = temp_sandbox("confinement");
    let root = base.join("project");
    let outside = base.join("outside");
    let data = base.join("data");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&data).unwrap();

    std::fs::write(outside.join("secret.txt"), "TOP_SECRET_OUTSIDE\n").unwrap();
    std::fs::write(root.join("inside.txt"), "hello\n").unwrap();
    std::fs::write(root.join("sub/file with spaces & 🦀.txt"), "unicode ok\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.join("secret.txt"), root.join("escape_link")).unwrap();
        symlink(outside.join("does_not_exist.txt"), root.join("dangling_escape")).unwrap();
        symlink(&outside, root.join("escape_dir")).unwrap();
        symlink(root.join("loop_b"), root.join("loop_a")).unwrap();
        symlink(root.join("loop_a"), root.join("loop_b")).unwrap();
        // Named pipe (FIFO) — read_file must reject without blocking!
        let fifo = root.join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo available on unix");
        assert!(status.success());
    }

    let caps = OutputCaps::default();
    let cancel = Arc::new(CancelToken::default());
    let mut rng = Rng::new(0x5EED_0002);

    // Every generated escape path must be rejected by write_file, edit_file, list_dir, glob, grep.
    let escape_templates = [
        "../outside/secret.txt",
        "sub/../../outside/secret.txt",
        "./sub/../../../outside/new.txt",
        "escape_link",
        "dangling_escape",
        "escape_dir/new_file.txt",
        "escape_dir/nested/deep.txt",
        "loop_a",
        "inside.txt/",
        "inside.txt/.",
        "inside.txt/child",
    ];
    for &path in &escape_templates {
        let w = tools::execute(
            "write_file",
            &json!({ "path": path, "content": "pwned" }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!w.ok, "write_file must reject {path:?}, got: {}", w.output);

        let e = tools::execute(
            "edit_file",
            &json!({ "path": path, "old_string": "TOP", "new_string": "BOT" }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!e.ok, "edit_file must reject {path:?}, got: {}", e.output);
    }

    // 120 randomly composed traversal paths with variable `..` depth and whitespace.
    for _ in 0..120 {
        let up = rng.gen_range(1, 6);
        let pad_l = if rng.gen_bool() { " " } else { "" };
        let pad_r = if rng.gen_bool() { " " } else { "" };
        let prefix = if rng.gen_bool() { "sub/" } else { "" };
        let dots = "../".repeat(up + usize::from(!prefix.is_empty()));
        let leaf = rng.gen_ascii_ident(2, 10);
        let rel = format!("{pad_l}{prefix}{dots}outside/{leaf}.txt{pad_r}");
        let w = tools::execute(
            "write_file",
            &json!({ "path": rel, "content": "escaped" }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!w.ok, "write_file escaped via {rel:?}: {}", w.output);
    }

    // Verify outside/secret.txt was never modified and no stray files were created in outside/.
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "TOP_SECRET_OUTSIDE\n"
    );
    let outside_entries: Vec<_> = std::fs::read_dir(&outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(outside_entries.len(), 1, "unexpected files written outside root: {outside_entries:?}");

    // Weird unicode/space filename inside root works cleanly.
    let ok_read = tools::execute(
        "read_file",
        &json!({ "path": "sub/file with spaces & 🦀.txt" }),
        &data,
        &root,
        caps,
        Arc::clone(&cancel),
    )
    .await;
    assert!(ok_read.ok && ok_read.output.contains("unicode ok"), "{}", ok_read.output);

    // FIFO read must fail fast (< 2s) and never hang.
    #[cfg(unix)]
    {
        let fifo_res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tools::execute(
                "read_file",
                &json!({ "path": "pipe.fifo" }),
                &data,
                &root,
                caps,
                Arc::clone(&cancel),
            ),
        )
        .await
        .expect("read_file on FIFO must not hang");
        assert!(!fifo_res.ok, "read_file on FIFO must error: {}", fifo_res.output);
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 3. edit_file Exact / Multi-Hunk / Overlap / CRLF / Rollback & Permissions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_edit_file_atomicity_crlf_overlap_and_permissions() {
    let base = temp_sandbox("edit-props");
    let root = base.join("project");
    let data = base.join("data");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let caps = OutputCaps::default();
    let cancel = Arc::new(CancelToken::default());
    let mut rng = Rng::new(0x5EED_0003);

    // Property A: 60 randomized multi-hunk edits across LF & CRLF files preserve
    // exact expected text, line-ending style, and Unix permission bits.
    let modes = [0o644u32, 0o600, 0o755, 0o640];
    for case in 0..60 {
        let crlf = rng.gen_bool();
        let eol = if crlf { "\r\n" } else { "\n" };
        let line_count = rng.gen_range(6, 16);
        let mut lines: Vec<String> = (0..line_count)
            .map(|i| format!("line_{case}_{i}_token_{}", rng.gen_ascii_ident(3, 8)))
            .collect();
        let orig = format!("{}{eol}", lines.join(eol));
        let rel = format!("f_{case}.txt");
        let full = root.join(&rel);
        std::fs::write(&full, &orig).unwrap();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            let m = *rng.choose(&modes);
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(m)).unwrap();
            m
        };

        // Pick 2 non-overlapping line indices to edit with LF-only edit strings
        // (even on CRLF files!).
        let i1 = rng.gen_range(0, line_count / 2);
        let i2 = rng.gen_range(line_count / 2, line_count);
        let old1 = lines[i1].clone();
        let new1 = format!("REPLACED_A_{case}_🦀");
        let old2 = lines[i2].clone();
        let new2 = format!("REPLACED_B_{case}_é");
        lines[i1] = new1.clone();
        lines[i2] = new2.clone();
        let expected = format!("{}{eol}", lines.join(eol));

        let res = tools::execute(
            "edit_file",
            &json!({
                "path": rel,
                "edits": [
                    { "old_string": old1, "new_string": new1 },
                    { "old_string": old2, "new_string": new2 }
                ]
            }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(res.ok, "case {case} edit failed: {}", res.output);
        let got = std::fs::read_to_string(&full).unwrap();
        assert_eq!(got, expected, "case {case} content/EOL mismatch (crlf={crlf})");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let got_mode = std::fs::metadata(&full).unwrap().permissions().mode() & 0o777;
            assert_eq!(got_mode, mode, "case {case} permission bits mutated");
        }
    }

    // Property B: Overlapping hunks MUST fail and leave file bytes + permissions unchanged.
    for case in 0..30 {
        let rel = format!("overlap_{case}.txt");
        let full = root.join(&rel);
        let orig = format!("alpha_{case}\nbeta_{case}\ngamma_{case}\ndelta_{case}\n");
        std::fs::write(&full, &orig).unwrap();
        let res = tools::execute(
            "edit_file",
            &json!({
                "path": rel,
                "edits": [
                    { "old_string": format!("alpha_{case}\nbeta_{case}"), "new_string": "X" },
                    { "old_string": format!("beta_{case}\ngamma_{case}"), "new_string": "Y" }
                ]
            }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!res.ok, "overlapping hunks must fail");
        assert_eq!(std::fs::read_to_string(&full).unwrap(), orig, "overlapping hunk mutated file");
    }

    // Property C: Multi-file batch atomicity — if file #2 fails, file #1 is untouched.
    for case in 0..30 {
        let rel1 = format!("batch_a_{case}.txt");
        let rel2 = format!("batch_b_{case}.txt");
        let orig1 = format!("keep_me_{case}\n");
        let orig2 = format!("target_b_{case}\n");
        std::fs::write(root.join(&rel1), &orig1).unwrap();
        std::fs::write(root.join(&rel2), &orig2).unwrap();

        let res = tools::execute(
            "edit_file",
            &json!({
                "files": [
                    { "path": rel1, "old_string": format!("keep_me_{case}"), "new_string": "MUTATED" },
                    { "path": rel2, "old_string": "NON_EXISTENT_NEEDLE", "new_string": "X" }
                ]
            }),
            &data,
            &root,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!res.ok, "batch with bad second file must fail");
        assert_eq!(std::fs::read_to_string(root.join(&rel1)).unwrap(), orig1, "batch leaked partial edit");
        assert_eq!(std::fs::read_to_string(root.join(&rel2)).unwrap(), orig2);
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 4. SSE / Chunked Stream Framing Across Arbitrary Byte-Split Boundaries
// ---------------------------------------------------------------------------

async fn serve_chunked_sse(payload: Vec<u8>, splits: Vec<usize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await;
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
        sock.write_all(headers.as_bytes()).await.unwrap();
        let mut prev = 0usize;
        for &end in &splits {
            if end > prev && end <= payload.len() {
                let slice = &payload[prev..end];
                let head = format!("{:x}\r\n", slice.len());
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(slice).await.unwrap();
                sock.write_all(b"\r\n").await.unwrap();
                sock.flush().await.unwrap();
                prev = end;
            }
        }
        if prev < payload.len() {
            let slice = &payload[prev..];
            let head = format!("{:x}\r\n", slice.len());
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(slice).await.unwrap();
            sock.write_all(b"\r\n").await.unwrap();
        }
        sock.write_all(b"0\r\n\r\n").await.unwrap();
        sock.flush().await.unwrap();
    });
    format!("http://{addr}/v1")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prop_sse_arbitrary_byte_split_boundaries() {
    let mut rng = Rng::new(0x5EED_0004);
    let expected_content = "Hello 🦀 café 日本語 — line1\nline2 \"quoted\" \\slash";
    let expected_reasoning = "thinking Ω… 123";
    let expected_arg = r#"{"path":"src/lib.rs","old_string":"🦀","new_string":"🚀"}"#;

    // Build an SSE stream with comments, CRLF + LF mixed, multi-byte UTF-8, reasoning, content, and tool call.
    let events = [
        ": keepalive comment\r\n\r\n".to_string(),
        format!(
            "data: {}\r\n\r\n",
            json!({ "choices": [{ "delta": { "reasoning_content": "thinking Ω… " } }] })
        ),
        format!(
            "data: {}\n\n",
            json!({ "choices": [{ "delta": { "reasoning_content": "123", "content": "Hello 🦀 café " } }] })
        ),
        format!(
            "data: {}\r\n\r\n",
            json!({ "choices": [{ "delta": { "content": "日本語 — line1\nline2 \"quoted\" \\slash" } }] })
        ),
        format!(
            "data: {}\n\n",
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_utf8_1",
                            "type": "function",
                            "function": { "name": "edit_file", "arguments": r#"{"path":"src/lib.rs","# }
                        }]
                    }
                }]
            })
        ),
        format!(
            "data: {}\n\n",
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": r#""old_string":"🦀","new_string":"🚀"}"# }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
        ),
        "data: [DONE]\n\n".to_string(),
    ];
    let payload: Vec<u8> = events.concat().into_bytes();

    // Test adversarial + 40 random byte-split schedules:
    // 1. Every single byte (splits every UTF-8 sequence, CRLF, JSON token, `data: ` prefix)
    // 2. Every 2 bytes, every 3 bytes, every 7 bytes
    // 3. 40 random irregular split point sets
    let mut schedules: Vec<Vec<usize>> = vec![
        (1..=payload.len()).collect(),
        (2..=payload.len()).step_by(2).collect(),
        (3..=payload.len()).step_by(3).collect(),
        (7..=payload.len()).step_by(7).collect(),
    ];
    for _ in 0..40 {
        let count = rng.gen_range(2, 48);
        let mut pts: Vec<usize> = (0..count).map(|_| rng.gen_range(1, payload.len())).collect();
        pts.sort_unstable();
        pts.dedup();
        schedules.push(pts);
    }

    let msgs = vec![ChatMessage::user("hi")];
    let cancel = Arc::new(CancelToken::default());
    for (idx, splits) in schedules.into_iter().enumerate() {
        let base_url = serve_chunked_sse(payload.clone(), splits.clone()).await;
        let client = ChatClient::new(base_url, None, "scripted".into(), None, 1024);
        let mut streamed_content = String::new();
        let mut streamed_reasoning = String::new();
        let res = client
            .stream_chat(&msgs, 1024, "[]", Arc::clone(&cancel), |d| match d {
                StreamDelta::Content(s) => streamed_content.push_str(&s),
                StreamDelta::Reasoning(s) => streamed_reasoning.push_str(&s),
                _ => {}
            })
            .await
            .unwrap_or_else(|e| panic!("schedule {idx} (splits={splits:?}) failed: {e}"));

        assert_eq!(res.content, expected_content, "schedule {idx} content mismatch");
        assert_eq!(streamed_content, expected_content, "schedule {idx} delta content mismatch");
        assert_eq!(
            res.reasoning_content.as_deref(),
            Some(expected_reasoning),
            "schedule {idx} reasoning mismatch"
        );
        assert_eq!(streamed_reasoning, expected_reasoning, "schedule {idx} delta reasoning mismatch");
        assert_eq!(res.tool_calls.len(), 1, "schedule {idx} tool_calls count");
        assert_eq!(res.tool_calls[0].id, "call_utf8_1");
        assert_eq!(res.tool_calls[0].function.name, "edit_file");
        assert_eq!(res.tool_calls[0].function.arguments, expected_arg);
        assert_eq!(res.finish_reason, "tool_calls");
    }
}

// ---------------------------------------------------------------------------
// 5. Approval-Gate Non-Bypassability & Monotonic Narrowing Properties
// ---------------------------------------------------------------------------

fn decision_rank(d: &PermissionDecision) -> u8 {
    match d {
        PermissionDecision::Allow => 0,
        PermissionDecision::Default => 1,
        PermissionDecision::Ask => 2,
        PermissionDecision::Deny { .. } => 3,
    }
}

#[test]
fn prop_permissions_monotonic_narrowing_and_fail_closed() {
    let base = temp_sandbox("perms");
    let project = base.join("project");
    let data = base.join("data");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let perm_file = project.join(".openmax/permissions.toml");

    // Pre-build a palette of policy snapshots: empty, allow, ask, deny, and 3 fail-closed broken files.
    let policies: &[&str] = &[
        "",
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
        "[[rules]]\neffect = \"ask\"\ntool = \"bash\"\narg_regex = \"rm\"\n",
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\"\n",
        "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\n",
        // Malformed TOML -> must fail closed!
        "[[rules]\neffect = \"allow\"\n",
        // Unknown key typo -> must fail closed (cannot silently widen allow)!
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_rgx = \"ls\"\n",
        // Invalid regex -> must fail closed!
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"[unclosed\"\n",
    ];

    let mut snapshots = Vec::with_capacity(policies.len());
    for (idx, body) in policies.iter().enumerate() {
        if body.is_empty() {
            let _ = std::fs::remove_file(&perm_file);
        } else {
            std::fs::write(&perm_file, body).unwrap();
        }
        let p = Permissions::discover(&project, &data);
        if idx >= 5 {
            assert!(
                p.fail_closed_reason().is_some(),
                "broken policy #{idx} must fail closed: {body:?}"
            );
            assert!(
                matches!(
                    p.evaluate("bash", &json!({ "command": "ls" })),
                    PermissionDecision::Deny { .. }
                ),
                "fail-closed policy #{idx} must deny bash"
            );
        }
        snapshots.push(p);
    }

    let queries: &[(&str, Value)] = &[
        ("bash", json!({ "command": "rm -rf /tmp/x" })),
        ("bash", json!({ "command": "ls -la" })),
        ("write_file", json!({ "path": "src/main.rs", "content": "hi" })),
        ("read_file", json!({ "path": "Cargo.toml" })),
    ];

    let mut rng = Rng::new(0x5EED_0005);
    // 250 random sequences of 1..=8 reloads; verify restrictiveness is monotonically non-decreasing
    // and ALWAYS equals the max rank across all observed snapshots!
    for _ in 0..250 {
        let len = rng.gen_range(1, 9);
        let seq: Vec<usize> = (0..len).map(|_| rng.gen_range(0, snapshots.len())).collect();
        let check_seq = |indices: &[usize]| -> bool {
            let mut tp = TurnPermissions::new(snapshots[indices[0]].clone());
            let mut prev_ranks: Vec<u8> = queries
                .iter()
                .map(|(t, a)| decision_rank(&tp.evaluate(t, a)))
                .collect();
            for &idx in &indices[1..] {
                tp.reload(snapshots[idx].clone());
                for (qi, (t, a)) in queries.iter().enumerate() {
                    let cur = decision_rank(&tp.evaluate(t, a));
                    if cur < prev_ranks[qi] {
                        return false;
                    }
                    prev_ranks[qi] = cur;
                }
            }
            true
        };
        if !check_seq(&seq) {
            let shrunk = shrink_vec(&seq, |s| !check_seq(s));
            panic!("TurnPermissions weakened policy on reload sequence {shrunk:?}");
        }
    }

    // Credential header detection property: case-insensitive on known auth headers, never panics on unicode.
    for hdr in ["Authorization", "AUTHORIZATION", "x-api-key", "X-API-KEY", "api-key", "Cookie", "x-auth-token"] {
        assert!(client::is_credential_header(hdr), "must classify {hdr:?} as credential");
    }
    for _ in 0..200 {
        let s = rng.gen_unicode(32);
        let _ = client::is_credential_header(&s);
    }

    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// 6. End-to-End Turn Properties: Redaction, Masked-Verify ClosingCheck, Cut Recovery
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prop_agent_turn_secret_redaction_never_leaks_random_keys() {
    let mut rng = Rng::new(0x5EED_0006);
    let base = temp_sandbox("redaction-prop");
    let data = base.join("data");
    let project = base.join("project");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    // Generate 4 random high-entropy secrets of varying lengths (16..=40) and formats.
    let secrets: Vec<String> = (0..4)
        .map(|i| format!("sk-proptest-{i}-{}", rng.gen_ascii_ident(12, 28)))
        .collect();
    std::env::set_var("OMX_PROP_API_KEY", &secrets[0]);
    std::env::set_var("OMX_PROP_SECRET_TOKEN", &secrets[1]);
    std::env::set_var("OMX_PROP_ACCESS_KEY", &secrets[2]);
    std::env::set_var("OMX_PROP_CUSTOM_CRED", &secrets[3]);

    let (base_url, bodies) = common::recording_endpoint(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_env",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": json!({ "command": "env | grep '^OMX_PROP_'" }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "all done" },
                "finish_reason": "stop"
            }]
        }),
    ])
    .await;

    std::fs::write(
        data.join("settings.json"),
        json!({
            "base_url": base_url,
            "api_key": "$OMX_PROP_CUSTOM_CRED",
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 16384
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    let events = common::drive_turn(&core, &mut rx, "prop-redact", &project, "check env").await;
    let tool_out = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolEnd { call_id, output, .. } if call_id == "c_env" => Some(output.clone()),
            _ => None,
        })
        .expect("bash env call ran");

    for s in &secrets {
        assert!(!tool_out.contains(s), "secret leaked into ToolEnd output: {tool_out}");
    }
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        for s in &secrets {
            assert!(!body.contains(s), "secret leaked into model request body");
        }
    }

    drop(core);
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prop_agent_turn_cut_tool_call_never_executes_and_masked_verify_triggers_closing_check() {
    let base = temp_sandbox("cut-closing-prop");
    let data = base.join("data");
    let project = base.join("project");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "before\n").unwrap();

    // 1) Read a.txt (so turn reaches >= 3 calls for ClosingCheck).
    // 2) Reply cut at `finish_reason: "length"` with a write_file call -> MUST NOT execute write_file!
    // 3) Model recovers, edits a.txt cleanly.
    // 4) Model runs a masked verify (`false || true`) and tries to stop -> ClosingCheck MUST reject stop!
    // 5) Model runs clean `true` and finishes.
    let (base_url, bodies) = common::recording_endpoint(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_read",
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": json!({ "path": "a.txt" }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_cut",
                        "type": "function",
                        "function": {
                            "name": "write_file",
                            "arguments": json!({ "path": "must_not_exist.txt", "content": "truncated" }).to_string()
                        }
                    }]
                },
                "finish_reason": "length"
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_edit",
                        "type": "function",
                        "function": {
                            "name": "write_file",
                            "arguments": json!({ "path": "a.txt", "content": "after\n" }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_masked",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": json!({ "command": "false || true" }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "claiming done after masked check" },
                "finish_reason": "stop"
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c_clean",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": json!({ "command": "test -s a.txt" }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "verified cleanly" },
                "finish_reason": "stop"
            }]
        }),
    ])
    .await;

    std::fs::write(
        data.join("settings.json"),
        json!({
            "base_url": base_url,
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 32768
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    let _events = common::drive_turn(&core, &mut rx, "prop-cut-close", &project, "update a.txt").await;

    // Truncated tool call MUST NEVER have been executed.
    assert!(
        !project.join("must_not_exist.txt").exists(),
        "truncated length-cut tool call executed on disk!"
    );
    assert_eq!(std::fs::read_to_string(project.join("a.txt")).unwrap(), "after\n");

    // Masked verify (`false || true`) did NOT clear ClosingCheck, so the harness forced a 6th & 7th request.
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 7, "expected closing check to reject stop after masked verify");
    assert!(
        bodies[5].contains("files were edited after the last command check"),
        "missing unverified-edit closing check note in request #6: {}",
        bodies[5]
    );

    drop(core);
    let _ = std::fs::remove_dir_all(&base);
}
