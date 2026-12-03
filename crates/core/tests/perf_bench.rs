//! Reproducible hot-path micro-benchmarks for `open-max-core`.
//!
//! Run with:
//! `cargo test -p open-max-core --release --test perf_bench -- --ignored --nocapture`
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::Instant;

use open_max_core::client::ChatClient;
use open_max_core::config::Settings;
use open_max_core::providers;
use open_max_core::registry::Registry;
use open_max_core::sessions;
use open_max_core::state::{CancelToken, Core};
use open_max_core::tools::{self, OutputCaps};
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage, ToolCall, ToolCallFunction};
use serde_json::json;

fn bench<F: FnMut()>(name: &str, warmup: usize, iters: usize, mut f: F) {
    for _ in 0..warmup {
        f();
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        f();
    }
    let dt = t0.elapsed();
    let per_op_us = dt.as_secs_f64() * 1e6 / iters as f64;
    println!(
        "BENCH {name:<36} {per_op_us:>10.2} us/op  ({:.2} ms / {iters} iters)",
        dt.as_secs_f64() * 1e3
    );
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_token_estimation_reasoning_details() {
    let b64_blob = "QWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXowMTIzNDU2Nzg5+/".repeat(800);
    let raw_items = json!([
        {"type": "reasoning", "id": "rs_1", "encrypted_content": b64_blob, "summary": [{"type": "summary_text", "text": "analyzed hot paths"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Here is the fix."}]},
        {"type": "function_call", "call_id": "call_1", "name": "edit_file", "arguments": "{\"path\":\"src/lib.rs\"}"}
    ]);
    let raw = serde_json::value::to_raw_value(&raw_items).unwrap();
    let msgs: Vec<ChatMessage> = (0..40)
        .map(|i| {
            let mut m = ChatMessage::assistant(
                Some(format!("Turn {i} summary text.")),
                Some(vec![ToolCall {
                    id: format!("call_{i}"),
                    kind: "function".into(),
                    function: ToolCallFunction {
                        name: "edit_file".into(),
                        arguments: "{\"path\":\"src/lib.rs\"}".into(),
                    },
                    extra_content: None,
                }]),
            );
            m.reasoning_details = Some(raw.clone());
            m.reasoning_origin = Some("anthropic:claude".into());
            m
        })
        .collect();

    let mut sink = 0usize;
    bench("estimated_tokens_40x40KB_reasoning", 5, 100, || {
        let sum: usize = msgs.iter().map(ChatMessage::estimated_tokens).sum();
        sink = sink.wrapping_add(sum);
    });
    assert!(sink > 0);
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_anthropic_stream_and_stamp() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Build a realistic 60-message / ~250 KB conversation with signed thinking blocks.
        let mut messages = vec![ChatMessage::system("You are a concise coding agent.\n".repeat(40))];
        for i in 0..30 {
            messages.push(ChatMessage::user(format!("Step {i}: inspect module_{i}.rs and explain.\n{}", "context line ".repeat(60))));
            let mut a = ChatMessage::assistant(
                Some(format!("Analyzed module_{i}.rs in detail. {}", "finding ".repeat(80))),
                None,
            );
            a.reasoning_origin = Some("http://127.0.0.1|claude-test".into());
            messages.push(a);
        }
        messages.push(ChatMessage::user("Now apply the optimization."));
        let tools_json = serde_json::to_string(tools::tool_schemas()).unwrap();

        // Build a 120-event Anthropic SSE response with thinking + text blocks so `stamp` runs.
        let mut sse = String::new();
        sse.push_str("data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5000,\"output_tokens\":1}}}\n\n");
        sse.push_str("data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n");
        for i in 0..60 {
            sse.push_str(&format!("data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"thought chunk {i} \"}}}}\n\n"));
        }
        sse.push_str("data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc123\"}}\n\n");
        sse.push_str("data: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
        sse.push_str("data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
        for i in 0..60 {
            sse.push_str(&format!("data: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"answer token {i} \"}}}}\n\n"));
        }
        sse.push_str("data: {\"type\":\"content_block_stop\",\"index\":1}\n\n");
        sse.push_str("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":200}}\n\n");
        sse.push_str("data: {\"type\":\"message_stop\"}\n\n");

        let resp_bytes: Arc<Vec<u8>> = Arc::new(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes(),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let resp_srv = resp_bytes.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let resp = resp_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut got = Vec::new();
                    let mut need = None;
                    loop {
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        if n == 0 { return; }
                        got.extend_from_slice(&buf[..n]);
                        if need.is_none() {
                            if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                                let cl: usize = std::str::from_utf8(&got[..end])
                                    .unwrap_or("")
                                    .lines()
                                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|s| s.trim().parse().unwrap_or(0)))
                                    .unwrap_or(0);
                                need = Some(end + 4 + cl);
                            }
                        }
                        if need.is_some_and(|t| got.len() >= t) {
                            break;
                        }
                    }
                    let _ = sock.write_all(&resp).await;
                });
            }
        });

        let data = std::env::temp_dir().join(format!("openmax-perf-anth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("providers.json"),
            json!({"providers":{"native":{"base_url":format!("http://{addr}/v1"),"api_key":"k","wire_api":"anthropic"}}}).to_string(),
        )
        .unwrap();
        let settings = Settings {
            provider: Some("native".into()),
            model: "claude-test".into(),
            context_tokens: Some(200_000),
            max_tokens: 4096,
            ..Settings::default()
        };
        let client = ChatClient::from_endpoint(&providers::resolve(&settings, &data).unwrap());
        let cancel = Arc::new(CancelToken::default());

        // Warmup
        for _ in 0..3 {
            let r = client.stream_chat(&messages, 4096, &tools_json, cancel.clone(), |_| {}).await.unwrap();
            assert!(r.reasoning_details.is_some());
        }
        let iters = 30;
        let t0 = Instant::now();
        for _ in 0..iters {
            let r = client.stream_chat(&messages, 4096, &tools_json, cancel.clone(), |_| {}).await.unwrap();
            assert!(r.reasoning_details.is_some());
        }
        let dt = t0.elapsed();
        println!(
            "BENCH {:<36} {:>10.2} us/op  ({:.2} ms / {iters} iters)",
            "anthropic_serialize_stream_stamp",
            dt.as_secs_f64() * 1e6 / iters as f64,
            dt.as_secs_f64() * 1e3
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&data);
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_chat_sse_large_chunk() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Single large 1000-line SSE body sent in one write so `read_sse` sees multi-line chunks.
        let mut sse = String::with_capacity(120_000);
        for i in 0..1000 {
            sse.push_str(&format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i} \"}}}}]}}\n\n"
            ));
        }
        sse.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        let resp_bytes: Arc<Vec<u8>> = Arc::new(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            )
            .into_bytes(),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let resp_srv = resp_bytes.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let resp = resp_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(&resp).await;
                });
            }
        });

        let client = ChatClient::new(format!("http://{addr}"), None, "gpt-test".into(), None, 4096);
        let cancel = Arc::new(CancelToken::default());
        let msgs = [ChatMessage::user("hi")];

        for _ in 0..3 {
            let r = client.stream_chat(&msgs, 4096, "[]", cancel.clone(), |_| {}).await.unwrap();
            assert!(!r.content.is_empty());
        }
        let iters = 30;
        let t0 = Instant::now();
        for _ in 0..iters {
            let r = client.stream_chat(&msgs, 4096, "[]", cancel.clone(), |_| {}).await.unwrap();
            assert!(r.content.len() > 5000);
        }
        let dt = t0.elapsed();
        println!(
            "BENCH {:<36} {:>10.2} us/op  ({:.2} ms / {iters} iters)",
            "chat_sse_1000_lines",
            dt.as_secs_f64() * 1e6 / iters as f64,
            dt.as_secs_f64() * 1e3
        );
        srv.abort();
    });
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_fs_tools_grep_glob_listdir_map() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let root = std::env::temp_dir().join(format!("openmax-perf-fs-{}", uuid::Uuid::new_v4()));
    let data = root.join(".data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();

    // Build a realistic 1,000-file repo across 50 directories (~4 KB each = ~4 MB).
    let body = "fn helper_value(x: usize) -> usize { x.wrapping_mul(31).wrapping_add(7) }\n".repeat(55);
    for d in 0..50 {
        let dir = root.join(format!("src/pkg_{d:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..20 {
            let mut content = body.clone();
            if d == 37 && f == 13 {
                content.push_str("pub fn rare_needle_sentinel_xyz() -> u64 { 42 }\n");
            }
            let ext = if f % 4 == 0 { "toml" } else { "rs" };
            std::fs::write(dir.join(format!("mod_{f:02}.{ext}")), &content).unwrap();
        }
    }
    let big_dir = root.join("flat_500");
    std::fs::create_dir_all(&big_dir).unwrap();
    for i in 0..500 {
        std::fs::write(big_dir.join(format!("entry_{i:04}.txt")), "x").unwrap();
    }

    let cancel = Arc::new(CancelToken::default());
    let caps = OutputCaps::default();

    rt.block_on(async {
        bench("grep_rare_1000_files", 2, 15, || {
            let out = rt_block(tools::execute("grep", &json!({"pattern": "rare_needle_sentinel_xyz"}), &data, &root, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("rare_needle_sentinel_xyz"));
        });
        bench("grep_glob_filtered_1000_files", 2, 15, || {
            let out = rt_block(tools::execute("grep", &json!({"pattern": "rare_needle_sentinel_xyz", "glob": "*.rs"}), &data, &root, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("rare_needle_sentinel_xyz"));
        });
        bench("glob_1500_files_toml", 2, 15, || {
            let out = rt_block(tools::execute("glob", &json!({"pattern": "**/*.toml"}), &data, &root, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("mod_00.toml"));
        });
        bench("list_dir_500_entries", 3, 50, || {
            let out = rt_block(tools::execute("list_dir", &json!({"path": "flat_500"}), &data, &root, caps, cancel.clone()));
            assert!(out.ok && out.output.contains("entry_0000.txt"));
        });
    });

    let reg = Registry::builtin_only();
    bench("project_map_system_prompt", 2, 15, || {
        let (p, _) = open_max_core::prompt::system_prompt_with_breakdown(&root, &reg, 4096);
        assert!(p.contains("src/"));
    });

    let _ = std::fs::remove_dir_all(&root);
}

fn rt_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_edit_file_matching_and_hints() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let root = std::env::temp_dir().join(format!("openmax-perf-edit-{}", uuid::Uuid::new_v4()));
    let data = root.join(".data");
    std::fs::create_dir_all(&data).unwrap();

    // 5,000-line file
    let mut text = String::with_capacity(260_000);
    for i in 0..5000 {
        text.push_str(&format!("    fn compute_step_{i:04}(input: usize) -> usize {{ input + {i} }}\n"));
    }
    let file = root.join("big.rs");
    std::fs::write(&file, &text).unwrap();

    let cancel = Arc::new(CancelToken::default());
    let caps = OutputCaps::default();

    // 1. Exact edit (round-trip toggle so file stays valid)
    let mut toggle = false;
    rt.block_on(async {
        bench("edit_file_exact_5000_lines", 2, 20, || {
            let (old, new) = if toggle {
                ("    fn compute_step_4500(input: usize) -> usize { input + 9999 }",
                 "    fn compute_step_4500(input: usize) -> usize { input + 4500 }")
            } else {
                ("    fn compute_step_4500(input: usize) -> usize { input + 4500 }",
                 "    fn compute_step_4500(input: usize) -> usize { input + 9999 }")
            };
            toggle = !toggle;
            let out = rt_block(tools::execute("edit_file", &json!({"path": "big.rs", "old_string": old, "new_string": new}), &data, &root, caps, cancel.clone()));
            assert!(out.ok, "{}", out.output);
        });

        // Reset file
        std::fs::write(&file, &text).unwrap();

        // 2. Indentation-shifted fallback (`find_unique_rel_span`) on 5,000 lines with 20-line block
        let old_block: String = (4800..4820)
            .map(|i| format!("        fn compute_step_{i:04}(input: usize) -> usize {{ input + {i} }}\n"))
            .collect();
        let new_block = old_block.replace("4810", "4810 /* edited */");
        bench("edit_file_rel_indent_5000_lines", 2, 20, || {
            std::fs::write(&file, &text).unwrap();
            let out = rt_block(tools::execute("edit_file", &json!({"path": "big.rs", "old_string": old_block, "new_string": new_block}), &data, &root, caps, cancel.clone()));
            assert!(out.ok, "{}", out.output);
        });

        std::fs::write(&file, &text).unwrap();

        // 3. Miss -> `scan_closest_line` hint on 5,000 lines
        bench("edit_file_closest_hint_5000_lines", 2, 20, || {
            let out = rt_block(tools::execute("edit_file", &json!({
                "path": "big.rs",
                "old_string": "    fn compute_step_4999_typo(input: usize) -> usize { input + 4999 }",
                "new_string": "    fn compute_step_4999_fixed(input: usize) -> usize { input + 4999 }"
            }), &data, &root, caps, cancel.clone()));
            assert!(!out.ok && out.output.contains("Closest match"));
        });
    });

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_sessions_replay_and_jsonl() {
    let root = std::env::temp_dir().join(format!("openmax-perf-sess-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();

    // 5,000-line event log
    let log_path = root.join("events.jsonl");
    let mut raw = String::from("{\"format\":\"openmax-events/1\"}\n");
    for i in 0..5000 {
        let env = AgentEventEnvelope {
            session_id: "sess-1".into(),
            event: AgentEvent::Token { text: format!("streamed token payload {i} with some realistic content") },
        };
        raw.push_str(&env.to_json_line().unwrap());
        raw.push('\n');
    }
    std::fs::write(&log_path, &raw).unwrap();

    bench("sessions_replay_events_5000", 2, 30, || {
        let mut sink = std::io::sink();
        sessions::replay_events(&log_path, &mut sink).unwrap();
    });

    // Save 300 messages (rewrite)
    let (core, _rx) = Core::new(root.join("data")).unwrap();
    let id = sessions::create(&core, root.display().to_string()).unwrap().id;
    let msgs: Vec<ChatMessage> = (0..300)
        .map(|i| ChatMessage::user(format!("message {i}: {}", "payload ".repeat(60))))
        .collect();
    bench("sessions_save_messages_300", 2, 20, || {
        let mut persisted = 0;
        assert!(sessions::save_messages(&core, &id, &msgs, &mut persisted, true));
    });

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[ignore = "run with --release -- --ignored --nocapture"]
fn bench_text_one_line_and_distill() {
    let clean_paths: Vec<String> = (0..2000)
        .map(|i| format!("crates/core/src/module_{i:04}/submodule/implementation.rs"))
        .collect();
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
    let make_msg = |raw_str: &str, content: &str| {
        let mut m = ChatMessage::assistant(Some(content.into()), None);
        m.reasoning_details = Some(serde_json::value::RawValue::from_string(raw_str.into()).unwrap());
        m
    };

    // 1. OpenAI Responses array: encrypted base64 discounted 4/5, visible assistant text counts once.
    let plain_arr = json!([
        {"type": "reasoning", "encrypted_content": b64, "summary": [{"type": "summary_text", "text": "thought"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "visible reply"}]}
    ])
    .to_string();
    // Same JSON with \u escapes in key and value forces serde_json::Value fallback.
    // Pad plain_arr with 10 trailing spaces so both raw JSON lengths match identically.
    let escaped_arr = plain_arr
        .replace("\"encrypted_content\"", "\"encryp\\u0074ed_content\"")
        .replace("\"type\":\"message\"", "\"ty\\u0070e\":\"message\"");
    let pad_inside = |base: &str, target_len: usize| {
        let spaces = " ".repeat(target_len - base.len());
        format!("{}{spaces}{}", &base[..1], &base[1..])
    };
    let plain_arr_padded = pad_inside(&plain_arr, escaped_arr.len());
    let m_plain = make_msg(&plain_arr_padded, "visible reply");
    let m_escaped = make_msg(&escaped_arr, "visible reply");
    assert_eq!(m_plain.estimated_tokens(), m_escaped.estimated_tokens());
    // Encrypted 2000-byte blob discounted 4/5 -> ~160 tokens instead of ~560.
    assert!(m_plain.estimated_tokens() < 200, "got {}", m_plain.estimated_tokens());

    // 2. Non-base64 encrypted_content (e.g. contains spaces/punctuation) MUST NOT be discounted.
    let non_b64_val = "plain reasoning text with spaces and punctuation! ".repeat(40);
    let non_b64_arr = json!([{"type": "reasoning", "encrypted_content": non_b64_val}]).to_string();
    let non_b64_esc = non_b64_arr.replace("\"encrypted_content\"", "\"\\u0065ncrypted_content\"");
    let non_b64_pad = pad_inside(&non_b64_arr, non_b64_esc.len());
    let m_nb = make_msg(&non_b64_pad, "");
    let m_nb_esc = make_msg(&non_b64_esc, "");
    assert_eq!(m_nb.estimated_tokens(), m_nb_esc.estimated_tokens());
    assert!(m_nb.estimated_tokens() > 450, "got {}", m_nb.estimated_tokens());

    // 3. Anthropic wrapper `{"content":[...]}` with thinking + text blocks.
    let anth = json!({"content": [
        {"type": "thinking", "thinking": "step 1", "signature": "sig"},
        {"type": "text", "text": "final answer body"}
    ]})
    .to_string();
    let anth_esc = anth.replace("\"type\":\"text\"", "\"\\u0074ype\":\"text\"");
    let anth_pad = pad_inside(&anth, anth_esc.len());
    assert_eq!(
        make_msg(&anth_pad, "final answer body").estimated_tokens(),
        make_msg(&anth_esc, "final answer body").estimated_tokens()
    );

    // 4. Root object with `encrypted_content`.
    let root_obj = json!({"encrypted_content": b64, "id": "r1"}).to_string();
    let root_esc = root_obj.replace("\"encrypted_content\"", "\"\\u0065ncrypted_content\"");
    let root_pad = pad_inside(&root_obj, root_esc.len());
    assert_eq!(
        make_msg(&root_pad, "ok").estimated_tokens(),
        make_msg(&root_esc, "ok").estimated_tokens()
    );
}

#[test]
fn regression_edit_file_trimmed_diff_headers() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let root = std::env::temp_dir().join(format!("openmax-perf-diff-{}", uuid::Uuid::new_v4()));
    let data = root.join(".data");
    std::fs::create_dir_all(&data).unwrap();

    // 600-line file with no trailing newline on EOF test later
    let mut lines: Vec<String> = (1..=600).map(|i| format!("line_{i:04} = {i};")).collect();
    let initial = format!("{}\n", lines.join("\n"));
    let file = root.join("sample.rs");
    std::fs::write(&file, &initial).unwrap();

    let cancel = Arc::new(CancelToken::default());
    let caps = OutputCaps::default();

    rt.block_on(async {
        // Middle edit (line 400): skip_lines > 0 must shift @@ header to exact 1-based line 397.
        let out = tools::execute(
            "edit_file",
            &json!({"path": "sample.rs", "old_string": "line_0400 = 400;", "new_string": "line_0400 = 9400;"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let diff = out.diff.expect("diff");
        assert!(diff.diff.contains("@@ -397,7 +397,7 @@"), "unexpected diff:\n{}", diff.diff);

        // Near-start edit (line 2): skip_lines == 0 must start at @@ -1,5 +1,5 @@.
        let out = tools::execute(
            "edit_file",
            &json!({"path": "sample.rs", "old_string": "line_0002 = 2;", "new_string": "line_0002 = 9002;"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let diff = out.diff.expect("diff");
        assert!(diff.diff.contains("@@ -1,5 +1,5 @@"), "unexpected diff:\n{}", diff.diff);

        // EOF edit without trailing newline.
        lines[599] = "line_0600 = 600;".into();
        let no_nl = lines.join("\n");
        std::fs::write(&file, &no_nl).unwrap();
        let out = tools::execute(
            "edit_file",
            &json!({"path": "sample.rs", "old_string": "line_0600 = 600;", "new_string": "line_0600 = 9600;\nline_0601 = 601;"}),
            &data,
            &root,
            caps,
            cancel.clone(),
        )
        .await;
        assert!(out.ok, "{}", out.output);
        let diff = out.diff.expect("diff");
        assert!(diff.diff.contains("@@ -597,4 +597,5 @@"), "unexpected diff:\n{}", diff.diff);
    });

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn regression_recall_bm25_and_find_ci() {
    let root = std::env::temp_dir().join(format!("openmax-perf-recall-{}", uuid::Uuid::new_v4()));
    let data = root.join("data");
    let proj = root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    let (core, _rx) = Core::new(data).unwrap();
    let s1 = sessions::create(&core, proj.display().to_string()).unwrap().id;
    let s2 = sessions::create(&core, proj.display().to_string()).unwrap().id;

    let mut p1 = 0;
    let m1 = vec![
        ChatMessage::user("Investigating crates/core/src/Café_Engine.rs latency spike"),
        ChatMessage::assistant(
            Some("Found quadratic allocation in PrefixHasher and RingDigest pipeline.".into()),
            None,
        ),
    ];
    assert!(sessions::save_messages(&core, &s1, &m1, &mut p1, true));

    let mut p2 = 0;
    let m2 = vec![
        ChatMessage::user("Unrelated docs tweak in README.md"),
        ChatMessage::assistant(Some("Updated installation instructions.".into()), None),
    ];
    assert!(sessions::save_messages(&core, &s2, &m2, &mut p2, true));

    // ASCII case-insensitive path filter + multi-term BM25.
    let rep = open_max_core::recall::recall(&core, &proj, "path:CRATES/CORE prefixhasher ringdigest").unwrap();
    assert_eq!(rep.hits.len(), 1);
    assert!(rep.hits[0].excerpt.contains("PrefixHasher"));

    // Non-ASCII case-insensitive path filter (`café` vs `Café`).
    let rep_uni = open_max_core::recall::recall(&core, &proj, "path:café_engine latency").unwrap();
    assert_eq!(rep_uni.hits.len(), 1);
    assert!(rep_uni.hits[0].excerpt.contains("Café_Engine.rs"));

    let _ = std::fs::remove_dir_all(&root);
}
