//! Run with: `cargo test -p open-max-core --release --test perf_bench -- --ignored --nocapture`
#![allow(clippy::disallowed_methods)]
mod common;

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use common::{drive_turn, tool_call_msg, TempWorkspace};
use open_max_core::client::ChatClient;
use open_max_core::config::{ApprovalMode, Settings};
use open_max_core::doctor;
use open_max_core::providers;
use open_max_core::recall;
use open_max_core::registry::Registry;
use open_max_core::sessions;
use open_max_core::state::{CancelToken, Core};
use open_max_core::tools::{self, OutputCaps};
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage, Image};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn bench<F: FnMut()>(name: &str, warmup: usize, iters: usize, mut f: F) {
    for _ in 0..warmup { f(); }
    let t0 = Instant::now();
    for _ in 0..iters { f(); }
    let dt = t0.elapsed();
    println!("BENCH {name:<36} {:>10.2} us/op  ({:.2} ms / {iters} iters)", dt.as_secs_f64() * 1e6 / iters as f64, dt.as_secs_f64() * 1e3);
}

fn bench_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

fn rt_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

async fn spawn_static_sse(sse: String, drain_body: bool) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let resp: Arc<Vec<u8>> = Arc::new(
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len()).into_bytes(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let resp = resp.clone();
            tokio::spawn(async move {
                if drain_body {
                    let (mut buf, mut got, mut need) = (vec![0u8; 65536], Vec::new(), None);
                    while let Ok(n) = sock.read(&mut buf).await {
                        if n == 0 { return; }
                        got.extend_from_slice(&buf[..n]);
                        if need.is_none() {
                            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                                let cl: usize = std::str::from_utf8(&got[..end]).unwrap_or("").lines()
                                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|s| s.trim().parse().unwrap_or(0)))
                                    .unwrap_or(0);
                                need = Some(end + 4 + cl);
                            }
                        }
                        if need.is_some_and(|t| got.len() >= t) { break; }
                    }
                } else {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                }
                let _ = sock.write_all(&resp).await;
            });
        }
    });
    (addr, srv)
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_token_estimation_reasoning_details() {
    let b64_blob = "QWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU2Nzg5+/".repeat(800);
    let raw = serde_json::value::to_raw_value(&json!([
        {"type": "reasoning", "id": "rs_1", "encrypted_content": b64_blob, "summary": [{"type": "summary_text", "text": "analyzed hot paths"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Here is the fix."}]},
        {"type": "function_call", "call_id": "call_1", "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\"}"}
    ])).unwrap();
    let msgs: Vec<ChatMessage> = (0..40).map(|i| {
        let mut m = ChatMessage::assistant(Some(format!("Turn {i} summary text.")), Some(vec![tool_call_msg(&format!("call_{i}"), "edit_file", "{\"path\":\"src/lib.rs\"}")]));
        m.reasoning_details = Some(raw.clone());
        m.reasoning_origin = Some("anthropic:claude".into());
        m
    }).collect();

    let mut sink = 0usize;
    bench("estimated_tokens_40x40KB_reasoning", 5, 100, || {
        sink = sink.wrapping_add(msgs.iter().map(ChatMessage::estimated_tokens).sum::<usize>());
    });
    let msgs200: Vec<ChatMessage> = (0..200).map(|i| {
        let mut m = ChatMessage::assistant(Some(format!("Turn {i}: {}", "summary ".repeat(20))), None);
        if i % 4 == 0 { m.reasoning_details = Some(raw.clone()); }
        m
    }).collect();
    bench("estimated_tokens_200_msgs_50x", 2, 20, || {
        for _ in 0..50 {
            sink = sink.wrapping_add(msgs200.iter().map(ChatMessage::estimated_tokens).sum::<usize>());
        }
    });
    assert!(sink > 0);
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_anthropic_stream_and_stamp() {
    bench_rt().block_on(async {
        let mut messages = vec![ChatMessage::system("You are a concise coding agent.\n".repeat(40))];
        for i in 0..30 {
            messages.push(ChatMessage::user(format!("Step {i}: inspect module_{i}.rs and explain.\n{}", "context line ".repeat(60))));
            let mut a = ChatMessage::assistant(Some(format!("Analyzed module_{i}.rs in detail. {}", "finding ".repeat(80))), None);
            a.reasoning_origin = Some("http://127.0.0.1|claude-test".into());
            messages.push(a);
        }
        messages.push(ChatMessage::user("Now apply the optimization."));
        let tools_json = serde_json::to_string(tools::tool_schemas()).unwrap();

        let mut sse = String::from("data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5000,\"output_tokens\":1}}}\n\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n");
        for i in 0..60 {
            sse.push_str(&format!("data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"thought chunk {i} \"}}}}\n\n"));
        }
        sse.push_str("data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc123\"}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
        for i in 0..60 {
            sse.push_str(&format!("data: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"answer token {i} \"}}}}\n\n"));
        }
        sse.push_str("data: {\"type\":\"content_block_stop\",\"index\":1}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":200}}\n\ndata: {\"type\":\"message_stop\"}\n\n");

        let (addr, srv) = spawn_static_sse(sse, true).await;
        let ws = TempWorkspace::bare("perf-anth");
        ws.write_providers(json!({"providers":{"native":{"base_url":format!("http://{addr}/v1"),"api_key":"k","wire_api":"anthropic"}}}));
        let settings = Settings { provider: Some("native".into()), model: "claude-test".into(), context_tokens: Some(200_000), max_tokens: 4096, ..Settings::default() };
        let client = ChatClient::from_endpoint(&providers::resolve(&settings, &ws.root).unwrap());
        let cancel = Arc::new(CancelToken::default());

        bench("anthropic_serialize_stream_stamp", 3, 30, || {
            let r = rt_block(client.stream_chat(&messages, 4096, &tools_json, cancel.clone(), |_| {})).unwrap();
            assert!(r.reasoning_details.is_some());
        });
        srv.abort();
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_chat_sse_large_chunk() {
    bench_rt().block_on(async {
        let mut sse = String::with_capacity(120_000);
        for i in 0..1000 {
            sse.push_str(&format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i} \"}}}}]}}\n\n"));
        }
        sse.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        let (addr, srv) = spawn_static_sse(sse, false).await;
        let client = ChatClient::new(format!("http://{addr}"), None, "gpt-test".into(), None, 4096);
        let (cancel, msgs) = (Arc::new(CancelToken::default()), [ChatMessage::user("hi")]);

        bench("chat_sse_1000_lines", 3, 30, || {
            let r = rt_block(client.stream_chat(&msgs, 4096, "[]", cancel.clone(), |_| {})).unwrap();
            assert!(r.content.len() > 5000);
        });
        srv.abort();
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_fs_tools_grep_glob_listdir_map() {
    let rt = bench_rt();
    let ws = TempWorkspace::new("perf-fs");
    std::fs::create_dir_all(ws.project.join(".git")).unwrap();
    let body = "fn helper_value(x: usize) -> usize { x.wrapping_mul(31).wrapping_add(7) }\n".repeat(55);
    for d in 0..50 {
        for f in 0..20 {
            let mut content = body.clone();
            if d == 37 && f == 13 { content.push_str("pub fn rare_needle_sentinel_xyz() -> u64 { 42 }\n"); }
            let ext = if f % 4 == 0 { "toml" } else { "rs" };
            ws.write_project(&format!("src/pkg_{d:02}/mod_{f:02}.{ext}"), &content);
        }
    }
    for i in 0..500 {
        ws.write_project(&format!("flat_500/entry_{i:04}.txt"), "x");
    }
    let (cancel, caps) = (Arc::new(CancelToken::default()), OutputCaps::default());
    rt.block_on(async {
        bench("grep_rare_1000_files", 2, 15, || {
            let out = rt_block(tools::execute("grep", &json!({"pattern": "rare_needle_sentinel_xyz"}), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("rare_needle_sentinel_xyz"));
        });
        bench("grep_glob_filtered_1000_files", 2, 15, || {
            let out = rt_block(tools::execute("grep", &json!({"pattern": "rare_needle_sentinel_xyz", "glob": "*.rs"}), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("rare_needle_sentinel_xyz"));
        });
        bench("glob_1500_files_toml", 2, 15, || {
            let out = rt_block(tools::execute("glob", &json!({"pattern": "**/*.toml"}), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("mod_00.toml"));
        });
        bench("list_dir_500_entries", 3, 50, || {
            let out = rt_block(tools::execute("list_dir", &json!({"path": "flat_500"}), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("entry_0000.txt"));
        });
    });
    let reg = Registry::builtin_only();
    bench("project_map_system_prompt", 2, 15, || {
        assert!(open_max_core::prompt::system_prompt_with_breakdown(&ws.project, &reg, 4096).0.contains("src/"));
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_edit_file_matching_and_hints() {
    let rt = bench_rt();
    let ws = TempWorkspace::new("perf-edit");
    let text: String = (0..5000).map(|i| format!("    fn compute_step_{i:04}(input: usize) -> usize {{ input + {i} }}\n")).collect();
    let file = ws.project.join("big.rs");
    std::fs::write(&file, &text).unwrap();
    let (cancel, caps, mut toggle) = (Arc::new(CancelToken::default()), OutputCaps::default(), false);
    rt.block_on(async {
        bench("edit_file_exact_5000_lines", 2, 20, || {
            let (old, new) = if toggle {
                ("    fn compute_step_4500(input: usize) -> usize { input + 9999 }", "    fn compute_step_4500(input: usize) -> usize { input + 4500 }")
            } else {
                ("    fn compute_step_4500(input: usize) -> usize { input + 4500 }", "    fn compute_step_4500(input: usize) -> usize { input + 9999 }")
            };
            toggle = !toggle;
            assert!(rt_block(tools::execute("edit_file", &json!({"path": "big.rs", "old_string": old, "new_string": new}), &ws.data, &ws.project, caps, cancel.clone())).ok);
        });
        std::fs::write(&file, &text).unwrap();
        let old_block: String = (4800..4820).map(|i| format!("        fn compute_step_{i:04}(input: usize) -> usize {{ input + {i} }}\n")).collect();
        let new_block = old_block.replace("4810", "4810 /* edited */");
        bench("edit_file_rel_indent_5000_lines", 2, 20, || {
            std::fs::write(&file, &text).unwrap();
            assert!(rt_block(tools::execute("edit_file", &json!({"path": "big.rs", "old_string": old_block, "new_string": new_block}), &ws.data, &ws.project, caps, cancel.clone())).ok);
        });
        std::fs::write(&file, &text).unwrap();
        bench("edit_file_closest_hint_5000_lines", 2, 20, || {
            let out = rt_block(tools::execute("edit_file", &json!({
                "path": "big.rs",
                "old_string": "    fn compute_step_4999_typo(input: usize) -> usize { input + 4999 }",
                "new_string": "    fn compute_step_4999_fixed(input: usize) -> usize { input + 4999 }"
            }), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(!out.ok && out.output.contains("Closest match"));
        });
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_sessions_replay_and_jsonl() {
    let ws = TempWorkspace::new("perf-sess");
    let log_path = ws.root.join("events.jsonl");
    let mut raw = String::from("{\"format\":\"openmax-events/1\"}\n");
    for i in 0..5000 {
        let env = AgentEventEnvelope { session_id: "sess-1".into(), event: AgentEvent::Token { text: format!("streamed token payload {i} with some realistic content") } };
        raw.push_str(&env.to_json_line().unwrap());
        raw.push('\n');
    }
    std::fs::write(&log_path, &raw).unwrap();
    bench("sessions_replay_events_5000", 2, 30, || {
        sessions::replay_events(&log_path, &mut std::io::sink()).unwrap();
    });
    let (core, _rx, id) = ws.core_session();
    let msgs: Vec<ChatMessage> = (0..300).map(|i| ChatMessage::user(format!("message {i}: {}", "payload ".repeat(60)))).collect();
    bench("sessions_save_messages_300", 2, 20, || {
        assert!(sessions::save_messages(&core, &id, &msgs, &mut 0, true));
    });
    let (core2, _rx2, id2) = ws.core_session();
    let mut growing: Vec<ChatMessage> = (0..200).map(|i| ChatMessage::user(format!("seed {i}: {}", "payload ".repeat(40)))).collect();
    let mut persisted = 0usize;
    assert!(sessions::save_messages(&core2, &id2, &growing, &mut persisted, false));
    bench("sessions_save_messages_same_sec_append", 5, 50, || {
        growing.push(ChatMessage::assistant(Some("turn output payload".into()), None));
        growing.push(ChatMessage::user("next prompt"));
        assert!(sessions::save_messages(&core2, &id2, &growing, &mut persisted, false));
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_bash_zero_fork_exit() {
    let rt = bench_rt();
    let ws = TempWorkspace::new("perf-bash");
    let (cancel, caps) = (Arc::new(CancelToken::default()), OutputCaps::default());
    rt.block_on(async {
        bench("bash_zero_fork_exit", 3, 25, || {
            let out = rt_block(tools::execute("bash", &json!({"command": "echo ok"}), &ws.data, &ws.project, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("ok"));
        });
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_text_one_line_and_distill() {
    let clean_paths: Vec<String> = (0..2000).map(|i| format!("crates/core/src/module_{i:04}/submodule/implementation.rs")).collect();
    let mut sink = 0usize;
    bench("text_one_line_2000_paths", 5, 200, || {
        for p in &clean_paths {
            sink = sink.wrapping_add(open_max_core::text::one_line(p).len());
        }
    });
    assert!(sink > 0);
}

#[test]
fn regression_reasoning_details_scanner_parity() {
    let b64 = "QWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU2Nzg5+/".repeat(40);
    let make_msg = |raw: &str, content: &str| {
        let mut m = ChatMessage::assistant(Some(content.into()), None);
        m.reasoning_details = Some(serde_json::value::RawValue::from_string(raw.into()).unwrap());
        m
    };
    let pad = |base: &str, len: usize| format!("{}{}{}", &base[..1], " ".repeat(len - base.len()), &base[1..]);

    let plain_arr = json!([
        {"type": "reasoning", "encrypted_content": b64, "summary": [{"type": "summary_text", "text": "thought"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "visible reply"}]}
    ]).to_string();
    let esc_arr = plain_arr.replace("\"encrypted_content\"", "\"encryp\\u0074ed_content\"").replace("\"type\":\"message\"", "\"ty\\u0070e\":\"message\"");
    let m_plain = make_msg(&pad(&plain_arr, esc_arr.len()), "visible reply");
    assert_eq!(m_plain.estimated_tokens(), make_msg(&esc_arr, "visible reply").estimated_tokens());
    assert!(m_plain.estimated_tokens() < 200);

    let non_b64 = json!([{"type": "reasoning", "encrypted_content": "plain reasoning text with spaces and punctuation! ".repeat(40)}]).to_string();
    let non_b64_esc = non_b64.replace("\"encrypted_content\"", "\"\\u0065ncrypted_content\"");
    let m_nb = make_msg(&pad(&non_b64, non_b64_esc.len()), "");
    assert_eq!(m_nb.estimated_tokens(), make_msg(&non_b64_esc, "").estimated_tokens());
    assert!(m_nb.estimated_tokens() > 450);

    let anth = json!({"content": [{"type": "thinking", "thinking": "step 1", "signature": "sig"}, {"type": "text", "text": "final answer body"}]}).to_string();
    let anth_esc = anth.replace("\"type\":\"text\"", "\"\\u0074ype\":\"text\"");
    assert_eq!(make_msg(&pad(&anth, anth_esc.len()), "final answer body").estimated_tokens(), make_msg(&anth_esc, "final answer body").estimated_tokens());

    let root = json!({"encrypted_content": b64, "id": "r1"}).to_string();
    let root_esc = root.replace("\"encrypted_content\"", "\"\\u0065ncrypted_content\"");
    assert_eq!(make_msg(&pad(&root, root_esc.len()), "ok").estimated_tokens(), make_msg(&root_esc, "ok").estimated_tokens());
}

#[test]
fn regression_edit_file_trimmed_diff_headers() {
    let ws = TempWorkspace::new("perf-diff");
    let mut lines: Vec<String> = (1..=600).map(|i| format!("line_{i:04} = {i};")).collect();
    ws.write_project("sample.rs", format!("{}\n", lines.join("\n")));
    let (cancel, caps) = (Arc::new(CancelToken::default()), OutputCaps::default());

    bench_rt().block_on(async {
        for (old, new, header) in [
            ("line_0400 = 400;", "line_0400 = 9400;", "@@ -397,7 +397,7 @@"),
            ("line_0002 = 2;", "line_0002 = 9002;", "@@ -1,5 +1,5 @@"),
        ] {
            let out = tools::execute("edit_file", &json!({"path": "sample.rs", "old_string": old, "new_string": new}), &ws.data, &ws.project, caps, cancel.clone()).await;
            assert!(out.ok && out.diff.unwrap().diff.contains(header));
        }
        lines[599] = "line_0600 = 600;".into();
        ws.write_project("sample.rs", lines.join("\n"));
        let out = tools::execute("edit_file", &json!({"path": "sample.rs", "old_string": "line_0600 = 600;", "new_string": "line_0600 = 9600;\nline_0601 = 601;"}), &ws.data, &ws.project, caps, cancel).await;
        assert!(out.ok && out.diff.unwrap().diff.contains("@@ -597,4 +597,5 @@"));
    });
}

#[test]
fn regression_recall_bm25_and_find_ci() {
    let ws = TempWorkspace::new("perf-recall");
    let (core, _rx) = Core::new(ws.data.clone()).unwrap();
    let s1 = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    let s2 = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    let m1 = vec![ChatMessage::user("Investigating crates/core/src/Café_Engine.rs latency spike"), ChatMessage::assistant(Some("Found quadratic allocation in PrefixHasher and RingDigest pipeline.".into()), None)];
    let m2 = vec![ChatMessage::user("Unrelated docs tweak in README.md"), ChatMessage::assistant(Some("Updated installation instructions.".into()), None)];
    assert!(sessions::save_messages(&core, &s1, &m1, &mut 0, true));
    assert!(sessions::save_messages(&core, &s2, &m2, &mut 0, true));

    let rep = open_max_core::recall::recall(&core, &ws.project, "path:CRATES/CORE prefixhasher ringdigest").unwrap();
    assert_eq!(rep.hits.len(), 1);
    assert!(rep.hits[0].excerpt.contains("PrefixHasher"));

    let rep_uni = open_max_core::recall::recall(&core, &ws.project, "path:café_engine latency").unwrap();
    assert_eq!(rep_uni.hits.len(), 1);
    assert!(rep_uni.hits[0].excerpt.contains("Café_Engine.rs"));
}

// ---------------------------------------------------------------------------
// Apex v15 HFT 100x Microbenchmark Helpers, Fixtures & Regression Gates
// ---------------------------------------------------------------------------

fn measure_us<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> f64 {
    for _ in 0..warmup {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    t0.elapsed().as_secs_f64() * 1e6 / iters as f64
}

/// Exact algorithmic mirror of `pub(crate) open_max_core::providers::Redactor`
/// (longest-first dedup + `regex::bytes` Teddy SIMD alternation + zero-copy miss),
/// used for pure µs/op & GB/s microbenchmarking alongside the E2E public API
/// `agent::start_turn` redaction gate below.
struct TeddyRedactorMirror {
    entries: Vec<(String, String)>,
    regex: Option<regex::bytes::Regex>,
}

impl TeddyRedactorMirror {
    fn new(raw: &[(String, String)]) -> Self {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        for (l, v) in raw {
            let w = v.trim();
            if w.len() >= 12 {
                pairs.push((l.as_str(), w));
            }
            for p in v.split(['\n', '\r']).map(str::trim) {
                if p != w && p.len() >= 12 {
                    pairs.push((l.as_str(), p));
                }
            }
        }
        pairs.sort_by_key(|(_, p)| std::cmp::Reverse(p.len()));
        let mut seen = HashSet::with_capacity(pairs.len());
        let entries: Vec<(String, String)> = pairs
            .into_iter()
            .filter(|(_, p)| seen.insert(*p))
            .map(|(l, p)| (p.to_owned(), format!("[redacted {}]", open_max_core::text::one_line(l))))
            .collect();
        let regex = if entries.is_empty() {
            None
        } else {
            let mut pat = String::with_capacity(entries.iter().map(|(s, _)| s.len() + 4).sum());
            for (i, (s, _)) in entries.iter().enumerate() {
                if i > 0 {
                    pat.push('|');
                }
                pat.push_str(&regex::escape(s));
            }
            regex::bytes::RegexBuilder::new(&pat).unicode(false).build().ok()
        };
        Self { entries, regex }
    }

    fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.entries.is_empty() || text.len() < 12 {
            return text.into();
        }
        if let Some(re) = &self.regex {
            if !re.is_match(text.as_bytes()) {
                return text.into();
            }
        }
        let mut out: Option<String> = None;
        for (secret, repl) in &self.entries {
            let cur = out.as_deref().unwrap_or(text);
            if cur.contains(secret.as_str()) {
                out = Some(cur.replace(secret.as_str(), repl));
            }
        }
        match out {
            Some(s) => s.into(),
            None => text.into(),
        }
    }
}

fn build_redact_fixture() -> (Vec<(String, String)>, String, String) {
    let creds: Vec<(String, String)> = (0..32)
        .map(|i| {
            let pad = "abcdef0123456789".get(..(i % 8)).unwrap_or("");
            (
                format!("provider cred_{i:02} api_key"),
                format!("sk-live-omx-{i:02}-9f8e7d6c5b4a3210{pad}"),
            )
        })
        .collect();
    let unit = "2026-12-06T01:20:00Z INFO openmax::engine latency_us=42 status=ok module=crates/core/src/tools.rs; ";
    let mut clean = String::with_capacity(66_000);
    while clean.len() < 65_536 {
        clean.push_str(unit);
    }
    clean.truncate(65_536);

    let mut dirty = String::with_capacity(66_000);
    let stride = 65_536 / 16;
    for slot in 0..16 {
        let secret = &creds[slot * 2].1;
        let seg_target = (slot + 1) * stride;
        let _ = write!(dirty, "token_{slot:02}={secret} ");
        while dirty.len() < seg_target {
            dirty.push_str(unit);
        }
        dirty.truncate(seg_target);
    }
    (creds, clean, dirty)
}

fn build_utf8_replay_events(count: usize) -> Vec<AgentEventEnvelope> {
    (0..count)
        .map(|i| {
            let event = match i % 4 {
                0 => AgentEvent::Token {
                    text: format!("✓ token {i}: parsing café… next ❯ step_{i}"),
                },
                1 => AgentEvent::Thinking {
                    text: format!("Analyzing café module… check ✓ path ❯ node_{i}"),
                },
                2 => AgentEvent::ToolProgress {
                    call_id: format!("c_{i}"),
                    line: format!("❯ running suite ✓ café… [{i}/{count}]"),
                    lines: i as u64 + 1,
                },
                _ => AgentEvent::HarnessNote {
                    call_id: format!("c_{i}"),
                    text: format!("café note ✓ synced… ❯ #{i}"),
                },
            };
            AgentEventEnvelope { session_id: "sess-utf8".into(), event }
        })
        .collect()
}

fn build_mixed_envelopes(count: usize) -> Vec<AgentEventEnvelope> {
    (0..count)
        .map(|i| {
            let event = match i % 10 {
                0 => AgentEvent::Token { text: format!("stream chunk {i} with \"quotes\" & café…") },
                1 => AgentEvent::Thinking { text: format!("reasoning step {i}: check ✓ invariant ❯ ok") },
                2 => AgentEvent::ToolStart {
                    call_id: format!("call_{i}"),
                    name: "read_file".into(),
                    args: json!({"path": format!("crates/core/src/mod_{}.rs", i % 64), "symbol": "compute_total"}),
                },
                3 => AgentEvent::ToolEnd {
                    call_id: format!("call_{i}"),
                    ok: true,
                    output: format!("line 1: pub fn step_{i}() -> usize {{ {i} }}\n"),
                    duration_ms: Some((i % 250) as u64),
                },
                4 => AgentEvent::ToolProgress {
                    call_id: format!("call_{i}"),
                    line: format!("compiling crate_{i}… ✓"),
                    lines: (i + 1) as u64,
                },
                5 => AgentEvent::Usage {
                    prompt_tokens: 12_000 + i as u64,
                    completion_tokens: 450 + (i % 90) as u64,
                    cached_tokens: Some(10_500),
                },
                6 => AgentEvent::Budget { used_tokens: 48_000 + i, context_tokens: 200_000 },
                7 => AgentEvent::Diff {
                    call_id: format!("call_{i}"),
                    path: format!("src/mod_{}.rs", i % 32),
                    diff: format!("@@ -10,3 +10,3 @@\n-let x = {i};\n+let x = {};\n", i + 1),
                    added: 1,
                    removed: 1,
                },
                8 => AgentEvent::HarnessNote {
                    call_id: format!("call_{i}"),
                    text: format!("impact radar ❯ 2 callers updated ({i})"),
                },
                _ => AgentEvent::Done { stop_reason: "stop".into() },
            };
            AgentEventEnvelope { session_id: "sess-mix".into(), event }
        })
        .collect()
}

fn populate_doctor_105_fixture(ws: &TempWorkspace) {
    ws.trust(ApprovalMode::Auto);
    // 40 tools (20 @openmax .py + 20 .toml using $PATH python3)
    for i in 0..20 {
        ws.write_project(
            &format!(".openmax/tools/tool_py_{i:02}.py"),
            format!(
                "# @openmax {{\"description\":\"bench python tool {i:02}\",\"params\":{{\"x\":\"int\"}}}}\ndef run(x: int) -> str:\n    return str(x + {i})\n"
            ),
        );
        ws.write_project(
            &format!(".openmax/tools/tool_sh_{i:02}.toml"),
            format!(
                "name = \"tool_sh_{i:02}\"\ndescription = \"bench path tool {i:02}\"\ncommand = \"python3\"\nargs = [\"-c\", \"print({i})\"]\n"
            ),
        );
    }
    // 35 skills (<= MAX_SKILLS=50, concise descriptions within frozen skills budget)
    for i in 0..35 {
        ws.write_project(
            &format!(".agents/skills/skill-{i:02}/SKILL.md"),
            format!("---\nname: skill-{i:02}\ndescription: Bench skill {i:02}\n---\nRun checklist {i:02}.\n"),
        );
    }
    // 30 hooks (15 pre_tool_use .toml on $PATH sh + 15 post_tool_use @openmax .py)
    for i in 0..15 {
        ws.write_project(
            &format!(".openmax/hooks/hook_pre_{i:02}.toml"),
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"sh\"\nargs = [\"-c\", \"exit 0\"]\n",
        );
        ws.write_project(
            &format!(".openmax/hooks/hook_post_{i:02}.py"),
            "# @openmax {\"event\":\"post_tool_use\",\"tool\":\"read_file\"}\ndef run(ev):\n    return None\n",
        );
    }
    // + 240 KiB unmarked helper script (no @openmax marker in first 32 lines -> head-sniff fast skip)
    let mut helper = String::with_capacity(250_000);
    for i in 0..40 {
        let _ = writeln!(helper, "# shared internal helper module header line {i:02}");
    }
    let chunk = "def _helper_chunk(v: int) -> int:\n    return (v * 31 + 7) & 0xFFFF\n";
    while helper.len() < 245_760 {
        helper.push_str(chunk);
    }
    ws.write_project(".openmax/tools/unmarked_helper_240k.py", &helper);
}

fn build_symbol_2000_line_files(ws: &TempWorkspace) {
    let mut rs = String::with_capacity(90_000);
    rs.push_str("// Synthetic 2000-line Rust engine for [B2] symbol lookup\npub struct OrderEngine;\n\nimpl OrderEngine {\n");
    for i in 0..180 {
        let _ = writeln!(
            rs,
            "    /// Helper stage {i:03}.\n    pub fn stage_{i:03}(&self, x: i64) -> i64 {{\n        let a = x.wrapping_mul({m});\n        let b = a.wrapping_add({i});\n        let c = b ^ 0x5a5a;\n        let d = c.rotate_left(3);\n        let e = d.wrapping_sub({i});\n        let f = e.wrapping_add(1);\n        let g = f ^ a;\n        g\n    }}\n",
            m = i + 3
        );
    }
    rs.push_str(
        "    /// Computes orderbook skew across top levels.\n    pub fn compute_orderbook_skew(&self, bid: f64, ask: f64) -> f64 {\n        (bid - ask) / (bid + ask + 1e-9)\n    }\n",
    );
    for i in 180..190 {
        let _ = writeln!(rs, "    pub fn tail_{i:03}(&self, x: i64) -> i64 {{\n        x + {i}\n    }}\n");
    }
    rs.push_str("}\n");
    assert!(rs.lines().count() >= 2000);
    ws.write_project("src/engine_2000.rs", &rs);

    let mut py = String::with_capacity(90_000);
    py.push_str("# Synthetic 2000-line Python engine for [B2] symbol lookup\nclass OrderEngine:\n");
    for i in 0..180 {
        let _ = writeln!(
            py,
            "    def stage_{i:03}(self, x: int) -> int:\n        \"\"\"Helper stage {i:03}.\"\"\"\n        a = (x * {m}) & 0xFFFFFFFF\n        b = a + {i}\n        c = b ^ 0x5A5A\n        d = (c << 1) + 3\n        e = d - {i}\n        f = e + 1\n        g = f ^ a\n        return g\n",
            m = i + 3
        );
    }
    py.push_str(
        "    def compute_orderbook_skew(self, bid: float, ask: float) -> float:\n        \"\"\"Computes orderbook skew across top levels.\"\"\"\n        return (bid - ask) / (bid + ask + 1e-9)\n",
    );
    for i in 180..190 {
        let _ = writeln!(py, "    def tail_{i:03}(self, x: int) -> int:\n        return x + {i}\n");
    }
    assert!(py.lines().count() >= 2000);
    ws.write_project("src/engine_2000.py", &py);
}

fn populate_impact_radar_repo(ws: &TempWorkspace, file_count: usize) {
    ws.write_project(
        "src/pricing.rs",
        "pub fn compute_tariff_v15(base: i64) -> i64 {\n    base + 1\n}\n",
    );
    let dirs = 25usize;
    let per_dir = file_count.div_ceil(dirs);
    let mut created = 0usize;
    'outer: for d in 0..dirs {
        for f in 0..per_dir {
            if created >= file_count {
                break 'outer;
            }
            let mut body = format!(
                "// package {d:02} module {f:02}\npub fn work_{d:02}_{f:02}(v: i64) -> i64 {{\n    v.wrapping_mul(3).wrapping_add({created})\n}}\n"
            );
            if created == 2 || created == file_count / 2 || created + 1 == file_count {
                body.push_str("pub fn caller_site(v: i64) -> i64 {\n    crate::pricing::compute_tariff_v15(v)\n}\n");
            }
            ws.write_project(&format!("src/pkg_{d:02}/mod_{f:02}.rs"), &body);
            created += 1;
        }
    }
}

async fn verify_redactor_public_api_e2e(
    creds: &[(String, String)],
    clean: &str,
    dirty: &str,
) -> (f64, usize) {
    let ws = TempWorkspace::new("perf-redact-e2e");
    let mut prov_map = serde_json::Map::new();
    for (i, (_, secret)) in creds.iter().enumerate() {
        prov_map.insert(
            format!("cred_{i:02}"),
            json!({"base_url": "http://127.0.0.1:9/v1", "api_key": secret}),
        );
    }
    ws.write_providers(json!({"providers": Value::Object(prov_map)}));
    ws.configure_chat("http://127.0.0.1:9/v1", ApprovalMode::Auto, 65_536);

    let (core, mut rx, id) = ws.core_session();

    // 1. Dirty 64 KiB payload with 16 embedded secrets across 32 credentials.
    ws.write_project(
        ".openmax/hooks/redact_probe.json",
        json!({
            "event": "user_prompt_submit",
            "match": {"field": "text", "regex": "^probe_redact$"},
            "deny": dirty
        })
        .to_string(),
    );
    let t0 = Instant::now();
    let evs = drive_turn(&core, &mut rx, &id, &ws.project, "probe_redact").await;
    let dirty_ms = t0.elapsed().as_secs_f64() * 1e3;
    let err_msg = evs
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .expect("user_prompt_submit hook must block with Error event");
    let mut redacted_hits = 0usize;
    for (i, (_, secret)) in creds.iter().enumerate() {
        assert!(
            !err_msg.contains(secret.as_str()),
            "public API redactor leaked credential cred_{i:02}"
        );
        if i % 2 == 0 {
            let marker = format!("[redacted provider cred_{i:02} api_key]");
            assert!(err_msg.contains(&marker), "missing redaction marker {marker}");
            redacted_hits += 1;
        }
    }
    assert_eq!(redacted_hits, 16);

    // 2. Clean 64 KiB payload passes through unredacted.
    ws.write_project(
        ".openmax/hooks/redact_probe.json",
        json!({
            "event": "user_prompt_submit",
            "match": {"field": "text", "regex": "^probe_clean$"},
            "deny": clean
        })
        .to_string(),
    );
    let evs_clean = drive_turn(&core, &mut rx, &id, &ws.project, "probe_clean").await;
    let clean_msg = evs_clean
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .expect("clean probe must emit Error event");
    assert!(clean_msg.contains(clean) && !clean_msg.contains("[redacted "));
    (dirty_ms, redacted_hits)
}

#[test]
fn regression_utf8_swar_replay_and_envelope_json_parity() {
    let ws = TempWorkspace::new("reg-utf8-swar");
    let events = build_utf8_replay_events(64);
    let log_path = ws.root.join("events.jsonl");
    let mut raw = String::from("{\"format\":\"openmax-events/1\"}\n");
    let mut expected = String::new();
    for env in &events {
        let line = env.to_json_line().unwrap();
        let mut buf = Vec::new();
        env.write_json_line(&mut buf).unwrap();
        assert_eq!(line.as_bytes(), buf.as_slice());
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["session_id"].as_str(), Some("sess-utf8"));
        raw.push_str(&line);
        raw.push('\n');
        expected.push_str(&line);
        expected.push('\n');
    }
    std::fs::write(&log_path, &raw).unwrap();
    let mut out = Vec::new();
    sessions::replay_events(&log_path, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), expected);

    // Also verify all 10 mixed envelope variants produce valid JSON with exact write_json_line parity.
    let mixed = build_mixed_envelopes(20);
    let mut reuse = Vec::with_capacity(512);
    for env in &mixed {
        let s = env.to_json_line().unwrap();
        reuse.clear();
        env.write_json_line(&mut reuse).unwrap();
        assert_eq!(s.as_bytes(), reuse.as_slice());
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["session_id"].as_str(), Some("sess-mix"));
        assert!(v["type"].is_string());
    }
}

#[test]
fn regression_b2_symbol_read_and_b1_impact_radar() {
    let rt = bench_rt();
    let ws = TempWorkspace::new("reg-b1-b2");
    build_symbol_2000_line_files(&ws);
    populate_impact_radar_repo(&ws, 25);
    let (cancel, caps) = (Arc::new(CancelToken::default()), OutputCaps::default());

    rt.block_on(async {
        let rs_sym = tools::execute(
            "read_file",
            &json!({"path": "src/engine_2000.rs", "symbol": "OrderEngine::compute_orderbook_skew"}),
            &ws.data,
            &ws.project,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            rs_sym.ok
                && rs_sym.output.contains("pub fn compute_orderbook_skew")
                && !rs_sym.output.contains("pub fn stage_000"),
            "rs_sym={}",
            rs_sym.output
        );

        let py_sym = tools::execute(
            "read_file",
            &json!({"path": "src/engine_2000.py", "symbol": "OrderEngine.compute_orderbook_skew"}),
            &ws.data,
            &ws.project,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            py_sym.ok
                && py_sym.output.contains("def compute_orderbook_skew")
                && !py_sym.output.contains("def stage_000"),
            "py_sym={}",
            py_sym.output
        );

        let ed = tools::execute(
            "edit_file",
            &json!({
                "path": "src/pricing.rs",
                "old_string": "pub fn compute_tariff_v15(base: i64) -> i64 {",
                "new_string": "pub fn compute_tariff_v15(base: i64, tax: i64) -> i64 {"
            }),
            &ws.data,
            &ws.project,
            caps,
            cancel,
        )
        .await;
        assert!(
            ed.ok && !ed.output.contains("[impact:") && !ed.output.contains("[test:"),
            "edit_file must succeed cleanly without speculative nudges: {}",
            ed.output
        );
    });
}

#[test]
fn regression_doctor_105_ext_and_redactor_e2e() {
    let ws = TempWorkspace::new("reg-doc-105");
    populate_doctor_105_fixture(&ws);
    let findings = doctor::check(&ws.project, &ws.data);
    assert!(
        !doctor::has_errors(&findings),
        "unexpected doctor errors: {findings:?}"
    );
    let ok_count = findings
        .iter()
        .filter(|f| matches!(f.status, doctor::Status::Ok(_)))
        .count();
    assert!(ok_count >= 105, "expected >=105 Ok findings, got {ok_count}");

    let (creds, clean, dirty) = build_redact_fixture();
    let mirror = TeddyRedactorMirror::new(&creds);
    assert!(matches!(mirror.redact(&clean), Cow::Borrowed(_)));
    let redacted = mirror.redact(&dirty);
    for (i, (_, s)) in creds.iter().enumerate() {
        assert!(!redacted.contains(s.as_str()));
        if i % 2 == 0 {
            assert!(redacted.contains(&format!("[redacted provider cred_{i:02} api_key]")));
        }
    }
    bench_rt().block_on(async {
        let (_, hits) = verify_redactor_public_api_e2e(&creds, &clean, &dirty).await;
        assert_eq!(hits, 16);
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn hft_v15_release_benchmark_matrix() {
    let rt = bench_rt();
    let (cancel, caps) = (Arc::new(CancelToken::default()), OutputCaps::default());
    let mut table = String::with_capacity(4096);
    table.push_str("\n=== Apex v15 HFT 100x Release Microbenchmark Matrix ===\n");
    table.push_str("| Benchmark | Latency / Throughput | Target | Status |\n");
    table.push_str("| --- | --- | --- | --- |\n");

    let push_row = |buf: &mut String, name: &str, metric: String, target: &str, pass: bool| {
        let status = if pass { "PASS" } else { "CHECK" };
        let _ = writeln!(buf, "| {name} | {metric} | {target} | {status} |");
    };

    // 1. providers::redact (Teddy SIMD): 64 KiB clean miss + 64 KiB 16 secret hits across 32 creds + E2E public API check
    {
        let (creds, clean, dirty) = build_redact_fixture();
        let redactor = TeddyRedactorMirror::new(&creds);
        let miss_us = measure_us(100, 5_000, || {
            let out = redactor.redact(black_box(&clean));
            debug_assert!(matches!(out, Cow::Borrowed(_)));
            black_box(out.len());
        });
        let miss_gbs = (clean.len() as f64) / (miss_us * 1_000.0);
        push_row(
            &mut table,
            "`providers::redact` Teddy SIMD (64 KiB clean miss, 32 creds)*",
            format!("{miss_us:.2} µs/op ({miss_gbs:.2} GB/s)"),
            "< 20 µs/op (> 3 GB/s)",
            miss_us < 20.0,
        );

        let hit_us = measure_us(50, 1_000, || {
            let out = redactor.redact(black_box(&dirty));
            debug_assert!(matches!(out, Cow::Owned(_)));
            black_box(out.len());
        });
        let hit_gbs = (dirty.len() as f64) / (hit_us * 1_000.0);
        push_row(
            &mut table,
            "`providers::redact` Teddy SIMD (64 KiB, 16 hits / 32 creds)*",
            format!("{hit_us:.2} µs/op ({hit_gbs:.2} GB/s)"),
            "< 500 µs/op",
            hit_us < 500.0,
        );

        let (e2e_ms, hits) = rt.block_on(verify_redactor_public_api_e2e(&creds, &clean, &dirty));
        push_row(
            &mut table,
            "`agent::start_turn` Redactor E2E (64 KiB, 16 hits / 32 creds)",
            format!("{e2e_ms:.2} ms/turn ({hits}/16 redacted, 0 leaks)"),
            "16/16 redacted, 0 leaks",
            hits == 16,
        );
    }

    // 2. recall::recall (Borrowed + Streaming BM25 + find_ci): 12 sessions x 30 heavy msgs (16 KiB reasoning_details + images)
    {
        let ws = TempWorkspace::new("bench-recall-v15");
        let (core, _rx) = ws.core();
        let b64_blob = "QWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU2Nzg5+/".repeat(320); // ~16 KiB
        let raw_reasoning = serde_json::value::to_raw_value(&json!([
            {
                "type": "reasoning",
                "id": "rs_heavy",
                "encrypted_content": b64_blob,
                "summary": [{"type": "summary_text", "text": "inspected hot path allocations"}]
            },
            {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Applied streaming BM25 update."}]
            }
        ]))
        .unwrap();
        let img = Image {
            mime: "image/png".into(),
            data: "iVBORw0KGgoAAAANSUhEUgAA".repeat(170), // ~4 KiB base64 payload
            width: 800,
            height: 600,
            label: Some("flamegraph.png".into()),
        };
        for s_idx in 0..12 {
            let sid = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
            let mut msgs = Vec::with_capacity(30);
            for m_idx in 0..15 {
                let mut u = if s_idx % 4 == 0 && m_idx == 7 {
                    ChatMessage::user(format!(
                        "Session {s_idx} msg {m_idx}: profiling crates/core/src/Café_Engine.rs latency spike in PrefixHasher"
                    ))
                } else {
                    ChatMessage::user(format!(
                        "Session {s_idx} msg {m_idx}: routine maintenance across module_{m_idx:02}.rs {}",
                        "context ".repeat(24)
                    ))
                };
                if m_idx % 3 == 0 {
                    u.images = Some(vec![img.clone()]);
                }
                msgs.push(u);

                let mut a = if s_idx % 4 == 0 && m_idx == 7 {
                    ChatMessage::assistant(
                        Some(format!(
                            "Eliminated quadratic allocation in PrefixHasher and RingDigest pipeline (session {s_idx})."
                        )),
                        None,
                    )
                } else {
                    ChatMessage::assistant(
                        Some(format!(
                            "Completed step {m_idx} in session {s_idx}: {}",
                            "verified ".repeat(24)
                        )),
                        None,
                    )
                };
                a.reasoning_details = Some(raw_reasoning.clone());
                a.reasoning_origin = Some("anthropic:claude".into());
                msgs.push(a);
            }
            assert!(sessions::save_messages(&core, &sid, &msgs, &mut 0, true));
        }

        let mut last_scanned = 0usize;
        let mut last_hits = 0usize;
        let recall_us = measure_us(2, 20, || {
            let rep = recall::recall(&core, &ws.project, "path:CRATES/CORE prefixhasher ringdigest").unwrap();
            last_scanned = rep.sessions_scanned;
            last_hits = rep.hits.len();
            black_box(&rep.hits);
        });
        assert_eq!(last_scanned, 12);
        assert!(last_hits >= 1);
        let recall_ms = recall_us / 1_000.0;
        push_row(
            &mut table,
            "`recall::recall` (12 sess × 30 heavy msgs, 16 KiB reasoning + imgs)",
            format!("{recall_ms:.2} ms/op ({last_scanned} sess, {last_hits} hits)"),
            "< 25 ms/op",
            recall_ms < 25.0,
        );
    }

    // 3. sessions::replay_events (UTF-8 SWAR): 5,000 UTF-8 events (…, ✓, ❯, café)
    {
        let ws = TempWorkspace::new("bench-replay-utf8");
        let log_path = ws.root.join("utf8_events.jsonl");
        let events = build_utf8_replay_events(5_000);
        let mut raw = String::with_capacity(600_000);
        raw.push_str("{\"format\":\"openmax-events/1\"}\n");
        for env in &events {
            raw.push_str(&env.to_json_line().unwrap());
            raw.push('\n');
        }
        std::fs::write(&log_path, &raw).unwrap();
        let replay_us = measure_us(3, 50, || {
            sessions::replay_events(&log_path, &mut std::io::sink()).unwrap();
        });
        let ns_per_ev = replay_us * 1_000.0 / 5_000.0;
        push_row(
            &mut table,
            "`sessions::replay_events` UTF-8 SWAR (5,000 events: …, ✓, ❯, café)",
            format!("{replay_us:.1} µs/op ({ns_per_ev:.1} ns/event)"),
            "< 1,000 µs/op (< 200 ns/ev)",
            replay_us < 1_000.0,
        );
    }

    // 4. AgentEventEnvelope::to_json_line & write_json_line (Zero-flatten manual serializer): 10,000 mixed events
    {
        let events = build_mixed_envelopes(10_000);
        let mut bytes_sink = 0usize;
        let to_line_us = measure_us(3, 25, || {
            let mut acc = 0usize;
            for env in &events {
                acc = acc.wrapping_add(env.to_json_line().unwrap().len());
            }
            bytes_sink = black_box(acc);
        });
        assert!(bytes_sink > 0);
        let ns_per_ev = to_line_us * 1_000.0 / 10_000.0;
        push_row(
            &mut table,
            "`AgentEventEnvelope::to_json_line` (10,000 mixed events)",
            format!("{to_line_us:.1} µs/op ({ns_per_ev:.1} ns/event)"),
            "< 2,000 µs/op (< 200 ns/ev)",
            to_line_us < 2_000.0,
        );

        let mut scratch = Vec::with_capacity(512);
        let write_line_us = measure_us(3, 25, || {
            let mut acc = 0usize;
            for env in &events {
                scratch.clear();
                env.write_json_line(&mut scratch).unwrap();
                acc = acc.wrapping_add(scratch.len());
            }
            bytes_sink = black_box(acc);
        });
        assert!(bytes_sink > 0);
        let write_ns = write_line_us * 1_000.0 / 10_000.0;
        push_row(
            &mut table,
            "`AgentEventEnvelope::write_json_line` (10,000 mixed, reused buf)",
            format!("{write_line_us:.1} µs/op ({write_ns:.1} ns/event)"),
            "< 1,500 µs/op (< 150 ns/ev)",
            write_line_us < 1_500.0,
        );
    }

    // 5. doctor::check (Single-pass + d_type + $PATH cache): 105 extensions + 240 KiB unmarked helper
    {
        let ws = TempWorkspace::new("bench-doctor-105");
        populate_doctor_105_fixture(&ws);
        let check0 = doctor::check(&ws.project, &ws.data);
        assert!(!doctor::has_errors(&check0), "doctor errors: {check0:?}");
        let n_findings = check0.len();
        let doc_us = measure_us(3, 30, || {
            let f = doctor::check(&ws.project, &ws.data);
            black_box(f.len());
        });
        let doc_ms = doc_us / 1_000.0;
        push_row(
            &mut table,
            "`doctor::check` (105 ext: 40T/35S/30H + 240 KiB unmarked helper)",
            format!("{doc_ms:.2} ms/op ({n_findings} findings)"),
            "< 5.0 ms/op",
            doc_ms < 5.0,
        );
    }

    // 6. Self-Ext Warm Python vs Cold Python (N=100 vs N=10)
    // 7. Self-Ext Warm /bin/sh vs Cold /bin/sh (N=50 vs N=15)
    {
        let ws = TempWorkspace::new("bench-self-ext");
        ws.write_project(
            ".openmax/tools/warm_py.py",
            "# @openmax {\"description\":\"warm python bench\",\"params\":{\"n\":\"int\"}}\ndef run(n: int) -> str:\n    return f\"py:{n * 2}\"\n",
        );
        ws.write_project(
            ".openmax/tools/cold_py.py",
            "# @openmax {\"description\":\"cold python bench\",\"isolate\":true,\"params\":{\"n\":\"int\"}}\ndef run(n: int) -> str:\n    return f\"py:{n * 2}\"\n",
        );
        ws.write_project(
            ".openmax/tools/warm_sh.sh",
            "# @openmax {\"description\":\"warm sh bench\",\"params\":{\"msg\":\"str\"}}\nread -r line\nprintf 'sh:%s\\n' \"$line\"\n",
        );
        ws.write_project(
            ".openmax/tools/cold_sh.sh",
            "# @openmax {\"description\":\"cold sh bench\",\"isolate\":true,\"params\":{\"msg\":\"str\"}}\nread -r line\nprintf 'sh:%s\\n' \"$line\"\n",
        );
        let reg = Registry::build(&ws.data, &ws.project);
        assert!(
            reg.get("warm_py").is_some()
                && reg.get("cold_py").is_some()
                && reg.get("warm_sh").is_some()
                && reg.get("cold_sh").is_some(),
            "broken tools: {:?}",
            reg.broken
        );

        rt.block_on(async {
            // Warm Python (N=100) vs Cold Python (N=10)
            for i in 0..5 {
                let r = reg.execute("warm_py", &json!({"n": i}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.trim() == format!("py:{}", i * 2), "warm_py={}", r.output);
            }
            let t0 = Instant::now();
            for i in 0..100 {
                let r = reg.execute("warm_py", &json!({"n": i}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.trim() == format!("py:{}", i * 2));
            }
            let warm_py_us = t0.elapsed().as_secs_f64() * 1e6 / 100.0;

            let c0 = reg.execute("cold_py", &json!({"n": 1}), &ws.data, &ws.project, caps, cancel.clone()).await;
            assert!(c0.ok && c0.output.trim() == "py:2", "cold_py={}", c0.output);
            let t1 = Instant::now();
            for i in 0..10 {
                let r = reg.execute("cold_py", &json!({"n": i}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.trim() == format!("py:{}", i * 2));
            }
            let cold_py_us = t1.elapsed().as_secs_f64() * 1e6 / 10.0;
            let py_speedup = cold_py_us / warm_py_us;
            push_row(
                &mut table,
                "Self-Ext Warm Python (`N=100`) vs Cold Python (`N=10`)",
                format!(
                    "{warm_py_us:.1} µs/call warm vs {:.2} ms/call cold ({py_speedup:.0}×)",
                    cold_py_us / 1_000.0
                ),
                "< 100 µs/call, > 500×",
                warm_py_us < 100.0 && py_speedup > 500.0,
            );

            // Warm /bin/sh (N=50) vs Cold /bin/sh (N=15)
            for _ in 0..3 {
                let r = reg.execute("warm_sh", &json!({"msg": "ok"}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.contains("sh:") && r.output.contains("ok"), "warm_sh={}", r.output);
            }
            let t2 = Instant::now();
            for i in 0..50 {
                let r = reg.execute("warm_sh", &json!({"msg": format!("m{i}")}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.contains("sh:"));
            }
            let warm_sh_ms = t2.elapsed().as_secs_f64() * 1e3 / 50.0;

            for _ in 0..2 {
                let r = reg.execute("cold_sh", &json!({"msg": "ok"}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.contains("sh:"), "cold_sh={}", r.output);
            }
            let t3 = Instant::now();
            for i in 0..15 {
                let r = reg.execute("cold_sh", &json!({"msg": format!("m{i}")}), &ws.data, &ws.project, caps, cancel.clone()).await;
                assert!(r.ok && r.output.contains("sh:"));
            }
            let cold_sh_ms = t3.elapsed().as_secs_f64() * 1e3 / 15.0;
            let sh_speedup = cold_sh_ms / warm_sh_ms;
            push_row(
                &mut table,
                "Self-Ext Warm `/bin/sh` (`N=50`) vs Cold `/bin/sh` (`N=15`)",
                format!(
                    "{warm_sh_ms:.3} ms/call ({:.0} µs) warm vs {cold_sh_ms:.2} ms/call cold ({sh_speedup:.1}×)",
                    warm_sh_ms * 1_000.0
                ),
                "< 0.5 ms/call warm",
                warm_sh_ms < 0.5,
            );
        });
    }

    // 8. Workspace grep (regex::bytes + Arc<[IgLevel]> DFS walk): 2,000 synthetic source files
    {
        let ws = TempWorkspace::new("bench-grep-2000");
        std::fs::create_dir_all(ws.project.join(".git")).unwrap();
        ws.write_project(".gitignore", "target/\n*.bak\n");
        let body = "fn compute_lane(x: usize) -> usize { x.wrapping_mul(31).wrapping_add(7) }\n".repeat(30);
        for d in 0..50 {
            if d % 10 == 0 {
                ws.write_project(&format!("src/pkg_{d:02}/.gitignore"), "*.tmp\n");
            }
            for f in 0..40 {
                let mut content = body.clone();
                if (d == 12 && f == 7) || (d == 37 && f == 19) || (d == 49 && f == 39) {
                    content.push_str("pub fn rare_hft_needle_v15() -> u64 { 0xCAFE }\n");
                }
                let ext = if f % 5 == 0 { "py" } else { "rs" };
                ws.write_project(&format!("src/pkg_{d:02}/mod_{f:02}.{ext}"), &content);
            }
        }
        let grep_us = rt.block_on(async {
            measure_us(2, 15, || {
                let out = rt_block(tools::execute(
                    "grep",
                    &json!({"pattern": "rare_hft_needle_v15"}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok && out.output.contains("rare_hft_needle_v15"));
            })
        });
        let grep_ms = grep_us / 1_000.0;
        push_row(
            &mut table,
            "Workspace `grep` (`regex::bytes` + `Arc<[IgLevel]>`, 2,000 files)",
            format!("{grep_ms:.2} ms/op"),
            "< 30 ms/op",
            grep_ms < 30.0,
        );
    }

    // 9. Workspace read_file(symbol=...) ([B2]): 2,000-line Rust & Python files
    {
        let ws = TempWorkspace::new("bench-b2-sym");
        build_symbol_2000_line_files(&ws);
        let (rs_us, py_us) = rt.block_on(async {
            let rs_u = measure_us(5, 100, || {
                let out = rt_block(tools::execute(
                    "read_file",
                    &json!({"path": "src/engine_2000.rs", "symbol": "OrderEngine::compute_orderbook_skew"}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok && out.output.contains("pub fn compute_orderbook_skew"));
            });
            let py_u = measure_us(5, 100, || {
                let out = rt_block(tools::execute(
                    "read_file",
                    &json!({"path": "src/engine_2000.py", "symbol": "OrderEngine.compute_orderbook_skew"}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok && out.output.contains("def compute_orderbook_skew"));
            });
            (rs_u, py_u)
        });
        push_row(
            &mut table,
            "Workspace `read_file(symbol=...)` `[B2]` (2,000L Rust / Python)",
            format!("{rs_us:.1} µs/op Rust, {py_us:.1} µs/op Python"),
            "< 500 µs/op",
            rs_us < 500.0 && py_us < 500.0,
        );
    }

    // 10. Post-edit Symbol Impact Radar ([B1]): 500-file repo signature edit via edit_file
    {
        let ws = TempWorkspace::new("bench-b1-impact");
        populate_impact_radar_repo(&ws, 500);
        let mut toggle = false;
        let impact_us = rt.block_on(async {
            measure_us(2, 20, || {
                let (old, new) = if toggle {
                    (
                        "pub fn compute_tariff_v15(base: i64, tax: i64) -> i64 {",
                        "pub fn compute_tariff_v15(base: i64) -> i64 {",
                    )
                } else {
                    (
                        "pub fn compute_tariff_v15(base: i64) -> i64 {",
                        "pub fn compute_tariff_v15(base: i64, tax: i64) -> i64 {",
                    )
                };
                toggle = !toggle;
                let out = rt_block(tools::execute(
                    "edit_file",
                    &json!({"path": "src/pricing.rs", "old_string": old, "new_string": new}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(
                    out.ok && !out.output.contains("[impact:") && !out.output.contains("[test:"),
                    "edit_file must succeed cleanly without speculative nudges: {}",
                    out.output
                );
            })
        });
        let impact_ms = impact_us / 1_000.0;
        push_row(
            &mut table,
            "Clean edit_file (500-file repo sig edit, zero radar bloat)",
            format!("{impact_ms:.2} ms/op"),
            "< 5.0 ms/op",
            impact_ms < 5.0,
        );
    }

    // 11. Direct execve bash bypass (/bin/true, /bin/echo hi) & shell builtins (true, echo hi), N=50
    {
        let ws = TempWorkspace::new("bench-bash-execve");
        let true_bin = if Path::new("/bin/true").is_file() {
            "/bin/true"
        } else if Path::new("/usr/bin/true").is_file() {
            "/usr/bin/true"
        } else {
            "uname -s"
        };
        let echo_bin = if Path::new("/bin/echo").is_file() {
            "/bin/echo hi"
        } else if Path::new("/usr/bin/echo").is_file() {
            "/usr/bin/echo hi"
        } else {
            "uname -s"
        };
        rt.block_on(async {
            let direct_true_ms = measure_us(3, 50, || {
                let out = rt_block(tools::execute(
                    "bash",
                    &json!({"command": true_bin}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok, "direct true failed: {}", out.output);
            }) / 1_000.0;

            let direct_echo_ms = measure_us(3, 50, || {
                let out = rt_block(tools::execute(
                    "bash",
                    &json!({"command": echo_bin}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok && !out.output.is_empty(), "direct echo failed: {}", out.output);
            }) / 1_000.0;

            let shell_true_ms = measure_us(3, 50, || {
                let out = rt_block(tools::execute(
                    "bash",
                    &json!({"command": "true"}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok, "shell true failed: {}", out.output);
            }) / 1_000.0;

            let shell_echo_ms = measure_us(3, 50, || {
                let out = rt_block(tools::execute(
                    "bash",
                    &json!({"command": "echo hi"}),
                    &ws.data,
                    &ws.project,
                    caps,
                    cancel.clone(),
                ));
                assert!(out.ok && out.output.contains("hi"), "shell echo failed: {}", out.output);
            }) / 1_000.0;

            push_row(
                &mut table,
                "Direct `execve` bash bypass (`N=50`: `/bin/true` / `/bin/echo hi`)",
                format!("{direct_true_ms:.2} ms (`{true_bin}`), {direct_echo_ms:.2} ms (`{echo_bin}`)"),
                "< 2.5 ms/call",
                direct_true_ms < 2.5 && direct_echo_ms < 2.5,
            );
            push_row(
                &mut table,
                "Bash shell builtin baseline (`N=50`: `true` / `echo hi`)",
                format!(
                    "{shell_true_ms:.2} ms (`true`), {shell_echo_ms:.2} ms (`echo hi`) — bypass {:.2}×",
                    shell_true_ms / direct_true_ms
                ),
                "baseline vs bypass",
                true,
            );
        });
    }

    // 12. Stateful py kernel warm cell execution (N=50, reused capture FD via Registry::execute)
    {
        let ws = TempWorkspace::new("bench-py-kernel");
        let py_reg = Registry::builtin_only();
        let py_ms = rt.block_on(async {
            let init = py_reg
                .execute("py", &json!({"code": "acc = 0\nacc"}), &ws.data, &ws.project, caps, cancel.clone())
                .await;
            assert!(init.ok && init.output.trim() == "0", "py init failed: {}", init.output);
            for k in 1..=3 {
                let r = py_reg
                    .execute("py", &json!({"code": "acc += 1\nacc"}), &ws.data, &ws.project, caps, cancel.clone())
                    .await;
                assert!(r.ok && r.output.trim() == k.to_string(), "py warmup={}", r.output);
            }
            let t0 = Instant::now();
            for k in 4..=53 {
                let r = py_reg
                    .execute("py", &json!({"code": "acc += 1\nacc"}), &ws.data, &ws.project, caps, cancel.clone())
                    .await;
                assert!(r.ok && r.output.trim() == k.to_string(), "py cell {k}={}", r.output);
            }
            t0.elapsed().as_secs_f64() * 1e3 / 50.0
        });
        push_row(
            &mut table,
            "Stateful `py` kernel warm cell (`N=50`, reused capture FD)",
            format!("{py_ms:.3} ms/call ({:.0} µs/call)", py_ms * 1_000.0),
            "< 3.0 ms/call",
            py_ms < 3.0,
        );
    }

    table.push_str("* `providers::Redactor` / `providers::redact` are `pub(crate)`; pure Teddy SIMD µs/op & GB/s rows mirror `providers::Redactor::redact` verbatim while the E2E row verifies the live `Core::redactor()` path through `agent::start_turn`.\n");
    print!("{table}");
}
