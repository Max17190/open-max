//! Deterministic property-based regression suite for Open Max's historical bug classes.
#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::Arc;

use common::{
    chat_call, chat_text, drive_turn, recording_endpoint, tool_outcomes, TempWorkspace,
};
use open_max_core::client::{self, ChatClient, StreamDelta};
use open_max_core::config::ApprovalMode;
use open_max_core::permissions::{PermissionDecision, Permissions, TurnPermissions};
use open_max_core::state::CancelToken;
use open_max_core::text;
use open_max_core::tools::{self, OutputCaps};
use open_max_core::types::ChatMessage;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.gen_range(0, items.len())]
    }
    fn gen_unicode(&mut self, max_chars: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '\r', '\0', '\x1b', '\u{0085}', '\u{2028}', '\u{2029}',
            '/', '\\', '.', '"', '\'', '|', '&', ';', '>', '<', '$', 'é', 'Ω', 'Ж', '中', '日',
            '…', '\u{0301}', '\u{200D}', '🦀', '🧪', '👩', '🚀',
        ];
        (0..self.gen_range(0, max_chars + 1)).map(|_| *self.choose(ALPHABET)).collect()
    }
    fn gen_ascii_ident(&mut self, min_len: usize, max_len: usize) -> String {
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_-";
        (0..self.gen_range(min_len, max_len + 1)).map(|_| *self.choose(CHARS) as char).collect()
    }
}

fn shrink_string(input: &str, fails: impl Fn(&str) -> bool) -> String {
    let mut best = input.to_string();
    loop {
        let chars: Vec<char> = best.chars().collect();
        if chars.is_empty() { return best; }
        if chars.len() >= 4 {
            let mid = chars.len() / 2;
            let left: String = chars[..mid].iter().collect();
            if fails(&left) { best = left; continue; }
            let right: String = chars[mid..].iter().collect();
            if fails(&right) { best = right; continue; }
        }
        let next = (0..chars.len()).find_map(|i| {
            let cand: String = chars.iter().enumerate().filter_map(|(idx, &c)| (idx != i).then_some(c)).collect();
            fails(&cand).then_some(cand)
        });
        match next { Some(c) => best = c, None => return best }
    }
}

fn shrink_vec<T: Clone>(input: &[T], fails: impl Fn(&[T]) -> bool) -> Vec<T> {
    let mut best = input.to_vec();
    while best.len() > 1 {
        let next = (0..best.len()).find_map(|i| {
            let mut cand = best.clone();
            cand.remove(i);
            fails(&cand).then_some(cand)
        });
        match next { Some(c) => best = c, None => break }
    }
    best
}

#[test]
fn prop_utf8_truncate_and_one_line_invariants() {
    let mut rng = Rng::new(0x5EED_0001);
    let check_truncate = |s: &str, max: usize| -> Result<(), String> {
        let out = client::truncate(s, max);
        if s.len() <= max {
            return if out == s { Ok(()) } else { Err(format!("expected identity for len={} <= {max}", s.len())) };
        }
        let Some(prefix) = out.strip_suffix('…') else { return Err(format!("missing ellipsis: {out:?}")); };
        if !s.starts_with(prefix) || prefix.len() > max || out.len() > max.saturating_add('…'.len_utf8()) {
            return Err(format!("bad truncate prefix={prefix:?} max={max} out={out:?}"));
        }
        if let Some(next_ch) = s[prefix.len()..].chars().next() {
            if prefix.len() + next_ch.len_utf8() <= max {
                return Err(format!("not tightest char boundary: {} + {} <= {max}", prefix.len(), next_ch.len_utf8()));
            }
        }
        Ok(())
    };
    let check_one_line = |s: &str| -> Result<(), String> {
        let out = text::one_line(s);
        if out.chars().count() != s.chars().count() { return Err("char count changed".into()); }
        if out.chars().any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}') { return Err(format!("control survived: {out:?}")); }
        if text::one_line(&out) != out { return Err(format!("not idempotent: {out:?}")); }
        Ok(())
    };

    for s in ["", "a", "é", "中", "🦀", "🦀🧪👩\u{200D}🚀", "\n\r\t\0\x1b[31m\u{0085}\u{2028}\u{2029}", &"🦀".repeat(4096)] {
        for max in [0, 1, 2, 3, 4, 5, 7, 16, s.len().saturating_sub(1), s.len(), s.len() + 1] {
            if let Err(msg) = check_truncate(s, max) {
                panic!("truncate failed (max={max}): {msg}; shrunk={:?}", shrink_string(s, |c| check_truncate(c, max).is_err()));
            }
        }
        if let Err(msg) = check_one_line(s) {
            panic!("one_line failed: {msg}; shrunk={:?}", shrink_string(s, |c| check_one_line(c).is_err()));
        }
    }
    for _ in 0..1_000 {
        let s = rng.gen_unicode(96);
        let max = if rng.gen_bool() { rng.gen_range(0, 12) } else { rng.gen_range(0, s.len() + 8) };
        if let Err(msg) = check_truncate(&s, max) {
            panic!("truncate failed (max={max}): {msg}; shrunk={:?}", shrink_string(&s, |c| check_truncate(c, max).is_err()));
        }
        if let Err(msg) = check_one_line(&s) {
            panic!("one_line failed: {msg}; shrunk={:?}", shrink_string(&s, |c| check_one_line(c).is_err()));
        }
    }
}

#[tokio::test]
async fn prop_tools_path_confinement_and_special_files() {
    let ws = TempWorkspace::new("proptest-confinement");
    let outside = ws.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "TOP_SECRET_OUTSIDE\n").unwrap();
    ws.write_project("inside.txt", "hello\n");
    ws.write_project("sub/file with spaces & 🦀.txt", "unicode ok\n");

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(outside.join("secret.txt"), ws.project.join("escape_link")).unwrap();
        symlink(outside.join("does_not_exist.txt"), ws.project.join("dangling_escape")).unwrap();
        symlink(&outside, ws.project.join("escape_dir")).unwrap();
        symlink(ws.project.join("loop_b"), ws.project.join("loop_a")).unwrap();
        symlink(ws.project.join("loop_a"), ws.project.join("loop_b")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(ws.project.join("pipe.fifo")).status().unwrap().success());
    }

    let (caps, cancel, mut rng) = (OutputCaps::default(), Arc::new(CancelToken::default()), Rng::new(0x5EED_0002));
    for path in [
        "../outside/secret.txt", "sub/../../outside/secret.txt", "./sub/../../../outside/new.txt",
        "escape_link", "dangling_escape", "escape_dir/new_file.txt", "escape_dir/nested/deep.txt",
        "loop_a", "inside.txt/", "inside.txt/.", "inside.txt/child",
    ] {
        assert!(!tools::execute("write_file", &json!({"path": path, "content": "pwned"}), &ws.data, &ws.project, caps, Arc::clone(&cancel)).await.ok, "{path}");
        assert!(!tools::execute("edit_file", &json!({"path": path, "old_string": "TOP", "new_string": "BOT"}), &ws.data, &ws.project, caps, Arc::clone(&cancel)).await.ok, "{path}");
    }
    for _ in 0..120 {
        let up = rng.gen_range(1, 6);
        let pad_l = if rng.gen_bool() { " " } else { "" };
        let pad_r = if rng.gen_bool() { " " } else { "" };
        let prefix = if rng.gen_bool() { "sub/" } else { "" };
        let dots = "../".repeat(up + usize::from(!prefix.is_empty()));
        let rel = format!("{pad_l}{prefix}{dots}outside/{}.txt{pad_r}", rng.gen_ascii_ident(2, 10));
        assert!(!tools::execute("write_file", &json!({"path": rel, "content": "escaped"}), &ws.data, &ws.project, caps, Arc::clone(&cancel)).await.ok, "{rel:?}");
    }
    assert_eq!(std::fs::read_to_string(outside.join("secret.txt")).unwrap(), "TOP_SECRET_OUTSIDE\n");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);

    let ok_read = tools::execute("read_file", &json!({"path": "sub/file with spaces & 🦀.txt"}), &ws.data, &ws.project, caps, Arc::clone(&cancel)).await;
    assert!(ok_read.ok && ok_read.output.contains("unicode ok"));

    #[cfg(unix)]
    {
        let fifo = tokio::time::timeout(std::time::Duration::from_secs(2), tools::execute("read_file", &json!({"path": "pipe.fifo"}), &ws.data, &ws.project, caps, Arc::clone(&cancel)))
            .await
            .expect("FIFO read must not hang");
        assert!(!fifo.ok);
    }
}

#[tokio::test]
async fn prop_edit_file_atomicity_crlf_overlap_and_permissions() {
    let ws = TempWorkspace::new("proptest-edit");
    let (caps, cancel, mut rng) = (OutputCaps::default(), Arc::new(CancelToken::default()), Rng::new(0x5EED_0003));
    let modes = [0o644u32, 0o600, 0o755, 0o640];
    for case in 0..60 {
        let crlf = rng.gen_bool();
        let eol = if crlf { "\r\n" } else { "\n" };
        let line_count = rng.gen_range(6, 16);
        let mut lines: Vec<String> = (0..line_count).map(|i| format!("line_{case}_{i}_token_{}", rng.gen_ascii_ident(3, 8))).collect();
        let rel = format!("f_{case}.txt");
        let full = ws.project.join(&rel);
        std::fs::write(&full, format!("{}{eol}", lines.join(eol))).unwrap();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            let m = *rng.choose(&modes);
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(m)).unwrap();
            m
        };
        let (i1, i2) = (rng.gen_range(0, line_count / 2), rng.gen_range(line_count / 2, line_count));
        let (old1, new1) = (lines[i1].clone(), format!("REPLACED_A_{case}_🦀"));
        let (old2, new2) = (lines[i2].clone(), format!("REPLACED_B_{case}_é"));
        lines[i1] = new1.clone();
        lines[i2] = new2.clone();
        let res = tools::execute(
            "edit_file",
            &json!({"path": rel, "edits": [{"old_string": old1, "new_string": new1}, {"old_string": old2, "new_string": new2}]}),
            &ws.data,
            &ws.project,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(res.ok, "case {case}: {}", res.output);
        assert_eq!(std::fs::read_to_string(&full).unwrap(), format!("{}{eol}", lines.join(eol)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&full).unwrap().permissions().mode() & 0o777, mode);
        }
    }
    for case in 0..30 {
        let rel = format!("overlap_{case}.txt");
        let orig = format!("alpha_{case}\nbeta_{case}\ngamma_{case}\ndelta_{case}\n");
        ws.write_project(&rel, &orig);
        let res = tools::execute(
            "edit_file",
            &json!({"path": rel, "edits": [{"old_string": format!("alpha_{case}\nbeta_{case}"), "new_string": "X"}, {"old_string": format!("beta_{case}\ngamma_{case}"), "new_string": "Y"}]}),
            &ws.data,
            &ws.project,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!res.ok && std::fs::read_to_string(ws.project.join(&rel)).unwrap() == orig);
    }
    for case in 0..30 {
        let (rel1, rel2) = (format!("batch_a_{case}.txt"), format!("batch_b_{case}.txt"));
        let (orig1, orig2) = (format!("keep_me_{case}\n"), format!("target_b_{case}\n"));
        ws.write_project(&rel1, &orig1);
        ws.write_project(&rel2, &orig2);
        let res = tools::execute(
            "edit_file",
            &json!({"files": [{"path": rel1, "old_string": format!("keep_me_{case}"), "new_string": "MUTATED"}, {"path": rel2, "old_string": "NON_EXISTENT_NEEDLE", "new_string": "X"}]}),
            &ws.data,
            &ws.project,
            caps,
            Arc::clone(&cancel),
        )
        .await;
        assert!(!res.ok);
        assert_eq!(std::fs::read_to_string(ws.project.join(&rel1)).unwrap(), orig1);
        assert_eq!(std::fs::read_to_string(ws.project.join(&rel2)).unwrap(), orig2);
    }
}

async fn serve_chunked_sse(payload: Vec<u8>, splits: Vec<usize>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut prev = 0usize;
        for &end in &splits {
            if end > prev && end <= payload.len() {
                let slice = &payload[prev..end];
                sock.write_all(format!("{:x}\r\n", slice.len()).as_bytes()).await.unwrap();
                sock.write_all(slice).await.unwrap();
                sock.write_all(b"\r\n").await.unwrap();
                sock.flush().await.unwrap();
                prev = end;
            }
        }
        if prev < payload.len() {
            let slice = &payload[prev..];
            sock.write_all(format!("{:x}\r\n", slice.len()).as_bytes()).await.unwrap();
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
    let payload: Vec<u8> = [
        ": keepalive comment\r\n\r\n".to_string(),
        format!("data: {}\r\n\r\n", json!({"choices":[{"delta":{"reasoning_content":"thinking Ω… "}}]})),
        format!("data: {}\n\n", json!({"choices":[{"delta":{"reasoning_content":"123","content":"Hello 🦀 café "}}]})),
        format!("data: {}\r\n\r\n", json!({"choices":[{"delta":{"content":"日本語 — line1\nline2 \"quoted\" \\slash"}}]})),
        format!("data: {}\n\n", json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_utf8_1","type":"function","function":{"name":"edit_file","arguments":r#"{"path":"src/lib.rs","#}}]}}]})),
        format!("data: {}\n\n", json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":r#""old_string":"🦀","new_string":"🚀"}"#}}]},"finish_reason":"tool_calls"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
    .concat()
    .into_bytes();

    let mut schedules: Vec<Vec<usize>> = vec![
        (1..=payload.len()).collect(),
        (2..=payload.len()).step_by(2).collect(),
        (3..=payload.len()).step_by(3).collect(),
        (7..=payload.len()).step_by(7).collect(),
    ];
    for _ in 0..40 {
        let mut pts: Vec<usize> = (0..rng.gen_range(2, 48)).map(|_| rng.gen_range(1, payload.len())).collect();
        pts.sort_unstable();
        pts.dedup();
        schedules.push(pts);
    }

    let (msgs, cancel) = (vec![ChatMessage::user("hi")], Arc::new(CancelToken::default()));
    for (idx, splits) in schedules.into_iter().enumerate() {
        let client = ChatClient::new(serve_chunked_sse(payload.clone(), splits.clone()).await, None, "scripted".into(), None, 1024);
        let (mut streamed_content, mut streamed_reasoning) = (String::new(), String::new());
        let res = client.stream_chat(&msgs, 1024, "[]", Arc::clone(&cancel), |d| match d {
            StreamDelta::Content(s) => streamed_content.push_str(&s),
            StreamDelta::Reasoning(s) => streamed_reasoning.push_str(&s),
            _ => {}
        }).await.unwrap_or_else(|e| panic!("schedule {idx} ({splits:?}): {e}"));
        assert_eq!((res.content.as_str(), streamed_content.as_str(), res.reasoning_content.as_deref(), streamed_reasoning.as_str()), (expected_content, expected_content, Some(expected_reasoning), expected_reasoning));
        assert_eq!((res.tool_calls.len(), res.tool_calls[0].id.as_str(), res.tool_calls[0].function.name.as_str(), res.tool_calls[0].function.arguments.as_str(), res.finish_reason.as_str()), (1, "call_utf8_1", "edit_file", expected_arg, "tool_calls"));
    }
}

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
    let ws = TempWorkspace::new("proptest-perms");
    std::fs::create_dir_all(ws.project.join(".openmax")).unwrap();
    let perm_file = ws.project.join(".openmax/permissions.toml");
    let policies = [
        "",
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
        "[[rules]]\neffect = \"ask\"\ntool = \"bash\"\narg_regex = \"rm\"\n",
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\"\n",
        "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\n",
        "[[rules]\neffect = \"allow\"\n",
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_rgx = \"ls\"\n",
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"[unclosed\"\n",
    ];
    let snapshots: Vec<_> = policies
        .iter()
        .enumerate()
        .map(|(idx, body)| {
            if body.is_empty() { let _ = std::fs::remove_file(&perm_file); } else { std::fs::write(&perm_file, body).unwrap(); }
            let p = Permissions::discover(&ws.project, &ws.data);
            if idx >= 5 {
                assert!(p.fail_closed_reason().is_some() && matches!(p.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));
            }
            p
        })
        .collect();

    let queries: &[(&str, Value)] = &[
        ("bash", json!({"command": "rm -rf /tmp/x"})),
        ("bash", json!({"command": "ls -la"})),
        ("write_file", json!({"path": "src/main.rs", "content": "hi"})),
        ("read_file", json!({"path": "Cargo.toml"})),
    ];
    let mut rng = Rng::new(0x5EED_0005);
    for _ in 0..250 {
        let seq: Vec<usize> = (0..rng.gen_range(1, 9)).map(|_| rng.gen_range(0, snapshots.len())).collect();
        let check_seq = |indices: &[usize]| -> bool {
            let mut tp = TurnPermissions::new(snapshots[indices[0]].clone());
            let mut prev: Vec<u8> = queries.iter().map(|(t, a)| decision_rank(&tp.evaluate(t, a))).collect();
            for &idx in &indices[1..] {
                tp.reload(snapshots[idx].clone());
                for (qi, (t, a)) in queries.iter().enumerate() {
                    let cur = decision_rank(&tp.evaluate(t, a));
                    if cur < prev[qi] { return false; }
                    prev[qi] = cur;
                }
            }
            true
        };
        if !check_seq(&seq) {
            panic!("TurnPermissions weakened policy on {:?}", shrink_vec(&seq, |s| !check_seq(s)));
        }
    }
    for hdr in ["Authorization", "AUTHORIZATION", "x-api-key", "X-API-KEY", "api-key", "Cookie", "x-auth-token"] {
        assert!(client::is_credential_header(hdr), "{hdr:?}");
    }
    for _ in 0..200 {
        let _ = client::is_credential_header(&rng.gen_unicode(32));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prop_agent_turn_secret_redaction_never_leaks_random_keys() {
    let mut rng = Rng::new(0x5EED_0006);
    let ws = TempWorkspace::new("proptest-redact");
    let secrets: Vec<String> = (0..4).map(|i| format!("sk-proptest-{i}-{}", rng.gen_ascii_ident(12, 28))).collect();
    for (var, val) in [("OMX_PROP_API_KEY", &secrets[0]), ("OMX_PROP_SECRET_TOKEN", &secrets[1]), ("OMX_PROP_ACCESS_KEY", &secrets[2]), ("OMX_PROP_CUSTOM_CRED", &secrets[3])] {
        std::env::set_var(var, val);
    }

    let (base_url, bodies) = recording_endpoint(vec![
        chat_call("c_env", "bash", json!({"command": "env | grep '^OMX_PROP_'"})),
        chat_text("all done"),
    ])
    .await;
    ws.write_settings(json!({"base_url": base_url, "api_key": "$OMX_PROP_CUSTOM_CRED", "model": "scripted", "approval_mode": "auto", "context_tokens": 16384}));
    ws.trust(ApprovalMode::Auto);

    let (core, mut rx) = ws.core();
    let events = drive_turn(&core, &mut rx, "prop-redact", &ws.project, "check env").await;
    let (_, _, tool_out) = tool_outcomes(&events).into_iter().find(|(id, _, _)| *id == "c_env").expect("bash env ran");
    for s in &secrets {
        assert!(!tool_out.contains(s), "leaked into ToolEnd: {tool_out}");
    }
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        for s in &secrets {
            assert!(!body.contains(s), "leaked into model request");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prop_agent_turn_cut_tool_call_never_executes_and_masked_verify_triggers_closing_check() {
    let ws = TempWorkspace::new("proptest-cut-closing");
    ws.write_project("a.txt", "before\n");
    let mut cut_call = chat_call("c_cut", "write_file", json!({"path": "must_not_exist.txt", "content": "truncated"}));
    cut_call["choices"][0]["finish_reason"] = json!("length");

    let (base_url, bodies) = recording_endpoint(vec![
        chat_call("c_read", "read_file", json!({"path": "a.txt"})),
        cut_call,
        chat_call("c_edit", "write_file", json!({"path": "a.txt", "content": "after\n"})),
        chat_call("c_masked", "bash", json!({"command": "false || true"})),
        chat_text("claiming done after masked check"),
        chat_call("c_clean", "bash", json!({"command": "test -s a.txt"})),
        chat_text("verified cleanly"),
    ])
    .await;
    ws.configure_chat(&base_url, ApprovalMode::Auto, 32_768);
    let (core, mut rx) = ws.core();
    let _ = drive_turn(&core, &mut rx, "prop-cut-close", &ws.project, "update a.txt").await;

    assert!(!ws.project.join("must_not_exist.txt").exists());
    assert_eq!(std::fs::read_to_string(ws.project.join("a.txt")).unwrap(), "after\n");
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 7);
    assert!(bodies[5].contains("your last edit has not been followed by a passing verification command yet"), "{}", bodies[5]);
}
