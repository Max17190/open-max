//! Run with: `cargo test -p open-max-core --release --test perf_bench -- --ignored --nocapture`
#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::Arc;
use std::time::Instant;

use common::{tool_call_msg, TempWorkspace};
use open_max_core::client::ChatClient;
use open_max_core::config::Settings;
use open_max_core::providers;
use open_max_core::registry::Registry;
use open_max_core::sessions;
use open_max_core::state::{CancelToken, Core};
use open_max_core::tools::{self, OutputCaps};
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use serde_json::json;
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
