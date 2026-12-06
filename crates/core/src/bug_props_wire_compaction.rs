//! Deterministic property-based tests for Track 1 (Wire, Providers, Compaction & Prompt)
//! covering historical bug classes T1-01..T1-15. Compiled only under `#[cfg(test)]`.
#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, value::RawValue, Value};

use crate::client::anthropic::tests::{
    fast_anth_delta_for_test, run_stream_events_for_test, serialize_with_prefix_for_test,
};
use crate::client::responses::tests::{
    complete_for_test, cut_for_test, failure_for_test, fast_resp_delta_for_test,
    serialize_for_test as resp_serialize_for_test,
};
use crate::client::tests::{
    cache_marks_for_test, cut_retries_for_test, is_gateway_status_for_test,
    is_retryable_status_for_test, max_attempts_for_test, merge_reasoning_details_for_test,
    parse_complete_for_test, parse_usage_for_test, plain_http_refusal_for_test,
    request_headers_for_test, sends_credential_for_test, serialize_chat_for_test,
    set_idle_timeout, set_prefer_reasoning_details, set_wire_api, wire_prefix_roundtrip,
};
use crate::client::{
    details_repeat_plaintext, strip_leading_think, try_ready_tool_call, ChatClient,
    CompletionResult, StreamDelta, Usage, TRUNCATED,
};
use crate::compaction::tests::{
    after_last_assistant_for_test, apply_stale_for_test, plan_has_prune, plan_stale_for_test,
    spend_tokens, tail_cap_tokens_for_test, ARCHIVED_READ_STUB_TEST, MAX_SESSION_IMAGES_KEEP_TEST,
    MAX_SESSION_IMAGES_TEST, OBS_PRUNE_ANTI_ROT_ACT_TEST,
};
use crate::compaction::{
    bound_session_images, compaction_trigger, counted_prompt_ratio, eoq_threshold, fold_core,
    image_bytes, is_milestone_message, is_obs_prune_stub, pinned_head, recover_request_error,
    refusal_ratio, tier1_end, tier2_tail_start, to_estimate, to_real, token_factor, turn_ceiling,
    updated_prompt_ratio, CompactionCtx, EpochController, RequestSpend, RetryState,
    EPOCH_KEEP_MIN_TOKENS, MILESTONE_PREFIX, OBS_PRUNE_CLIFF_COOLDOWN_TURNS,
    OBS_PRUNE_KEEP_MIN_TOKENS, OBS_PRUNE_KEEP_TURNS, OBS_PRUNE_MIN_MSG_TOKENS,
};
use crate::config::{ReasoningEffort, Settings};
use crate::hooks::Hooks;
use crate::notes::classify_cut;
use crate::prompt::tests::{
    inspect_manifests_for_test, project_map_for_test, project_map_with_scan_for_test,
    system_prompt_for_test, MAX_MAP_BYTES_TEST,
};
use crate::prompt::{defuse_note_header, NOTE_HEADER};
use crate::providers::tests::remember_ceiling_for_test;
use crate::providers::{
    effort_levels, expand_headers, expand_secret, invalidate_providers_cache, providers_path,
    resolve_endpoint, same_server, validate_reasoning_effort, ActiveEndpoint, CompatFlags,
    CutState, Prices, ResolveError, WireApi,
};
use crate::registry::Registry;
use crate::sessions;
use crate::state::{CancelToken, Core, SessionData};
use crate::stream::{spawn_stale_flusher, TokenBatcher, FLUSH_INTERVAL, IDLE_FIRES};
use crate::types::{AgentEvent, ChatMessage, Image, ToolCall, ToolCallFunction};

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG & RAII TempDir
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
    fn gen_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64)
    }
    fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.gen_range(0, items.len())]
    }
    fn gen_ascii(&mut self, lo: usize, hi: usize) -> String {
        const A: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-./: ";
        let len = self.gen_range(lo, hi + 1);
        (0..len).map(|_| *self.choose(A) as char).collect()
    }
    fn gen_text(&mut self, lo: usize, hi: usize) -> String {
        const ALPHA: &[char] = &[
            'a', 'Z', '0', ' ', '\t', '\n', '"', '\\', '/', '{', '}', '[', ']', '<', '>', '$',
            'é', 'Ω', 'Ж', '中', '—', '🦀', '🧪',
        ];
        let len = self.gen_range(lo, hi + 1);
        (0..len).map(|_| *self.choose(ALPHA)).collect()
    }
    fn gen_plain_unicode(&mut self, lo: usize, hi: usize) -> String {
        // Valid JSON string chars without quotes, backslashes, or control bytes < 0x20.
        const ALPHA: &[char] = &[
            'a', 'b', 'Z', '0', '9', ' ', '-', '_', '.', '/', ':', '{', '}', '[', ']', 'é', 'Ω',
            'Ж', '中', '—', '🦀', '🎉',
        ];
        let len = self.gen_range(lo, hi + 1);
        (0..len).map(|_| *self.choose(ALPHA)).collect()
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("omx-prop-t1-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn join(&self, p: impl AsRef<Path>) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mk_call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: ToolCallFunction { name: name.into(), arguments: args.into() },
        extra_content: None,
    }
}

fn tool_exchange(id: &str, tool: &str, args: &str, out: &str) -> [ChatMessage; 2] {
    [ChatMessage::assistant(None, Some(vec![mk_call(id, tool, args)])), ChatMessage::tool(id, out)]
}

fn mk_endpoint(
    model: &str,
    context_tokens: usize,
    compaction_tokens: usize,
    effort: Option<ReasoningEffort>,
    prices: Option<Prices>,
) -> ActiveEndpoint {
    let max_tokens = 4096usize.min(context_tokens.saturating_sub(2048).max(1));
    let reserve = max_tokens.min((context_tokens / 8).max(4096));
    let ceiling = if effort.is_some() { 131_072.min(context_tokens.saturating_sub(2048).max(1)) } else { max_tokens * 4 };
    ActiveEndpoint {
        wire_api: WireApi::ChatCompletions,
        chatgpt: None,
        provider: None,
        base_url: "https://api.example.invalid/v1".into(),
        api_key: None,
        headers: Vec::new(),
        model: model.into(),
        context_tokens,
        max_tokens,
        reply_reserve: reserve,
        reply_room: ceiling.min(max_tokens.saturating_mul(4)),
        reply_ceiling: ceiling.max(max_tokens),
        reports_cuts: false,
        compaction_tokens,
        temperature: None,
        reasoning_effort: effort,
        compat: CompatFlags::default(),
        idle_timeout_secs: None,
        key_hint: None,
        image_input: false,
        prices,
    }
}

/// Async loopback HTTP server that serves a scripted sequence of raw HTTP responses
/// and records every received request body.
async fn spawn_raw_server(
    responses: Vec<Vec<u8>>,
) -> (String, Arc<Mutex<Vec<Vec<u8>>>>, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let bodies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let served = Arc::new(AtomicUsize::new(0));
    let (b_rec, s_rec) = (bodies.clone(), served.clone());
    let task = tokio::spawn(async move {
        for raw_resp in responses {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = sock.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    let cl: usize = String::from_utf8_lossy(&req[..end])
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if req.len() >= end + 4 + cl {
                        b_rec.lock().unwrap().push(req[end + 4..end + 4 + cl].to_vec());
                        break;
                    }
                }
            }
            s_rec.fetch_add(1, Ordering::SeqCst);
            let _ = sock.write_all(&raw_resp).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}/v1"), bodies, served, task)
}

fn http_ok_sse(sse: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
    )
    .into_bytes()
}

fn http_status(status: u16, extra_headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn http_truncated_status(status: u16, partial_body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{partial_body}",
        partial_body.len() + 2048
    )
    .into_bytes()
}

const FINISHED_SSE: &str =
    "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

// ---------------------------------------------------------------------------
// T1-01: Chat Completions Tool-Call Delta Assembly, Bare JSON & try_ready_tool_call
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_01_chat_tool_call_delta_assembly_bare_json_and_try_ready() {
    let mut rng = Rng::new(0x7101_0001);
    let tool_names = ["read_file", "grep", "bash", "edit_file", "glob", "list_dir"];

    // Part A: 24 randomized parallel tool-call SSE streams (1..=6 calls, indexed + indexless interleaved,
    // object/string/empty/malformed args, float/null usage).
    let mut sse_responses = Vec::new();
    #[derive(Debug)]
    struct ExpectedStream {
        calls: Vec<(Option<String>, String, String, Option<String>)>,
        usage: Option<(u64, u64, Option<u64>)>,
    }
    let mut expected = Vec::new();

    for case in 0..24usize {
        let n_calls = rng.gen_range(1, 7);
        let mode = case % 3; // 0 = indexed split, 1 = indexless interleaved with id, 2 = indexless no-id complete objects
        let mut chunks: Vec<String> = Vec::new();
        let mut exp_calls = Vec::new();

        match mode {
            0 => {
                // Indexed calls with mixed string/object/empty/malformed args and repeated names.
                let mut per_call_chunks: Vec<Vec<Value>> = Vec::new();
                for idx in 0..n_calls {
                    let id = format!("call_{case}_{idx}");
                    let name = *rng.choose(&tool_names);
                    let arg_kind = rng.gen_range(0, 4);
                    let extra = rng.gen_bool().then(|| {
                        json!({"google": {"thought_signature": format!("sig_{case}_{idx}")}})
                    });
                    let (expected_args, parts): (String, Vec<Value>) = match arg_kind {
                        0 => {
                            // Split string JSON across 2..=4 pieces
                            let full = json!({"path": format!("src/f{idx}.rs"), "n": idx}).to_string();
                            let mut cuts = vec![0usize, full.len()];
                            for _ in 0..rng.gen_range(1, 4) {
                                cuts.push(rng.gen_range(0, full.len()));
                            }
                            cuts.sort_unstable();
                            cuts.dedup();
                            let mut ps = Vec::new();
                            for (pi, w) in cuts.windows(2).enumerate() {
                                let mut obj = json!({"index": idx, "function": {"arguments": &full[w[0]..w[1]]}});
                                if pi == 0 {
                                    obj["id"] = json!(id);
                                    obj["function"]["name"] = json!(name);
                                    if let Some(ex) = &extra {
                                        obj["extra_content"] = ex.clone();
                                    }
                                } else if rng.gen_bool() {
                                    // Repeat full name to assert deduplication!
                                    obj["function"]["name"] = json!(name);
                                }
                                ps.push(obj);
                            }
                            (full, ps)
                        }
                        1 => {
                            // Object-typed arguments (non-string JSON Value)
                            let obj_val = json!({"pattern": format!("p_{idx}"), "fixed": true});
                            let mut tc = json!({"index": idx, "id": id, "function": {"name": name, "arguments": obj_val}});
                            if let Some(ex) = &extra {
                                tc["extra_content"] = ex.clone();
                            }
                            (obj_val.to_string(), vec![tc])
                        }
                        2 => {
                            // Empty arguments -> normalized to "{}" (unless last call is malformed)
                            let mut tc = json!({"index": idx, "id": id, "function": {"name": name, "arguments": ""}});
                            if let Some(ex) = &extra {
                                tc["extra_content"] = ex.clone();
                            }
                            ("{}".into(), vec![tc])
                        }
                        _ => {
                            // Malformed JSON object args (keep non-EOF syntax error if not last so empty args still normalize, or EOF if last)
                            let bad = if idx + 1 == n_calls { r#"{"path":"cut"# } else { "{bad_json}" };
                            let mut tc = json!({"index": idx, "id": id, "function": {"name": name, "arguments": bad}});
                            if let Some(ex) = &extra {
                                tc["extra_content"] = ex.clone();
                            }
                            (bad.into(), vec![tc])
                        }
                    };
                    exp_calls.push((
                        Some(id),
                        name.to_string(),
                        expected_args,
                        extra.map(|v| v.to_string()),
                    ));
                    per_call_chunks.push(parts);
                }
                // Fix up expectation if the last call was EOF-malformed (hit_output_cap skips normalizing last empty call,
                // which already isn't empty; earlier empty calls ARE normalized!).
                // Interleave chunks in round-robin order preserving per-call first-appearance order 0..n_calls.
                let max_len = per_call_chunks.iter().map(Vec::len).max().unwrap_or(0);
                for round in 0..max_len {
                    let mut batch = Vec::new();
                    for parts in &per_call_chunks {
                        if let Some(p) = parts.get(round) {
                            batch.push(p.clone());
                        }
                    }
                    if !batch.is_empty() {
                        chunks.push(format!(
                            "data: {}\n\n",
                            json!({"choices":[{"index":0,"delta":{"tool_calls":batch},"finish_reason":null}]})
                        ));
                    }
                }
            }
            1 => {
                // Omitted `index` + interleaved `id`s
                let mut parts_a = Vec::new();
                let mut parts_b = Vec::new();
                for idx in 0..n_calls {
                    let id = format!("noidx_{case}_{idx}");
                    let name = *rng.choose(&tool_names);
                    let arg_val = format!("val_{case}_{idx}");
                    let full = format!(r#"{{"k":"{arg_val}"}}"#);
                    let split = 5;
                    parts_a.push(json!({"id": id, "function": {"name": name, "arguments": &full[..split]}}));
                    let mut cont = json!({"id": id, "function": {"arguments": &full[split..]}});
                    if rng.gen_bool() {
                        cont["function"]["name"] = json!(name);
                    }
                    parts_b.push(cont);
                    exp_calls.push((Some(id), name.to_string(), full, None));
                }
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{"tool_calls":parts_a},"finish_reason":null}]})
                ));
                // Reverse order on continuation chunk to verify id-keyed interleaving!
                parts_b.reverse();
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{"tool_calls":parts_b},"finish_reason":null}]})
                ));
            }
            _ => {
                // Omitted `index` + omitted `id` with complete JSON object arguments (string or object)
                for idx in 0..n_calls {
                    let name = *rng.choose(&tool_names);
                    let full = json!({"item": idx, "ok": true});
                    let arg_field = if rng.gen_bool() { json!(full.to_string()) } else { full.clone() };
                    chunks.push(format!(
                        "data: {}\n\n",
                        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"name":name,"arguments":arg_field}}]},"finish_reason":null}]})
                    ));
                    exp_calls.push((None, name.to_string(), full.to_string(), None));
                }
            }
        }

        // Float / null / int usage chunk
        let usage_kind = case % 4;
        let exp_usage = match usage_kind {
            0 => {
                let p = rng.gen_range(10, 5000) as u64;
                let c = rng.gen_range(1, 500) as u64;
                let hit = rng.gen_range(0, p as usize) as u64;
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens": p as f64, "completion_tokens": c as f64, "prompt_cache_hit_tokens": hit as f64}})
                ));
                Some((p, c, Some(hit)))
            }
            1 => {
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage": null})
                ));
                None
            }
            2 => {
                let p = rng.gen_range(50, 1000) as u64;
                let c = rng.gen_range(5, 300) as u64;
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
                ));
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[],"usage":{"prompt_tokens": p, "completion_tokens": c, "prompt_tokens_details":{"cached_tokens": 12.5}}})
                ));
                // Non-integer float 12.5 must be ignored -> cached_tokens == None
                Some((p, c, None))
            }
            _ => {
                let p = rng.gen_range(10, 500) as u64;
                let c = rng.gen_range(1, 200) as u64;
                chunks.push(format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens": p as f64, "completion_tokens": c as f64}})
                ));
                Some((p, c, None))
            }
        };
        chunks.push("data: [DONE]\n\n".into());
        sse_responses.push(http_ok_sse(&chunks.concat()));
        expected.push(ExpectedStream { calls: exp_calls, usage: exp_usage });
    }

    let (url, _, _, srv) = spawn_raw_server(sse_responses).await;
    let client = ChatClient::new(url, None, "m".into(), None, 64);
    for (i, exp) in expected.iter().enumerate() {
        let res = client
            .stream_chat(&[ChatMessage::user("go")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
            .await
            .unwrap_or_else(|e| panic!("case {i} failed: {e}"));
        assert_eq!(res.finish_reason, "tool_calls", "case {i}");
        assert_eq!(res.tool_calls.len(), exp.calls.len(), "case {i}");
        let mut seen_ids = HashSet::new();
        for (j, (got, (want_id, want_name, want_args, want_ex))) in
            res.tool_calls.iter().zip(&exp.calls).enumerate()
        {
            assert!(!got.id.is_empty() && seen_ids.insert(got.id.clone()), "case {i} call {j}: duplicate/empty id");
            if let Some(wid) = want_id {
                assert_eq!(&got.id, wid, "case {i} call {j}");
            }
            assert_eq!(&got.function.name, want_name, "case {i} call {j}");
            assert_eq!(&got.function.arguments, want_args, "case {i} call {j}");
            assert_eq!(got.extra_content.as_deref().map(RawValue::get), want_ex.as_deref(), "case {i} call {j}");
        }
        assert_eq!(
            res.usage.map(|u| (u.prompt_tokens, u.completion_tokens, u.cached_tokens)),
            exp.usage,
            "case {i} usage mismatch"
        );
    }
    srv.await.unwrap();

    // Part B: 8 randomized one-shot JSON bodies under application/json, text/plain, text/event-stream, and missing Content-Type.
    let mut oneshot_resps = Vec::new();
    let cts = [
        "Content-Type: application/json\r\n",
        "Content-Type: text/plain\r\n",
        "Content-Type: text/event-stream\r\n",
        "",
    ];
    for case in 0..8usize {
        let txt = format!("ans_{case}_{}", rng.gen_plain_unicode(0, 20));
        let n_tc = rng.gen_range(0, 4);
        let tcs: Vec<Value> = (0..n_tc)
            .map(|k| {
                let mut tc = json!({
                    "type": "function",
                    "function": {
                        "name": *rng.choose(&tool_names),
                        "arguments": match k % 3 {
                            0 => json!(""),
                            1 => json!(r#"{"x":1}"#),
                            _ => json!({"y": k}),
                        }
                    }
                });
                if rng.gen_bool() {
                    tc["id"] = json!(format!("os_{case}_{k}"));
                }
                tc
            })
            .collect();
        let mut msg = json!({"role": "assistant", "content": txt});
        if !tcs.is_empty() {
            msg["tool_calls"] = Value::Array(tcs);
        }
        let body = json!({
            "choices": [{"message": msg, "finish_reason": if n_tc > 0 { "tool_calls" } else { "stop" }}],
            "usage": {"prompt_tokens": (100 + case) as f64, "completion_tokens": (10 + case) as f64}
        })
        .to_string();
        for ct in cts {
            let wire_body = format!("{body}\n");
            oneshot_resps.push(
                format!(
                    "HTTP/1.1 200 OK\r\n{ct}Content-Length: {}\r\nConnection: close\r\n\r\n{wire_body}",
                    wire_body.len()
                )
                .into_bytes(),
            );
        }
    }
    let (url2, _, _, srv2) = spawn_raw_server(oneshot_resps).await;
    let client2 = ChatClient::new(url2, None, "m".into(), None, 64);
    for case in 0..8usize {
        let mut results = Vec::new();
        for ct in cts {
            let mut streamed_txt = String::new();
            let r = client2
                .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |d| {
                    if let StreamDelta::Content(s) = d {
                        streamed_txt.push_str(&s);
                    }
                })
                .await
                .unwrap_or_else(|e| panic!("oneshot case {case} ({ct:?}) failed: {e}"));
            let flat_calls: Vec<_> = r
                .tool_calls
                .iter()
                .map(|c| (c.id.clone(), c.function.name.clone(), c.function.arguments.clone()))
                .collect();
            results.push((
                streamed_txt,
                r.content,
                r.finish_reason,
                flat_calls,
                r.usage.map(|u| (u.prompt_tokens, u.completion_tokens)),
            ));
        }
        for (idx, got) in results[1..].iter().enumerate() {
            assert_eq!(got, &results[0], "oneshot case {case} ct={} diverged from application/json", cts[idx + 1]);
        }
    }
    srv2.await.unwrap();

    // Part C: 400 random byte prefixes & payloads fed to `try_ready_tool_call`.
    for _ in 0..400 {
        let obj = json!({
            "k": rng.gen_text(0, 24),
            "nested": {"a": rng.gen_range(0, 100), "braces": "{not}"},
            "arr": [1, rng.gen_bool(), null]
        })
        .to_string();
        let pad_l = if rng.gen_bool() { " \t\n" } else { "" };
        let pad_r = if rng.gen_bool() { " \r\n" } else { "" };
        let candidate = match rng.gen_range(0, 7) {
            0 => format!("{pad_l}{obj}{pad_r}"),
            1 => {
                // Random proper UTF-8 prefix of valid object
                let mut cut = rng.gen_range(0, obj.len());
                while cut > 0 && !obj.is_char_boundary(cut) {
                    cut -= 1;
                }
                obj[..cut].to_string()
            }
            2 => format!("{obj}{obj}"), // concatenated objects -> invalid
            3 => format!("[{obj}]"),    // array -> not object
            4 => json!(rng.gen_text(0, 12)).to_string(), // JSON string
            5 => "null".into(),
            _ => rng.gen_text(0, 20),
        };
        let id = if rng.gen_range(0, 12) == 0 { "" } else { "c1" };
        let name = if rng.gen_range(0, 12) == 0 { "" } else { "read_file" };
        let oracle = !id.is_empty()
            && !name.is_empty()
            && serde_json::from_str::<Value>(candidate.trim()).is_ok_and(|v| v.is_object());
        let got = try_ready_tool_call(id, name, &candidate);
        assert_eq!(got.is_some(), oracle, "try_ready_tool_call mismatch on id={id:?} name={name:?} args={candidate:?}");
        if let Some(tc) = got {
            assert_eq!((tc.id.as_str(), tc.function.name.as_str(), tc.function.arguments.as_str()), (id, name, candidate.as_str()));
        }
    }
}

// ---------------------------------------------------------------------------
// T1-02: Anthropic Messages Wire, Zero-Copy SSE & Incremental SHA-256 Prefix Cache
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_02_anthropic_wire_fast_delta_and_prefix_cache() {
    let mut rng = Rng::new(0x7102_0002);

    // Part A: 500 random Anthropic SSE streams checking fast_anth_delta == serde_json byte-for-byte & cut flags.
    for trial in 0..500usize {
        let mut raw_events: Vec<String> = Vec::new();
        raw_events.push(
            json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":100 + trial}}})
                .to_string(),
        );
        let n_blocks = rng.gen_range(1, 6);
        let mut exp_text = String::new();
        let mut exp_calls: Vec<(String, String, Value)> = Vec::new();
        let mut open_tool_uses: Vec<(usize, String, String, String)> = Vec::new();
        let mut open_thinking = false;
        let mut has_thinking = false;
        let mut idx = 0usize;

        let cut_mode = match rng.gen_range(0, 5) {
            0 => Some("max_tokens"),
            1 => Some("model_context_window_exceeded"),
            _ => None,
        };

        for bi in 0..n_blocks {
            let is_last = bi + 1 == n_blocks;
            let kind = if !open_tool_uses.is_empty() {
                // While a tool_use is open, only another tool_use can start (overlapping indices!).
                2
            } else {
                rng.gen_range(0, 4) // 0=text, 1=thinking (signed/unsigned), 2=tool_use, 3=redacted_thinking
            };
            match kind {
                0 => {
                    let init = if rng.gen_bool() { rng.gen_plain_unicode(0, 8) } else { String::new() };
                    exp_text.push_str(&init);
                    raw_events.push(
                        json!({"type":"content_block_start","index":idx,"content_block":{"type":"text","text":init}})
                            .to_string(),
                    );
                    for _ in 0..rng.gen_range(1, 5) {
                        let d = if rng.gen_bool() { rng.gen_plain_unicode(0, 18) } else { rng.gen_text(0, 18) };
                        exp_text.push_str(&d);
                        let ev = if rng.gen_bool() {
                            format!(
                                "{{\"type\":\"content_block_delta\",\"index\":{idx},\"delta\":{{\"type\":\"text_delta\",\"text\":{}}}}}",
                                serde_json::to_string(&d).unwrap()
                            )
                        } else {
                            // Reordered keys force serde fallback
                            format!(
                                "{{\"index\":{idx},\"type\":\"content_block_delta\",\"delta\":{{\"text\":{},\"type\":\"text_delta\"}}}}",
                                serde_json::to_string(&d).unwrap()
                            )
                        };
                        raw_events.push(ev);
                    }
                    if !(is_last && cut_mode.is_some()) {
                        raw_events.push(json!({"type":"content_block_stop","index":idx}).to_string());
                    }
                    idx += 1;
                }
                1 => {
                    // Thinking (signed OR unsigned)
                    let signed = rng.gen_bool();
                    raw_events.push(
                        json!({"type":"content_block_start","index":idx,"content_block":{"type":"thinking","thinking":""}})
                            .to_string(),
                    );
                    for _ in 0..rng.gen_range(1, 4) {
                        let d = if rng.gen_bool() { rng.gen_plain_unicode(1, 16) } else { rng.gen_text(1, 16) };
                        raw_events.push(format!(
                            "{{\"type\":\"content_block_delta\",\"index\":{idx},\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":{}}}}}",
                            serde_json::to_string(&d).unwrap()
                        ));
                    }
                    if signed {
                        let sig = rng.gen_ascii(4, 16);
                        raw_events.push(format!(
                            "{{\"type\":\"content_block_delta\",\"index\":{idx},\"delta\":{{\"type\":\"signature_delta\",\"signature\":{}}}}}",
                            serde_json::to_string(&sig).unwrap()
                        ));
                    }
                    if is_last && cut_mode.is_some() {
                        open_thinking = true;
                    } else {
                        has_thinking = true;
                        raw_events.push(json!({"type":"content_block_stop","index":idx}).to_string());
                    }
                    idx += 1;
                }
                2 => {
                    let id = format!("tu_{trial}_{idx}");
                    let name = *rng.choose(&["read_file", "grep", "bash", "edit_file"]);
                    raw_events.push(
                        json!({"type":"content_block_start","index":idx,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}})
                            .to_string(),
                    );
                    let payload = json!({"k": rng.gen_text(0, 12), "n": idx}).to_string();
                    let split = rng.gen_range(0, payload.len());
                    let split = {
                        let mut c = split;
                        while c > 0 && !payload.is_char_boundary(c) {
                            c -= 1;
                        }
                        c
                    };
                    let p1 = &payload[..split];
                    raw_events.push(format!(
                        "{{\"type\":\"content_block_delta\",\"index\":{idx},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}",
                        serde_json::to_string(p1).unwrap()
                    ));
                    open_tool_uses.push((idx, id, name.to_string(), payload[split..].to_string()));
                    // Either keep open for overlapping tool_use or close now
                    if rng.gen_bool() && !(is_last && cut_mode.is_some()) {
                        for (ti, tid, tname, rem) in open_tool_uses.drain(..) {
                            raw_events.push(format!(
                                "{{\"type\":\"content_block_delta\",\"index\":{ti},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}",
                                serde_json::to_string(&rem).unwrap()
                            ));
                            raw_events.push(json!({"type":"content_block_stop","index":ti}).to_string());
                            exp_calls.push((tid, tname, Value::Null));
                        }
                    }
                    idx += 1;
                }
                _ => {
                    raw_events.push(
                        json!({"type":"content_block_start","index":idx,"content_block":{"type":"redacted_thinking","data":"opaque=="}})
                            .to_string(),
                    );
                    if is_last && cut_mode.is_some() {
                        open_thinking = true;
                    } else {
                        has_thinking = true;
                        raw_events.push(json!({"type":"content_block_stop","index":idx}).to_string());
                    }
                    idx += 1;
                }
            }
        }

        // If NOT cut, close any remaining open tool_uses so stream finishes validly.
        let expect_dropped_tool = cut_mode.is_some() && !open_tool_uses.is_empty();
        if cut_mode.is_none() {
            for (ti, tid, tname, rem) in open_tool_uses.drain(..) {
                raw_events.push(format!(
                    "{{\"type\":\"content_block_delta\",\"index\":{ti},\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":{}}}}}",
                    serde_json::to_string(&rem).unwrap()
                ));
                raw_events.push(json!({"type":"content_block_stop","index":ti}).to_string());
                exp_calls.push((tid, tname, Value::Null));
            }
        }

        let stop_reason = cut_mode.unwrap_or(if !exp_calls.is_empty() { "tool_use" } else { "end_turn" });
        raw_events.push(
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens": 50 + trial}})
                .to_string(),
        );
        // Post-cut trailing deltas/stops must be safely ignored.
        if cut_mode.is_some() {
            raw_events.push(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ignored"}}"#.into());
            raw_events.push(r#"{"type":"content_block_stop","index":0}"#.into());
        }
        raw_events.push(r#"{"type":"message_stop"}"#.into());

        // Check fast_anth_delta == serde_json byte-for-byte on EVERY event!
        for ev_str in &raw_events {
            let b = ev_str.as_bytes();
            if let Some((fi, fk, fv)) = fast_anth_delta_for_test(b) {
                let v: Value = serde_json::from_slice(b).expect("fast_anth_delta accepted invalid JSON");
                assert_eq!(v["type"], "content_block_delta");
                assert_eq!(v["index"].as_u64(), Some(fi as u64));
                let (want_dt, want_field) = match fk {
                    0 => ("text_delta", "text"),
                    1 => ("thinking_delta", "thinking"),
                    2 => ("signature_delta", "signature"),
                    3 => ("input_json_delta", "partial_json"),
                    _ => panic!("unexpected fast_anth_delta kind {fk}"),
                };
                assert_eq!(v["delta"]["type"], want_dt);
                assert_eq!(v["delta"][want_field].as_str(), Some(fv), "byte mismatch on {ev_str}");
            }
        }

        let slices: Vec<&[u8]> = raw_events.iter().map(String::as_bytes).collect();
        let (done, texts, _, _) = run_stream_events_for_test(&slices, None)
            .unwrap_or_else(|e| panic!("trial {trial} failed: {e} | events={raw_events:?}"));
        assert_eq!(done.content, exp_text, "trial {trial} content");
        assert_eq!(texts.concat(), exp_text, "trial {trial} streamed text");
        assert_eq!(done.tool_calls.len(), exp_calls.len(), "trial {trial} tool call count");
        assert_eq!(done.dropped_cut_tool_use, expect_dropped_tool, "trial {trial} dropped_cut_tool_use");
        assert_eq!(done.dropped_cut_thinking, open_thinking, "trial {trial} dropped_cut_thinking");
        assert_eq!(done.calls_complete, cut_mode.is_some() && !exp_calls.is_empty(), "trial {trial} calls_complete");
        assert_eq!(done.reasoning_details.is_some(), has_thinking, "trial {trial} reasoning_details");
    }

    // Negative Anthropic stream checks: empty/null signature rejected; overlapping text rejected.
    let bad_empty_sig = [
        br#"{"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":1}}}"#.as_slice(),
        br#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"x","signature":""}}"#,
        br#"{"type":"content_block_stop","index":0}"#,
    ];
    assert!(run_stream_events_for_test(&bad_empty_sig, None).is_err());
    let bad_overlap_text = [
        br#"{"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":1}}}"#.as_slice(),
        br#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"bash","input":{}}}"#,
        br#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"oops"}}"#,
    ];
    assert!(run_stream_events_for_test(&bad_overlap_text, None).is_err());

    // Part B: 200 random history mutations checking incremental PrefixState digest+body == fresh cold serialize.
    let tools_a = json!([{"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]).to_string();
    let tools_b = json!([{"type":"function","function":{"name":"bash","description":"Run","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}]).to_string();
    let tool_choices = [tools_a.as_str(), tools_b.as_str(), "[]"];

    let mut warm = ChatClient::new("https://api.anthropic.com/v1".into(), Some("k".into()), "claude-opus-5-5".into(), Some(0.1), 1024);
    set_wire_api(&mut warm, WireApi::Anthropic);
    warm.reasoning_effort = Some(ReasoningEffort::High);

    let mut msgs = vec![ChatMessage::system("base system prompt"), ChatMessage::user("start task")];
    let mut cur_tools = tool_choices[0];
    let mut last_digest: Option<Vec<u8>> = None;

    for step in 0..200usize {
        match rng.gen_range(0, 12) {
            0..=2 => {
                // Append user message (occasionally milestone or effort-stamped)
                let content = if rng.gen_range(0, 4) == 0 {
                    format!("{MILESTONE_PREFIX}{step} | folded 2 msgs (~1000 tok)]\nsummary {step}")
                } else {
                    format!("user step {step}: {}", rng.gen_plain_unicode(0, 24))
                };
                let mut u = ChatMessage::user(content);
                if rng.gen_range(0, 3) == 0 {
                    let eff = *rng.choose(&["default", "low", "medium", "high"]);
                    u.effort = Some(format!("{eff} {}", warm.origin()));
                }
                msgs.push(u);
            }
            3..=5 => {
                // Append assistant message (occasionally with valid prefix-stamped reasoning_details + tool calls)
                let has_tc = rng.gen_bool();
                let tc_id = format!("t_{step}");
                let tcs = has_tc.then(|| vec![mk_call(&tc_id, "read_file", r#"{"path":"a.rs"}"#)]);
                let text = format!("asst {step}");
                let mut a = ChatMessage::assistant(Some(text.clone()), tcs);
                if let Some(d) = &last_digest {
                    if rng.gen_bool() {
                        a.reasoning_origin = Some(warm.origin());
                        let mut blocks = vec![
                            json!({"type":"thinking","thinking":format!("th_{step}"),"signature":format!("sig_{step}")}),
                            json!({"type":"text","text":text}),
                        ];
                        if has_tc {
                            blocks.push(json!({"type":"tool_use","id":tc_id,"name":"read_file","input":{"path":"a.rs"}}));
                        }
                        let stamped = json!({"prefix": crate::text::hex(d), "content": blocks});
                        a.reasoning_details = Some(RawValue::from_string(stamped.to_string()).unwrap());
                    }
                }
                msgs.push(a);
                if has_tc {
                    let mut tr = ChatMessage::tool(&tc_id, format!("tool out {step}"));
                    if rng.gen_range(0, 4) == 0 {
                        tr.images = Some(vec![Image {
                            mime: "image/png".into(),
                            data: "AAAA".into(),
                            width: 10,
                            height: 10,
                            label: Some("img.png".into()),
                        }]);
                    }
                    msgs.push(tr);
                }
            }
            6 => {
                // Append a system message (non-empty or empty)
                msgs.push(ChatMessage::system(if rng.gen_bool() { format!("sys_{step}") } else { String::new() }));
            }
            7 if msgs.len() > 2 => {
                // Mutate an earlier message in-place (content OR effort-only mutation!)
                let pos = rng.gen_range(0, msgs.len());
                if rng.gen_bool() {
                    if let Some(c) = msgs[pos].content.as_mut() {
                        c.push_str(&format!("_m{step}"));
                    }
                } else {
                    let eff = *rng.choose(&["default", "low", "medium", "high"]);
                    msgs[pos].effort = rng.gen_bool().then(|| format!("{eff} {}", warm.origin()));
                }
            }
            8 if msgs.len() > 4 => {
                // Shrink history
                let keep = rng.gen_range(2, msgs.len());
                msgs.truncate(keep);
            }
            9 => {
                // Toggle images or swap tools
                if rng.gen_bool() {
                    warm.images = !warm.images;
                } else {
                    cur_tools = *rng.choose(&tool_choices);
                }
            }
            10 => {
                // Change model or reasoning effort
                warm.model = (*rng.choose(&["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-4-5"])).into();
                warm.reasoning_effort = *rng.choose(&[None, Some(ReasoningEffort::Low), Some(ReasoningEffort::High)]);
            }
            _ => {
                // Blank assistant message (produces zero blocks)
                msgs.push(ChatMessage::assistant(Some("   ".into()), None));
            }
        }

        let (b_warm, d_warm, c_warm) = serialize_with_prefix_for_test(&warm, &msgs, 1024, cur_tools)
            .unwrap_or_else(|e| panic!("warm serialize failed at step {step}: {e}"));
        let mut cold = ChatClient::new(warm.base_url.clone(), warm.api_key.clone(), warm.model.clone(), warm.temperature, 1024);
        set_wire_api(&mut cold, WireApi::Anthropic);
        cold.reasoning_effort = warm.reasoning_effort;
        cold.images = warm.images;
        let (b_cold, d_cold, c_cold) = serialize_with_prefix_for_test(&cold, &msgs, 1024, cur_tools)
            .unwrap_or_else(|e| panic!("cold serialize failed at step {step}: {e}"));
        assert_eq!((&d_warm, c_warm), (&d_cold, c_cold), "Anthropic prefix digest mismatch at step {step}");
        assert_eq!(b_warm, b_cold, "Anthropic wire body mismatch at step {step}");
        last_digest = Some(d_warm);
    }

    // Part C: OpenRouter `anthropic/*` cache_control breakpoints.
    for (url, model, want_marks) in [
        ("https://openrouter.ai/api/v1", "anthropic/claude-opus-5-5", true),
        ("https://OPENROUTER.AI/api/v1", "~anthropic/claude-sonnet-5.5", true),
        ("https://openrouter.ai/api/v1", "google/gemini-3-pro", true),
        ("https://openrouter.ai/api/v1", "openai/gpt-5.6", false),
        ("https://openrouter.ai/api/v1", "deepseek/deepseek-r1", false),
        ("https://api.anthropic.com/v1", "anthropic/claude-opus-5-5", false),
        ("https://evil-openrouter.ai/api/v1", "anthropic/claude-opus-5-5", false),
    ] {
        let c = ChatClient::new(url.into(), None, model.into(), None, 64);
        assert_eq!(cache_marks_for_test(&c), want_marks, "{url} {model}");
        let sample = [ChatMessage::system("sys"), ChatMessage::user("u1"), ChatMessage::assistant(Some("a1".into()), None), ChatMessage::user("u2")];
        let body: Value = serde_json::from_slice(&serialize_chat_for_test(&c, &sample, 64, "[]").unwrap()).unwrap();
        let cc_count = body.to_string().matches("cache_control").count();
        assert_eq!(cc_count, if want_marks { 2 } else { 0 }, "{url} {model}: {body}");
        if want_marks {
            assert_eq!(body["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
            assert_eq!(body["messages"][3]["content"][0]["cache_control"]["type"], "ephemeral");
        }
    }
}

// ---------------------------------------------------------------------------
// T1-03: Responses API Wire, Item Order/Phase, Zero-Copy SSE & Nested Rate-Limit Errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_03_responses_wire_item_order_phase_fast_delta_and_rate_limits() {
    let mut rng = Rng::new(0x7103_0003);

    let mut rc = ChatClient::new("https://api.openai.com/v1".into(), None, "gpt-6-luna".into(), None, 64);
    set_wire_api(&mut rc, WireApi::Responses);
    let origin = rc.origin();

    // Part A: 200 random Responses `output` arrays under completed vs incomplete(max_output_tokens).
    for trial in 0..200usize {
        let n_items = rng.gen_range(1, 8);
        let mut completed_items = Vec::new();
        let mut exp_order = Vec::new();
        let mut exp_text = String::new();
        let mut exp_call_ids = Vec::new();

        for k in 0..n_items {
            match rng.gen_range(0, 3) {
                0 => {
                    let r = json!({"type":"reasoning","id":format!("rs_{trial}_{k}"),"status":"completed","summary":[],"encrypted_content":format!("enc_{trial}_{k}")});
                    completed_items.push(r);
                    exp_order.push(("reasoning", None));
                }
                1 => {
                    let phase = *rng.choose(&[None, Some("commentary"), Some("final_answer")]);
                    let txt = format!("msg_{trial}_{k}");
                    exp_text.push_str(&txt);
                    let mut m = json!({"id":format!("m_{trial}_{k}"),"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":txt}]});
                    if let Some(p) = phase {
                        m["phase"] = json!(p);
                    }
                    completed_items.push(m);
                    exp_order.push(("message", phase));
                }
                _ => {
                    let cid = format!("fc_{trial}_{k}");
                    let args = json!({"k": k}).to_string();
                    let fc = json!({"id":format!("fci_{trial}_{k}"),"type":"function_call","status":"completed","call_id":cid,"name":"read_file","arguments":args});
                    completed_items.push(fc);
                    exp_call_ids.push(cid);
                    exp_order.push(("function_call", None));
                }
            }
        }

        // Strict completed parse & replay round-trip
        let resp_ok = json!({"status":"completed","output":completed_items,"usage":{"input_tokens":10,"output_tokens":20}});
        let done = complete_for_test(&resp_ok).unwrap_or_else(|e| panic!("trial {trial}: {e}"));
        assert_eq!(done.content, exp_text);
        assert_eq!(done.finish_reason, if exp_call_ids.is_empty() { "stop" } else { "tool_calls" });
        let got_ids: Vec<&str> = done.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(got_ids, exp_call_ids);

        let mut msg = ChatMessage::assistant((!done.content.is_empty()).then_some(done.content), (!done.tool_calls.is_empty()).then_some(done.tool_calls));
        msg.reasoning_details = done.reasoning_details;
        msg.reasoning_origin = Some(origin.clone());
        let wire: Value = serde_json::from_slice(&resp_serialize_for_test(&rc, &[msg], 64, "[]").unwrap()).unwrap();
        let inp = wire["input"].as_array().unwrap();
        assert_eq!(inp.len(), exp_order.len(), "trial {trial}: replayed item count");
        for (it, (want_kind, want_phase)) in inp.iter().zip(&exp_order) {
            if *want_kind == "message" && it.get("type").is_none() {
                // Single unphased message without reasoning/interleaving serializes as plain assistant message
                assert_eq!(it["role"], "assistant");
                assert_eq!(*want_phase, None);
            } else {
                assert_eq!(it["type"].as_str(), Some(*want_kind), "trial {trial}: order mismatch {inp:?}");
                assert_eq!(it.get("phase").and_then(Value::as_str), *want_phase, "trial {trial}: phase mismatch");
            }
        }

        // Now add an in_progress reasoning AND/OR trailing incomplete function_call:
        // 1) strict `complete` MUST fail;
        // 2) `cut` MUST drop ONLY the incomplete items while preserving completed items, order & phase!
        let mut cut_items = completed_items.clone();
        cut_items.push(json!({"type":"reasoning","id":"rs_open","status":"in_progress","summary":[],"encrypted_content":"drop_me"}));
        cut_items.push(json!({"type":"function_call","status":"incomplete","call_id":"fc_bad","name":"write_file","arguments":"{\"path\":\"cut"}));
        assert!(complete_for_test(&json!({"status":"completed","output":cut_items})).is_err());

        let cut_res = cut_for_test(Value::Array(cut_items), exp_text.clone(), &json!({"input_tokens":10,"output_tokens":100}));
        assert_eq!(cut_res.finish_reason, "length");
        assert_eq!(cut_res.calls_complete, !exp_call_ids.is_empty());
        let cut_ids: Vec<&str> = cut_res.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(cut_ids, exp_call_ids, "trial {trial}: only incomplete trailing call must be dropped");
        if let Some(rd) = &cut_res.reasoning_details {
            let s = rd.get();
            assert!(!s.contains("drop_me") && !s.contains("fc_bad"), "trial {trial}: leaked incomplete item in {s}");
        }
    }

    // Part B: 500 random deltas verifying fast_resp_delta == serde_json.
    let ev_types = [
        ("response.output_text.delta", 0u8),
        ("response.refusal.delta", 0u8),
        ("response.reasoning_summary_text.delta", 1u8),
        ("response.function_call_arguments.delta", 2u8),
        ("response.reasoning_text.delta", 2u8),
    ];
    for _ in 0..500 {
        let (et, want_k) = *rng.choose(&ev_types);
        let delta_str = match rng.gen_range(0, 4) {
            0 => rng.gen_plain_unicode(0, 24),
            1 => String::new(),
            2 => format!("a\"b\\c\nd\t{}", rng.gen_plain_unicode(0, 8)),
            _ => format!("u\u{0001}x{}", rng.gen_text(0, 12)),
        };
        let extra = match rng.gen_range(0, 4) {
            0 => String::new(),
            1 => format!(",\"sequence_number\":{},\"item_id\":\"it_1\",\"logprobs\":[],\"obfuscation\":null", rng.gen_range(0, 999)),
            2 => ",\"extra\":true,\"flag\":false".into(),
            _ => ",\"delta\":\"dup\"".into(),
        };
        let raw = format!(
            "{{\"type\":\"{et}\"{extra},\"delta\":{}}}",
            serde_json::to_string(&delta_str).unwrap()
        );
        if let Some((k, t)) = fast_resp_delta_for_test(raw.as_bytes()) {
            let v: Value = serde_json::from_str(&raw).expect("fast_resp_delta accepted invalid JSON");
            assert_eq!(k, want_k, "wrong kind on {raw}");
            let want = v["delta"].as_str().expect("delta must be string");
            if k < 2 {
                assert_eq!(t, want, "byte-for-byte mismatch on {raw}");
            } else {
                assert_eq!(t.is_empty(), want.is_empty(), "empty mismatch on discarded delta {raw}");
            }
        }
    }

    // Part C: Nested/uncoded rate-limit errors classify retryable, while quota/plan limits do NOT.
    for (err, want_retry, want_lim) in [
        (json!({"code": null, "message": "Rate limit reached"}), true, true),
        (json!({"code": null, "message": "Too Many Requests"}), true, true),
        (json!({"code": "rate_limit_exceeded", "message": "busy"}), true, true),
        (json!({"code": "server_error", "message": "internal"}), true, false),
        (json!({"code": "subscription_sharing_usage_unavailable", "message": "tmp"}), true, false),
        (json!({"code": "subscription_sharing_usage_limit_exceeded", "message": "plan"}), false, false),
        (json!({"code": null, "message": "Rate limit reached: insufficient_quota"}), false, false),
        (json!({"type": "insufficient_quota", "message": "out"}), false, false),
    ] {
        let (_, retryable, limited, _) = failure_for_test(&err);
        assert_eq!((retryable, limited), (want_retry, want_lim), "error={err}");
    }

    // End-to-end loopback check for nested SSE rate-limit events retrying to success.
    let ok_resp_sse = format!(
        "data: {}\n\n",
        json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","status":"completed","content":[{"type":"output_text","text":"recovered"}]}]}})
    );
    let nested_err = format!("data: {}\n\n", json!({"type":"error","error":{"code":null,"message":"Too Many Requests"}}));
    let failed_rl = format!("data: {}\n\n", json!({"type":"response.failed","response":{"error":{"code":null,"message":"Rate limit reached"}}}));
    let (url, _, served, srv) = spawn_raw_server(vec![http_ok_sse(&nested_err), http_ok_sse(&failed_rl), http_ok_sse(&ok_resp_sse)]).await;
    let mut c_rl = ChatClient::new(url, None, "gpt-6-luna".into(), None, 64);
    set_wire_api(&mut c_rl, WireApi::Responses);
    let res = c_rl
        .stream_chat(&[ChatMessage::user("go")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
        .await
        .unwrap();
    srv.await.unwrap();
    assert_eq!((res.content.as_str(), served.load(Ordering::SeqCst)), ("recovered", 3));

    // Part D: xAI top-level tools vs OpenAI additional_tools + trailing notes at tail.
    let tools = json!([{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]).to_string();
    let hist = [
        ChatMessage::system("base rules"),
        ChatMessage::user("do work"),
        ChatMessage::assistant(Some("working".into()), None),
        ChatMessage::note("[Harness update: new tool added]"),
    ];

    let mut xai = ChatClient::new("https://api.x.ai/v1".into(), None, "grok-4.7".into(), None, 64);
    set_wire_api(&mut xai, WireApi::Responses);
    let xai_body: Value = serde_json::from_slice(&resp_serialize_for_test(&xai, &hist, 64, &tools).unwrap()).unwrap();
    assert!(xai_body["tools"].is_array() && xai_body["tools"].as_array().unwrap().len() == 1);
    assert!(!xai_body["input"].to_string().contains("additional_tools"));
    assert_eq!(xai_body["input"].as_array().unwrap().last().unwrap()["content"], "[Harness update: new tool added]");

    let oai_body: Value = serde_json::from_slice(&resp_serialize_for_test(&rc, &hist, 64, &tools).unwrap()).unwrap();
    assert!(oai_body.get("tools").is_none());
    let oai_in = oai_body["input"].as_array().unwrap();
    assert_eq!(oai_in[0]["role"], "developer");
    assert_eq!(oai_in[1]["type"], "additional_tools");
    assert_eq!(oai_in.last().unwrap()["content"], "[Harness update: new tool added]");
}

// ---------------------------------------------------------------------------
// T1-04: Apex v14a C5 WirePrefix u64 Fingerprint Cache & Same-Length In-Place Mutation
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_04_wire_prefix_u64_fingerprint_and_inplace_mutation() {
    let mut rng = Rng::new(0x7104_0004);

    for trial in 0..400usize {
        let wire = [WireApi::ChatCompletions, WireApi::Responses, WireApi::Anthropic][trial % 3];
        let mut warm = ChatClient::new("https://api.example.invalid/v1".into(), None, "m".into(), None, 64);
        set_wire_api(&mut warm, wire);
        warm.images = true;
        let origin = warm.origin();

        let n = rng.gen_range(4, 14);
        let mut msgs = Vec::with_capacity(n + 1);
        msgs.push(ChatMessage::system(format!("sys_{trial}_{}", "s".repeat(rng.gen_range(16, 400)))));
        for i in 1..n {
            let len = rng.gen_range(32, 1200);
            let m = match i % 3 {
                1 => {
                    let mut u = ChatMessage::user(format!("u{i}_{}", "a".repeat(len)));
                    if rng.gen_bool() {
                        u.images = Some(vec![Image {
                            mime: "image/png".into(),
                            data: "B".repeat(rng.gen_range(64, 512)),
                            width: 100,
                            height: 100,
                            label: Some(format!("img_{i}.png")),
                        }]);
                    }
                    u
                }
                2 => {
                    let mut a = ChatMessage::assistant(
                        Some(format!("a{i}_{}", "c".repeat(len))),
                        Some(vec![ToolCall {
                            id: format!("id_{trial}_{i}"),
                            kind: "function".into(),
                            function: ToolCallFunction {
                                name: "read_file".into(),
                                arguments: format!(r#"{{"path":"{}"}}"#, "p".repeat(rng.gen_range(16, 400))),
                            },
                            extra_content: Some(RawValue::from_string(format!(r#"{{"sig":"{}"}}"#, "e".repeat(64))).unwrap()),
                        }]),
                    );
                    a.reasoning_origin = Some(origin.clone());
                    a.reasoning_content = Some(format!("r{i}_{}", "d".repeat(rng.gen_range(32, 600))));
                    a
                }
                _ => {
                    let mut t = ChatMessage::tool(format!("id_{trial}_{}", i - 1), format!("t{i}_{}", "t".repeat(len)));
                    t.images = Some(vec![Image {
                        mime: "image/png".into(),
                        data: "Q".repeat(rng.gen_range(64, 512)),
                        width: 50,
                        height: 50,
                        label: Some(format!("shot_{i}.png")),
                    }]);
                    t
                }
            };
            msgs.push(m);
        }
        // Always end with a user message so all earlier messages sit inside the cached prefix (`..freeze`).
        msgs.push(ChatMessage::user("final tail user"));

        let serialize_for = |cl: &ChatClient, ms: &[ChatMessage]| -> Vec<u8> {
            match wire {
                WireApi::ChatCompletions => serialize_chat_for_test(cl, ms, 64, "[]").unwrap(),
                WireApi::Responses => resp_serialize_for_test(cl, ms, 64, "[]").unwrap(),
                WireApi::Anthropic => serialize_with_prefix_for_test(cl, ms, 64, "[]").unwrap().0,
            }
        };

        // Prime warm prefix cache
        let before_bytes = serialize_for(&warm, &msgs);
        let init_snapshot = msgs.clone();

        // Pick a prefix message and mutate 1 ASCII byte IN-PLACE without reallocating!
        let target = rng.gen_range(0, msgs.len() - 1);
        let orig_fp = msgs[target].wire_fp();
        let pos_mode = trial % 3; // 0=head, 1=mid (bias >64 for C5), 2=tail
        let flip_inplace = |s: &mut String, mode: usize, rng: &mut Rng| {
            let (ptr0, len0) = (s.as_ptr(), s.len());
            assert!(len0 >= 1);
            let off = match mode {
                0 => 0,
                1 => {
                    if len0 > 96 {
                        rng.gen_range(65, len0 - 1)
                    } else {
                        len0 / 2
                    }
                }
                _ => len0 - 1,
            };
            let old = s.as_bytes()[off];
            let new_ch = if old == b'X' { "Y" } else { "X" };
            s.replace_range(off..off + 1, new_ch);
            assert_eq!((s.as_ptr(), s.len()), (ptr0, len0), "mutation must be strictly in-place without reallocation");
        };

        let field = rng.gen_range(0, 5);
        if field == 0 {
            flip_inplace(msgs[target].content.as_mut().unwrap(), pos_mode, &mut rng);
        } else if field == 1 && msgs[target].tool_calls.is_some() {
            flip_inplace(&mut msgs[target].tool_calls.as_mut().unwrap()[0].function.arguments, pos_mode, &mut rng);
        } else if field == 2 && msgs[target].reasoning_content.is_some() {
            flip_inplace(msgs[target].reasoning_content.as_mut().unwrap(), pos_mode, &mut rng);
        } else if field == 3 && msgs[target].images.is_some() {
            flip_inplace(&mut msgs[target].images.as_mut().unwrap()[0].data, pos_mode, &mut rng);
        } else if field == 4 && msgs[target].tool_call_id.is_some() {
            flip_inplace(msgs[target].tool_call_id.as_mut().unwrap(), pos_mode, &mut rng);
        } else {
            flip_inplace(msgs[target].content.as_mut().unwrap(), pos_mode, &mut rng);
        }

        assert_ne!(msgs[target].wire_fp(), orig_fp, "trial {trial} target {target}: in-place 1-byte mutation must change wire_fp");
        let (s0, hit, s1) = wire_prefix_roundtrip(&origin, 1, &init_snapshot, &msgs);
        assert_eq!((s0, hit, s1), (0, false, 0), "trial {trial}: WirePrefix must invalidate on in-place mutation");

        let after_warm = serialize_for(&warm, &msgs);
        let mut cold = ChatClient::new(warm.base_url.clone(), None, warm.model.clone(), None, 64);
        set_wire_api(&mut cold, wire);
        cold.images = true;
        let after_cold = serialize_for(&cold, &msgs);
        assert_eq!(after_warm, after_cold, "trial {trial} ({wire:?}): warm WirePrefix diverged from cold serialize!");
        if field != 2 || wire == WireApi::ChatCompletions {
            // Note: Responses/Anthropic don't send plain reasoning_content; every other mutated field is on the wire.
            let skip_same = (field == 3 && msgs[target].role == "user")
                || (field == 2 && wire != WireApi::ChatCompletions);
            if !skip_same {
                assert_ne!(after_warm, before_bytes, "trial {trial}: mutated wire bytes should differ");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T1-05: Apex v14a M4 parallel_tool_calls Strict-Endpoint Fallback & No-Tools Guard
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_05_parallel_tool_calls_strict_fallback_and_no_tools_guard() {
    let tools_nonempty = json!([{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{}}}}]).to_string();
    let msgs = [ChatMessage::user("hi")];

    let statuses = [400u16, 422, 403];
    let bodies = [
        ("msg", r#"{"error":{"message":"Unknown parameter: 'Parallel_Tool_Calls'"}}"#, true),
        ("param", r#"{"error":{"message":"Invalid request","param":"parallel_tool_calls"}}"#, true),
        (
            "meta_raw",
            r#"{"error":{"message":"Provider error","metadata":{"raw":"{\"error\":{\"message\":\"Extra input: PARALLEL_TOOL_CALLS\"}}"}}}"#,
            true,
        ),
        ("unrelated", r#"{"error":{"message":"unknown model foo"}}"#, false),
    ];
    let tool_cases = [("with_tools", tools_nonempty.as_str(), true), ("empty_arr", "[]", false), ("empty_str", "", false)];

    for status in statuses {
        for (b_lbl, body, mentions_ptc) in bodies {
            for (t_lbl, tools_wire, has_tools) in tool_cases {
                let expect_fallback = matches!(status, 400 | 422) && has_tools && mentions_ptc;
                let scripted = if expect_fallback {
                    vec![http_status(status, "", body), http_ok_sse(FINISHED_SSE), http_ok_sse(FINISHED_SSE)]
                } else {
                    vec![http_status(status, "", body)]
                };
                let (url, req_bodies, served, srv) = spawn_raw_server(scripted).await;
                let client = ChatClient::new(url, None, "m".into(), None, 64);

                let r1 = client
                    .stream_chat(&msgs, 64, tools_wire, Arc::new(CancelToken::default()), |_| {})
                    .await;
                if expect_fallback {
                    assert_eq!(r1.unwrap().content, "all of it", "{status}/{b_lbl}/{t_lbl}");
                    // Second call must keep parallel_tool_calls latched OFF!
                    let r2 = client
                        .stream_chat(&msgs, 64, tools_wire, Arc::new(CancelToken::default()), |_| {})
                        .await
                        .unwrap();
                    assert_eq!(r2.content, "all of it");
                    srv.await.unwrap();
                    let reqs: Vec<Value> = req_bodies.lock().unwrap().iter().map(|b| serde_json::from_slice(b).unwrap()).collect();
                    assert_eq!(reqs.len(), 3, "{status}/{b_lbl}/{t_lbl}");
                    assert_eq!(reqs[0]["parallel_tool_calls"], json!(true));
                    assert!(reqs[1].get("parallel_tool_calls").is_none());
                    assert!(reqs[2].get("parallel_tool_calls").is_none());
                } else {
                    assert!(r1.is_err(), "must not retry {status}/{b_lbl}/{t_lbl}");
                    srv.await.unwrap();
                    assert_eq!(served.load(Ordering::SeqCst), 1, "{status}/{b_lbl}/{t_lbl}");
                    // Flag must still be latched ON for future tool calls!
                    let probe: Value = serde_json::from_slice(&serialize_chat_for_test(&client, &msgs, 64, &tools_nonempty).unwrap()).unwrap();
                    assert_eq!(probe["parallel_tool_calls"], json!(true), "must stay enabled after {status}/{b_lbl}/{t_lbl}");
                }
            }
        }
    }

    // Double-400 guard: even if server keeps returning 400 mentioning parallel_tool_calls after latch-off,
    // client stops after 2 requests (never infinite-loops).
    let ptc_err = http_status(400, "", r#"{"error":{"message":"parallel_tool_calls rejected"}}"#);
    let (url, _, served, srv) = spawn_raw_server(vec![ptc_err.clone(), ptc_err]).await;
    let client = ChatClient::new(url, None, "m".into(), None, 64);
    assert!(client.stream_chat(&msgs, 64, &tools_nonempty, Arc::new(CancelToken::default()), |_| {}).await.is_err());
    srv.await.unwrap();
    assert_eq!(served.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------------------
// T1-06: Reasoning Replay Fidelity, Duplicate Omission & <think> Stripping
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_06_reasoning_replay_duplicate_omission_and_think_stripping() {
    let mut rng = Rng::new(0x7106_0006);

    let mut c_or = ChatClient::new("https://openrouter.ai/api/v1".into(), None, "m".into(), None, 64);
    set_prefer_reasoning_details(&mut c_or, true);
    let origin = c_or.origin();

    for trial in 0..400usize {
        let p1 = rng.gen_plain_unicode(1, 20);
        let p2 = rng.gen_plain_unicode(1, 20);
        let joined = format!("{p1}{p2}");
        let distinct = format!("DIFF_{trial}_{}", rng.gen_plain_unicode(1, 10));

        // 1. details_repeat_plaintext invariants:
        // Encrypted-only block NEVER repeats plaintext.
        let enc_only = RawValue::from_string(
            json!([{"type":"reasoning.encrypted","data":"gAAAAAB==","id":"e1"}]).to_string(),
        )
        .unwrap();
        assert!(!details_repeat_plaintext(&enc_only, &joined, false));
        assert!(!details_repeat_plaintext(&enc_only, &joined, true));

        // Mixed text + encrypted: repeats ONLY with allow_other=true, NEVER with allow_other=false!
        let mixed_dup = RawValue::from_string(
            json!([
                {"type":"reasoning.text","text":p1,"index":0},
                {"type":"reasoning.encrypted","data":"ENC==","id":"e1","index":1},
                {"type":"reasoning.text","text":p2,"index":2},
            ])
            .to_string(),
        )
        .unwrap();
        assert!(!details_repeat_plaintext(&mixed_dup, &joined, false), "must not claim encrypted block is plaintext-only");
        assert!(details_repeat_plaintext(&mixed_dup, &joined, true));
        assert!(!details_repeat_plaintext(&mixed_dup, &distinct, true), "distinct plaintext must never match");

        // Non-object in raw details array makes details_repeat_plaintext return false.
        let non_obj_elem = rng.choose(&[Value::Null, json!(42), json!("junk"), json!(true), json!([])]).clone();
        let with_non_obj = RawValue::from_string(
            json!([non_obj_elem.clone(), {"type":"reasoning.text","text":joined}]).to_string(),
        )
        .unwrap();
        assert!(!details_repeat_plaintext(&with_non_obj, &joined, true));
        assert!(!details_repeat_plaintext(&with_non_obj, &joined, false));

        // 2. Non-object filtering in BOTH streaming merge_reasoning_detail AND one-shot parse_complete_response!
        let stream_parts = vec![
            non_obj_elem.clone(),
            json!({"type":"reasoning.text","text":p1,"index":0}),
            json!(123),
            json!("str"),
            json!({"type":"reasoning.encrypted","data":"AAA","id":"e1","index":1}),
            json!({"type":"reasoning.text","text":p2,"index":0}),
            Value::Null,
        ];
        let merged = merge_reasoning_details_for_test(stream_parts.clone());
        assert!(merged.iter().all(Value::is_object), "trial {trial}: non-object leaked through merge_reasoning_detail: {merged:?}");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["text"].as_str(), Some(joined.as_str()));
        assert_eq!(merged[1]["data"].as_str(), Some("AAA"));

        let oneshot_v = json!({"choices":[{"message":{"content":"ok","reasoning_details":stream_parts},"finish_reason":"stop"}]});
        let (parsed_os, _) = parse_complete_for_test(&oneshot_v).unwrap();
        let os_arr: Vec<Value> = serde_json::from_str(parsed_os.reasoning_details.as_deref().unwrap().get()).unwrap();
        assert!(os_arr.iter().all(Value::is_object), "trial {trial}: non-object leaked through parse_complete_response: {os_arr:?}");
        assert_eq!(os_arr.len(), 3);

        // All-non-object reasoning_details must collapse to None!
        let only_junk = json!({"choices":[{"message":{"content":"ok","reasoning_details":[null, 1, "x", []]},"finish_reason":"stop"}]});
        assert!(parse_complete_for_test(&only_junk).unwrap().0.reasoning_details.is_none());

        // 3. Wire replay fidelity: duplicate omission preserves encrypted reasoning_details,
        //    distinct plaintext keeps BOTH, and extra_content round-trips ONLY on matching origin!
        let ex_sig = json!({"google":{"thought_signature":format!("ts_{trial}")}});
        let mut tc = mk_call("c1", "read_file", r#"{"path":"a.rs"}"#);
        tc.extra_content = Some(RawValue::from_string(ex_sig.to_string()).unwrap());

        let mut msg_dup = ChatMessage::assistant(Some("ok".into()), Some(vec![tc.clone()]));
        msg_dup.reasoning_content = Some(joined.clone());
        msg_dup.reasoning_details = Some(mixed_dup);
        msg_dup.reasoning_origin = Some(origin.clone());
        let wire_dup: Value = serde_json::from_slice(&serialize_chat_for_test(&c_or, &[msg_dup.clone()], 64, "[]").unwrap()).unwrap();
        let m0 = &wire_dup["messages"][0];
        assert!(m0.get("reasoning_content").is_none(), "duplicate plaintext should be omitted when prefer_reasoning_details");
        assert!(m0["reasoning_details"].to_string().contains("ENC=="), "encrypted block must be preserved!");
        assert_eq!(m0["tool_calls"][0]["extra_content"], ex_sig, "extra_content must round-trip on same origin");

        // When prefer_reasoning_details is true (OpenRouter / compat), distinct plaintext is STILL suppressed
        // in favor of reasoning_details (0 double-reasoning bloat!).
        let mut msg_dist = msg_dup.clone();
        msg_dist.reasoning_content = Some(distinct.clone());
        let wire_dist: Value = serde_json::from_slice(&serialize_chat_for_test(&c_or, &[msg_dist], 64, "[]").unwrap()).unwrap();
        assert!(wire_dist["messages"][0].get("reasoning_content").is_none());
        assert!(wire_dist["messages"][0].get("reasoning_details").is_some());

        // On a standard endpoint without prefer_reasoning_details, verbatim duplicate is omitted while distinct plaintext keeps BOTH!
        let c_std = ChatClient::new("https://api.example.invalid/v1".into(), None, "m".into(), None, 64);
        let std_origin = c_std.origin();
        let mut msg_std_dup = msg_dup.clone();
        msg_std_dup.reasoning_origin = Some(std_origin.clone());
        let wire_std_dup: Value = serde_json::from_slice(&serialize_chat_for_test(&c_std, &[msg_std_dup], 64, "[]").unwrap()).unwrap();
        assert!(wire_std_dup["messages"][0].get("reasoning_content").is_none());
        assert!(wire_std_dup["messages"][0].get("reasoning_details").is_some());

        let mut msg_std_dist = msg_dup.clone();
        msg_std_dist.reasoning_origin = Some(std_origin);
        msg_std_dist.reasoning_content = Some(distinct);
        let wire_std_dist: Value = serde_json::from_slice(&serialize_chat_for_test(&c_std, &[msg_std_dist], 64, "[]").unwrap()).unwrap();
        assert!(wire_std_dist["messages"][0].get("reasoning_content").is_some());
        assert!(wire_std_dist["messages"][0].get("reasoning_details").is_some());

        // Foreign origin must strip reasoning AND extra_content!
        let mut msg_foreign = msg_dup;
        msg_foreign.reasoning_origin = Some("other-origin".into());
        let wire_for: Value = serde_json::from_slice(&serialize_chat_for_test(&c_or, &[msg_foreign], 64, "[]").unwrap()).unwrap();
        assert!(wire_for["messages"][0].get("reasoning_content").is_none());
        assert!(wire_for["messages"][0].get("reasoning_details").is_none());
        assert!(wire_for["messages"][0]["tool_calls"][0].get("extra_content").is_none());

        // 4. strip_leading_think: never panics & strictly idempotent (including chained blocks!).
        let mut s = String::new();
        let lead_blocks = rng.gen_range(0, 4);
        for _ in 0..lead_blocks {
            if rng.gen_bool() {
                s.push_str("  \n");
            }
            let (o, cl) = if rng.gen_bool() { ("<think>", "</think>") } else { ("<thinking>", "</thinking>") };
            s.push_str(o);
            s.push_str(&rng.gen_text(0, 16));
            if rng.gen_range(0, 5) != 0 {
                s.push_str(cl);
            }
        }
        let tail = rng.gen_text(0, 24);
        s.push_str(&tail);
        if let Some(stripped) = strip_leading_think(&s) {
            assert_eq!(
                strip_leading_think(&stripped),
                None,
                "trial {trial}: strip_leading_think must be idempotent! input={s:?} once={stripped:?}"
            );
            assert!(
                !stripped.trim_start().starts_with("<think>") && !stripped.trim_start().starts_with("<thinking>"),
                "trial {trial}: residual leading think tag in {stripped:?}"
            );
        } else {
            assert!(!s.trim_start().starts_with("<think>") && !s.trim_start().starts_with("<thinking>"));
        }
    }
}

// ---------------------------------------------------------------------------
// T1-07: HTTP Retry Classification, Cut-Body Status Scope, Mid-Stream Faults & Truncated Stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_07_http_retry_status_cut_body_midstream_and_eof() {
    let table: &[(u16, bool, bool)] = &[
        // (status, retryable_normal, retryable_cut_body)
        (400, false, false),
        (401, false, false),
        (403, false, false),
        (404, false, false),
        (408, true, true),
        (413, false, false),
        (422, false, false),
        (429, true, true),
        (500, true, false),
        (501, false, false),
        (502, true, true),
        (503, true, true),
        (504, true, true),
        (520, true, false),
        (529, true, false),
    ];

    // 1. Exhaustive status x {normal, truncated body}
    for &(code, want_norm, want_cut) in table {
        assert_eq!(is_retryable_status_for_test(code), want_norm, "is_retryable_status({code})");
        assert_eq!(is_gateway_status_for_test(code), matches!(code, 502..=504), "is_gateway_status({code})");

        // Normal body
        let norm_resps = if want_norm {
            vec![http_status(code, "", r#"{"error":{"message":"transient"}}"#), http_ok_sse(FINISHED_SSE)]
        } else {
            vec![http_status(code, "", r#"{"error":{"message":"permanent"}}"#)]
        };
        let (url, _, served, srv) = spawn_raw_server(norm_resps).await;
        let res = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
            .await;
        srv.await.unwrap();
        assert_eq!((res.is_ok(), served.load(Ordering::SeqCst)), (want_norm, if want_norm { 2 } else { 1 }), "normal status {code}");

        // Truncated body (Content-Length much larger than bytes sent before EOF)
        let cut_resps = if want_cut {
            vec![http_truncated_status(code, r#"{"err"#), http_ok_sse(FINISHED_SSE)]
        } else {
            vec![http_truncated_status(code, r#"{"err"#)]
        };
        let (url2, _, served2, srv2) = spawn_raw_server(cut_resps).await;
        let res2 = ChatClient::new(url2, None, "m".into(), None, 64)
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
            .await;
        srv2.await.unwrap();
        if !want_norm {
            // Non-retryable 4xx/501 MUST NEVER retry even on cut body!
            assert!(res2.is_err() && served2.load(Ordering::SeqCst) == 1, "non-retryable {code} retried on cut body!");
        } else {
            assert_eq!((res2.is_ok(), served2.load(Ordering::SeqCst)), (want_cut, if want_cut { 2 } else { 1 }), "cut status {code}");
        }
    }

    // 2. Retry-After matrix: secs, HTTP-date, garbage, negative, huge (>60s)
    for (ra_val, should_retry) in [
        ("0", true),
        ("2", true),
        ("Wed, 21 Oct 2026 07:28:00 GMT", true),
        ("garbage-not-a-number", true),
        ("-5", true),
        ("61", false),
        ("99999", false),
    ] {
        let hdr = format!("Retry-After: {ra_val}\r\n");
        let resps = if should_retry {
            vec![http_status(429, &hdr, r#"{"error":{"message":"slow"}}"#), http_ok_sse(FINISHED_SSE)]
        } else {
            vec![http_status(429, &hdr, r#"{"error":{"message":"slow"}}"#)]
        };
        let (url, _, served, srv) = spawn_raw_server(resps).await;
        let res = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
            .await;
        srv.await.unwrap();
        assert_eq!((res.is_ok(), served.load(Ordering::SeqCst)), (should_retry, if should_retry { 2 } else { 1 }), "Retry-After: {ra_val}");
        if !should_retry {
            assert!(res.err().unwrap().contains(&format!("retry after {ra_val}s")));
        }
    }

    // 3. Mid-stream error JSON (retryable vs non-retryable)
    for (err_json, should_retry) in [
        (json!({"code": 429, "message": "rate limited"}), true),
        (json!({"code": 503, "message": "overloaded"}), true),
        (json!({"type": "server_error", "message": "internal"}), true),
        (json!({"code": 400, "message": "bad request"}), false),
        (json!({"code": 401, "message": "unauthorized"}), false),
        (json!({"code": "insufficient_quota", "message": "out"}), false),
    ] {
        let chunk = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":""},"finish_reason":"error"}],"error":err_json})
        );
        let resps = if should_retry { vec![http_ok_sse(&chunk), http_ok_sse(FINISHED_SSE)] } else { vec![http_ok_sse(&chunk)] };
        let (url, _, served, srv) = spawn_raw_server(resps).await;
        let res = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {})
            .await;
        srv.await.unwrap();
        assert_eq!((res.is_ok(), served.load(Ordering::SeqCst)), (should_retry, if should_retry { 2 } else { 1 }), "midstream err {err_json}");
    }

    // 4. EOF without [DONE]/finish_reason NEVER returns clean "stop" or "tool_calls"!
    let cut_attempts = 1 + cut_retries_for_test() as usize;
    let empty_attempts = max_attempts_for_test() as usize;
    for (label, sse, want_attempts) in [
        ("empty_eof", "", empty_attempts),
        ("partial_text_eof", "data: {\"choices\":[{\"delta\":{\"content\":\"half\"},\"finish_reason\":null}]}\n\n", cut_attempts),
        ("partial_call_eof", "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\"}}]},\"finish_reason\":null}]}\n\n", cut_attempts),
    ] {
        let (url, _, served, srv) = spawn_raw_server(vec![http_ok_sse(sse); want_attempts]).await;
        let mut c = ChatClient::new(url, None, "m".into(), None, 64);
        set_idle_timeout(&mut c, Duration::from_secs(5));
        let res = c.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {}).await.unwrap();
        srv.await.unwrap();
        assert_eq!(served.load(Ordering::SeqCst), want_attempts, "{label}");
        assert_eq!(res.finish_reason, TRUNCATED, "{label} must NEVER return clean stop");
    }
}

// ---------------------------------------------------------------------------
// T1-08: Provider Resolution, API Key Host/HTTP Isolation, $$ Expansion, Header Dedup/Merge & Effort Validation
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_08_provider_resolution_host_isolation_secrets_headers_effort_usage() {
    let mut rng = Rng::new(0x7108_0008);

    // 1. 400 random URL pairs: same_server invariants & plain HTTP credential isolation.
    let schemes = ["http", "https"];
    let hosts = [
        ("api.example.com", false),
        ("API.EXAMPLE.COM", false),
        ("192.168.1.5", false),
        ("localhost.evil.com", false),
        ("127.0.0.1", true),
        ("localhost", true),
        ("LOCALHOST", true),
        ("[::1]", true),
        ("[::ffff:127.0.0.1]", true),
        ("0.0.0.0", true),
    ];
    let ports = ["", ":80", ":443", ":8080", ":11434"];
    let paths = ["", "/v1", "/v2/chat", "/api/v1/"];

    for _ in 0..400 {
        let s1 = *rng.choose(&schemes);
        let (h1, lb1) = *rng.choose(&hosts);
        let p1 = *rng.choose(&ports);
        let path1 = *rng.choose(&paths);
        let u1 = format!("{s1}://{h1}{p1}{path1}");

        let s2 = *rng.choose(&schemes);
        let (h2, _) = *rng.choose(&hosts);
        let p2 = *rng.choose(&ports);
        let path2 = *rng.choose(&paths);
        let u2 = format!("{s2}://{h2}{p2}{path2}");

        assert!(same_server(&u1, &u1), "reflexivity failed for {u1}");
        assert_eq!(same_server(&u1, &u2), same_server(&u2, &u1), "symmetry failed for {u1} vs {u2}");

        let parsed1 = reqwest::Url::parse(&u1).unwrap();
        let parsed2 = reqwest::Url::parse(&u2).unwrap();
        let oracle_same = parsed1.scheme() == parsed2.scheme()
            && parsed1.host_str() == parsed2.host_str()
            && parsed1.port_or_known_default() == parsed2.port_or_known_default();
        assert_eq!(same_server(&u1, &u2), oracle_same, "same_server oracle mismatch: {u1} vs {u2}");

        // Plain HTTP credential refusal oracle
        let refused = plain_http_refusal_for_test(&u1).is_some();
        assert_eq!(refused, s1 == "http" && !lb1, "plain_http_refusal mismatch for {u1}");

        // Credential detection across api_key, cred headers, non-cred headers, URL userinfo
        let mut c = ChatClient::new(u1.clone(), None, "m".into(), None, 64);
        assert!(!sends_credential_for_test(&c));
        c.api_key = Some("sk-secret".into());
        assert!(sends_credential_for_test(&c));
        c.api_key = None;
        c.headers = vec![("X-Custom-Route".into(), "1".into())];
        assert!(!sends_credential_for_test(&c));
        let cred_h = *rng.choose(&["Authorization", "X-API-Key", "X-Auth-Token", "Cookie", "X-Client-Secret"]);
        c.headers.push((cred_h.into(), "v".into()));
        assert!(sends_credential_for_test(&c));
    }

    // 2. Provider resolution: unknown provider, malformed file, and settings api_key host isolation.
    let dir = TempDir::new("prov");
    std::fs::write(providers_path(dir.path()), "{bad json").unwrap();
    invalidate_providers_cache();
    let s_bad = Settings { provider: Some("p".into()), model: "m".into(), ..Default::default() };
    assert!(matches!(resolve_endpoint(&s_bad, dir.path()), Err(ResolveError::InvalidProvidersFile(_))));

    std::fs::write(
        providers_path(dir.path()),
        json!({
            "providers": {
                "same": {"base_url": "https://API.Example.com:443/v2", "models": [{"id": "m", "context_tokens": 32768}]},
                "other": {"base_url": "https://other.example.com/v1", "models": [{"id": "m", "context_tokens": 32768}]},
                "plain": {"base_url": "http://api.example.com/v1", "models": [{"id": "m", "context_tokens": 32768}]}
            }
        })
        .to_string(),
    )
    .unwrap();
    invalidate_providers_cache();

    let base_s = Settings {
        base_url: "https://api.example.com/v1".into(),
        api_key: Some("sk-settings-only".into()),
        model: "m".into(),
        ..Default::default()
    };
    assert!(matches!(
        resolve_endpoint(&Settings { provider: Some("nonexistent".into()), ..base_s.clone() }, dir.path()),
        Err(ResolveError::UnknownProvider(ref n)) if n == "nonexistent"
    ));
    assert_eq!(
        resolve_endpoint(&Settings { provider: Some("same".into()), ..base_s.clone() }, dir.path()).unwrap().api_key.as_deref(),
        Some("sk-settings-only")
    );
    for isolated in ["other", "plain"] {
        let ep = resolve_endpoint(&Settings { provider: Some(isolated.into()), ..base_s.clone() }, dir.path()).unwrap();
        assert_eq!(ep.api_key, None, "settings api_key leaked to {isolated}");
        assert!(ep.key_hint.is_some());
    }

    // 3. expand_secret (`$$ -> $`, unset vars, empty, literal).
    assert_eq!(expand_secret("$$literal").as_deref(), Some("$literal"));
    assert_eq!(expand_secret("  $$$two  ").as_deref(), Some("$$two"));
    assert_eq!(expand_secret("plain-secret").as_deref(), Some("plain-secret"));
    assert_eq!(expand_secret(""), None);
    assert_eq!(expand_secret("   "), None);
    assert_eq!(expand_secret("$"), None);
    let unset = format!("$OPENMAX_PROP_UNSET_{}", uuid::Uuid::new_v4().simple());
    assert_eq!(expand_secret(&unset), None);
    if let Ok(path_val) = std::env::var("PATH") {
        if !path_val.trim().is_empty() {
            assert_eq!(expand_secret("$PATH").as_deref(), Some(path_val.trim()));
        }
    }

    // 4. expand_headers + request_headers case-insensitive dedup (Authorization/Content-Type) & comma-merge (anthropic-beta).
    let mut raw_map = BTreeMap::new();
    raw_map.insert("  ".into(), "drop".into());
    raw_map.insert("X-Drop-Unset".into(), unset);
    raw_map.insert("X-Dollar".into(), "$$kept".into());
    raw_map.insert("Authorization".into(), "Bearer custom".into());
    let expanded = expand_headers(&raw_map);
    assert!(expanded.iter().any(|(k, v)| k == "X-Dollar" && v == "$kept"));
    assert!(!expanded.iter().any(|(k, _)| k.trim().is_empty() || k == "X-Drop-Unset"));

    for _ in 0..80 {
        let wire = *rng.choose(&[WireApi::ChatCompletions, WireApi::Responses, WireApi::Anthropic]);
        let mut c = ChatClient::new("https://api.example.invalid/v1".into(), Some("sk".into()), "m".into(), None, 64);
        set_wire_api(&mut c, wire);
        let auth_cases = ["Authorization", "authorization", "AUTHORIZATION"];
        let ct_cases = ["Content-Type", "content-type", "CONTENT-TYPE"];
        let beta_cases = ["Anthropic-Beta", "anthropic-beta", "ANTHROPIC-BETA"];
        for _ in 0..rng.gen_range(1, 4) {
            c.headers.push(((*rng.choose(&auth_cases)).into(), format!("Bearer t{}", rng.gen_range(0, 5))));
        }
        for _ in 0..rng.gen_range(1, 4) {
            c.headers.push(((*rng.choose(&ct_cases)).into(), "application/json; charset=utf-8".into()));
        }
        c.headers.push(((*rng.choose(&beta_cases)).into(), "beta-a, beta-b".into()));
        c.headers.push(((*rng.choose(&beta_cases)).into(), "BETA-B, beta-c".into()));
        let hdrs = request_headers_for_test(&c, Some("sk"), Some("beta-a"));
        assert_eq!(hdrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type")).count(), 1);
        assert_eq!(hdrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case("authorization")).count(), 1);
        let betas: Vec<&str> = hdrs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(betas, vec!["beta-a,beta-b,beta-c"]);
    }

    // 5. validate_reasoning_effort Cartesian product.
    let bases = [
        "https://api.x.ai/v1",
        "https://api.anthropic.com/v1",
        "https://api.openai.com/v1",
        "http://127.0.0.1:8080/v1",
        "https://openrouter.ai/api/v1",
    ];
    let wires = [WireApi::ChatCompletions, WireApi::Responses, WireApi::Anthropic];
    let models = ["grok-4.7", "grok-3-mini", "claude-opus-5-5", "gpt-6-luna", "deepseek-v4", "x-ai/grok-4.1"];
    let efforts = [
        None,
        Some(ReasoningEffort::None),
        Some(ReasoningEffort::Minimal),
        Some(ReasoningEffort::Low),
        Some(ReasoningEffort::Medium),
        Some(ReasoningEffort::High),
        Some(ReasoningEffort::XHigh),
        Some(ReasoningEffort::Max),
    ];
    for base in bases {
        for wire in wires {
            for model in models {
                let allowed = effort_levels(base, wire, model);
                for effort in efforts {
                    let res = validate_reasoning_effort(base, wire, model, effort);
                    let want_ok = effort.is_none_or(|e| allowed.contains(&e.as_str()));
                    assert_eq!(res.is_ok(), want_ok, "base={base} wire={wire:?} model={model} effort={effort:?}");
                }
            }
        }
    }

    // 6. Usage accounting: prompt_cache_hit_tokens & reasoning-beside-completion vs included.
    for _ in 0..100 {
        let pt = rng.gen_range(10, 100_000) as u64;
        let ct = rng.gen_range(1, 20_000) as u64;
        let rt = rng.gen_range(1, 10_000) as u64;
        let hit = rng.gen_range(0, pt as usize) as u64;
        let beside = rng.gen_bool();
        let total = if beside { pt + ct + rt } else { pt + ct };
        let v = json!({
            "prompt_tokens": pt,
            "completion_tokens": ct,
            "total_tokens": total,
            "prompt_cache_hit_tokens": hit,
            "completion_tokens_details": {"reasoning_tokens": rt}
        });
        let u = parse_usage_for_test(&v).unwrap();
        assert_eq!(u.prompt_tokens, pt);
        assert_eq!(u.completion_tokens, ct);
        assert_eq!(u.cached_tokens, Some(hit));
        assert_eq!(u.reasoning_tokens, Some(rt));
        assert_eq!(u.output_tokens, if beside { ct + rt } else { ct });
    }
}

// ---------------------------------------------------------------------------
// T1-09: Apex v14b 272k Tariff-Cliff Shield & 16k Reasoning Step-Down Floor
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_09_tariff_cliff_shield_and_16k_reasoning_step_down_floor() {
    let mut rng = Rng::new(0x7109_0009);
    let models = [
        "gpt-6-luna",
        "openai/GPT-6.2-sol",
        "gpt-5.6",
        "zai-org/GLM-5.3",
        "deepseek-reasoner",
        "deepseek-v4.1",
        "claude-opus-5-5",
        "grok-4.7",
        "gemini-3-pro",
        "qwen3-coder",
        "o3",
        "llama-3-8b",
        "plain-non-reasoning",
    ];
    let efforts = [
        None,
        Some(ReasoningEffort::None),
        Some(ReasoningEffort::Low),
        Some(ReasoningEffort::Medium),
        Some(ReasoningEffort::High),
        Some(ReasoningEffort::XHigh),
    ];
    let ctx_choices = [32_768usize, 64_000, 127_999, 128_000, 200_000, 256_000, 400_000, 1_000_000];
    let dir = TempDir::new("cliff-floor");

    for trial in 0..500usize {
        let model = *rng.choose(&models);
        let ctx = *rng.choose(&ctx_choices);
        let effort = *rng.choose(&efforts);
        let long_above = match rng.gen_range(0, 4) {
            0 => None,
            1 => Some(rng.gen_range(1_000, 28_001)), // <= 28_000 ignored!
            2 => Some(200_000),
            _ => Some(rng.gen_range(30_000, 500_000)),
        };
        let prices = rng.gen_bool().then_some(Prices {
            input: 2.0,
            cached_input: 0.2,
            output: 8.0,
            cache_write: None,
            long_above,
            long_multiplier: Some(2.0),
        });

        let base_url = format!("http://prop-t1-09-{trial}.invalid/v1");
        // Filter out efforts disallowed by the model's endpoint table (e.g. grok-4.* forbids `none`),
        // while asserting resolve_endpoint rejects them when disallowed.
        let valid_effort = if validate_reasoning_effort(&base_url, WireApi::ChatCompletions, model, effort).is_ok() {
            effort
        } else {
            let bad = Settings {
                base_url: base_url.clone(),
                model: model.into(),
                context_tokens: Some(ctx),
                reasoning_effort: effort,
                ..Default::default()
            };
            assert!(matches!(resolve_endpoint(&bad, &dir.join("none")), Err(ResolveError::ReasoningEffort(_))));
            None
        };
        let settings = Settings {
            base_url: base_url.clone(),
            model: model.into(),
            context_tokens: Some(ctx),
            reasoning_effort: valid_effort,
            ..Default::default()
        };
        let mut ep = resolve_endpoint(&settings, &dir.join("none")).unwrap();
        ep.prices = prices;

        // 1. tariff_cliff_tokens() oracle: explicit long_above > 28_000 wins; else gpt-6* -> Some(272_000); else None.
        let expected_cliff = prices
            .and_then(|p| p.long_above)
            .filter(|&t| t > 28_000)
            .or_else(|| model.to_ascii_lowercase().contains("gpt-6").then_some(272_000));
        assert_eq!(ep.tariff_cliff_tokens(), expected_cliff, "trial {trial} model={model} prices={prices:?}");

        // 2. reasoning_step_down_floor() invariants
        let floor = ep.reasoning_step_down_floor();
        if ctx < 128_000 {
            assert_eq!(floor, 0, "trial {trial}: ctx={ctx} < 128k must have floor 0");
        } else {
            assert!(floor == 0 || floor == 16_384, "trial {trial}: unexpected floor {floor}");
        }

        if floor == 16_384 {
            // Ensure starting ceiling & room >= 16_384
            let init_max_ge = ep.max_tokens >= 16_384;
            assert!(ep.reply_ceiling >= 16_384 && ep.reply_room >= 16_384, "trial {trial}: initial ceiling/room below 16k");

            // A) Repeated step_down_half honors 16k soft floor & 8k hard fallback floor (Blind Challenger #14).
            let mut ep_half = ep.clone();
            let mut bound = ep_half.reply_ceiling;
            let hard_floor = ep_half.reply_reserve.max(8_192);
            for _ in 0..8 {
                let lim = *rng.choose(&[4_096, 8_192, 16_383, 16_384, 20_000, 24_000, 32_768, 65_536, 131_072]);
                let ok = ep_half.step_down_half(lim, &mut bound);
                if lim < 16_384 || lim <= hard_floor {
                    assert!(!ok, "trial {trial}: step_down_half must refuse lim={lim} (<16384 or <= {hard_floor})");
                }
                assert!(ep_half.reply_ceiling >= hard_floor && ep_half.reply_room >= hard_floor && bound >= hard_floor);
                if init_max_ge {
                    assert!(ep_half.max_tokens >= hard_floor);
                }
            }

            // B) Random CutState sequences + CutState::step_down never drops below 16_384!
            let mut ep_cs = ep.clone();
            ep_cs.reply_ceiling = ep_cs.reply_ceiling.max(131_072);
            let mut cs = CutState { raise: rng.gen_range(0, 6) as u32, base_raise: rng.gen_range(0, 4) as u32, ..Default::default() };
            for _ in 0..10 {
                let prompt = rng.gen_range(100, 8_000);
                let lim = ep_cs.raised_limit(prompt, cs.raise);
                match rng.gen_range(0, 4) {
                    0 => {
                        cs.on_cut();
                        cs.cuts += 1;
                        let _ = cs.advance(&ep_cs, prompt, true, rng.gen_bool(), false, true);
                    }
                    1 => {
                        let accepted = rng.gen_range(0, 16_384);
                        if let Some(lower) = cs.step_down(&mut ep_cs, prompt, lim, accepted) {
                            assert!(lower >= 16_384, "trial {trial}: CutState::step_down dropped to {lower} < 16_384");
                        }
                        assert!(ep_cs.reply_ceiling >= 16_384 && ep_cs.reply_room >= 16_384);
                    }
                    2 => cs.on_uncut(rng.gen_bool(), ep_cs.keeps_base_ask()),
                    _ => cs.on_refused(),
                }
            }

            // C) Injecting a smaller remembered_ceiling (e.g. 4_096) NEVER drops below hard_floor (8_192; Blind Challenger #14).
            let small_cap = rng.gen_range(1_024, 16_000);
            let fresh_url = format!("http://prop-t1-09-rem-{trial}.invalid/v1");
            remember_ceiling_for_test(&fresh_url, model, small_cap);
            let re = resolve_endpoint(
                &Settings { base_url: fresh_url, ..settings },
                &dir.join("none"),
            )
            .unwrap();
            let re_hard_floor = re.reply_reserve.max(8_192);
            assert!(re.reply_ceiling >= re_hard_floor, "trial {trial}: remembered_ceiling={small_cap} pulled reply_ceiling to {}", re.reply_ceiling);
            assert!(re.reply_room >= re_hard_floor, "trial {trial}: remembered_ceiling={small_cap} pulled reply_room to {}", re.reply_room);
            if init_max_ge {
                assert!(re.max_tokens >= re_hard_floor, "trial {trial}: remembered_ceiling={small_cap} pulled max_tokens to {}", re.max_tokens);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T1-10: Near-Stop Guard, recover_request_error State Machine & RequestSpend Atomic Budget
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_10_near_stop_guard_recover_request_error_and_request_spend() {
    let mut rng = Rng::new(0x7110_0010);

    // Part A: 400 random (CompletionResult, limit, effort) for hit_output_cap & classify_cut (near-stop guard).
    let frs = ["stop", "length", "tool_calls", "refusal", "cancelled", TRUNCATED];
    for trial in 0..400usize {
        let limit = *rng.choose(&[4_096usize, 8_192, 16_384, 32_768, 65_536, 131_072]);
        let effort = *rng.choose(&[None, Some(ReasoningEffort::Low), Some(ReasoningEffort::High)]);
        let reports_cuts = rng.gen_bool();
        let mut ep = mk_endpoint("m", 200_000, 160_000, effort, None);
        ep.reports_cuts = reports_cuts;

        let fr = *rng.choose(&frs);
        let content_len = *rng.choose(&[0usize, 10, 80, 128, 256, 600]);
        let content = "x".repeat(content_len);
        let has_trunc_tc = rng.gen_range(0, 6) == 0;
        let tcs = if has_trunc_tc {
            vec![mk_call("c1", "write_file", r#"{"path":"a.rs","content":"cut"#)]
        } else if fr == "tool_calls" {
            vec![mk_call("c1", "read_file", r#"{"path":"a.rs"}"#)]
        } else {
            Vec::new()
        };
        let ct = match rng.gen_range(0, 4) {
            0 => limit as u64,
            1 => (limit as u64 * 9) / 10,
            2 => (limit as u64 * 75) / 100,
            _ => rng.gen_range(1, limit.min(2000)) as u64,
        };
        let rt = rng.gen_bool().then_some(ct.saturating_sub(10));
        let r = CompletionResult {
            content: content.clone(),
            tool_calls: tcs,
            reasoning_content: rt.map(|_| "thought".into()),
            finish_reason: fr.into(),
            usage: Some(Usage { prompt_tokens: 100, completion_tokens: ct, output_tokens: ct, reasoning_tokens: rt, ..Default::default() }),
            ..Default::default()
        };

        let want_hit = fr == "length" || ct == limit as u64 || has_trunc_tc;
        assert_eq!(r.hit_output_cap(limit), want_hit, "trial {trial}: hit_output_cap mismatch");

        let rd = rng.gen_range(0, 3);
        let mut stops = Vec::new();
        let mut cs = CutState::default();
        let (_, capped, _, _, _, _) = classify_cut(&ep, &r, &content, limit, rd, &mut stops, &mut cs);

        // Substantial finished prose (fr == "stop", trim >= 128 or (non-empty && rd > 0), ct < limit, no trunc tc)
        // must NEVER be false-cut!
        let substantial_finished = fr == "stop" && !has_trunc_tc && ct < limit as u64 && (content_len >= 128 || (content_len > 0 && rd > 0));
        if substantial_finished {
            assert!(!capped, "trial {trial}: substantial finished prose false-cut! len={content_len} ct={ct}/{limit} rd={rd}");
        }
        if fr == "refusal" {
            assert!(!capped, "trial {trial}: refusal must never be classified as capped");
        }
        if reports_cuts && fr == "stop" && !has_trunc_tc && content_len > 0 {
            assert!(!capped, "trial {trial}: reports_cuts endpoint completed answer must not be cut");
        }
    }

    // Part B: 300 random error sequences through `recover_request_error`.
    let dir = TempDir::new("recover");
    let (core, _rx) = Core::new(dir.join("data")).unwrap();
    let sid = sessions::create(&core, dir.path().display().to_string()).unwrap().id;

    let mk_img = || Image { mime: "image/png".into(), data: "AAAA".repeat(16), width: 10, height: 10, label: Some("a.png".into()) };

    for trial in 0..300usize {
        let mut ep = mk_endpoint("gpt-6-luna", 200_000, 160_000, Some(ReasoningEffort::High), None);
        ep.max_tokens = 32_768;
        ep.reply_ceiling = 65_536;
        ep.reply_room = 65_536;
        let mut client = ChatClient::from_endpoint(&ep);
        let origin = client.origin();
        let mut cs = CutState::default();
        let mut rs = RetryState::default();

        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("look"),
            ChatMessage::assistant(None, Some(vec![mk_call("c0", "read_file", "{}")])),
            {
                let mut t = ChatMessage::tool("c0", "old img");
                t.images = Some(vec![mk_img()]);
                t
            },
            ChatMessage::assistant(None, Some(vec![mk_call("c1", "read_file", "{}")])),
            {
                let mut t = ChatMessage::tool("c1", "new img");
                t.images = Some(vec![mk_img()]);
                t
            },
        ];

        // Sequence 1 (every even trial): 400 image refusal -> retry -> on_ok => reserve_only MUST remain false!
        if trial % 2 == 0 {
            let lim = ep.reply_reserve;
            let err400 = "backend returned 400 Bad Request: image format not supported".to_string();
            let out = recover_request_error(
                (&core, &sid, &mut msgs, &mut ep, &mut client, &mut cs, &mut rs),
                err400,
                &origin,
                (false, true, false),
                [lim, 500, 500, 100, 180_000, 180_000],
            )
            .await;
            assert!(out.is_none(), "trial {trial}: 400 with latest image should drop image and retry");
            assert!(msgs[5].images.is_none() && rs.image_refusal.is_some() && rs.reserve_refusal.is_none());
            rs.on_ok(lim, ep.reply_reserve);
            assert!(!rs.reserve_only, "trial {trial}: 400 image refusal must NEVER latch reserve_only!");
        } else {
            // Sequence 2 (odd trials): random sequence of errors followed by 401/403 -> NEVER masked or retried!
            let steps = rng.gen_range(1, 5);
            for _ in 0..steps {
                let lim = ep.reply_limit(500);
                let kind = rng.gen_range(0, 4);
                let err_s = match kind {
                    0 => "backend returned 400 Bad Request: invalid image payload",
                    1 => "backend returned 400 Bad Request: max_tokens too large",
                    2 => "backend returned 413 Payload Too Large: request body too big",
                    _ => "backend returned 422 Unprocessable Entity: bad param",
                };
                let _ = recover_request_error(
                    (&core, &sid, &mut msgs, &mut ep, &mut client, &mut cs, &mut rs),
                    err_s.into(),
                    &origin,
                    (false, true, false),
                    [lim, 500, 500, 100, 180_000, 180_000],
                )
                .await;
            }
            // Re-attach an image to verify 401/403 NEVER drops images or gets masked by prior 400 refusal!
            msgs[5].images = Some(vec![mk_img()]);
            let auth_code = if rng.gen_bool() { "401 Unauthorized" } else { "403 Forbidden" };
            let auth_msg = format!("backend returned {auth_code}: invalid api key");
            let auth_lim = ep.reply_limit(500);
            let out = recover_request_error(
                (&core, &sid, &mut msgs, &mut ep, &mut client, &mut cs, &mut rs),
                auth_msg.clone(),
                &origin,
                (false, true, false),
                [auth_lim, 500, 500, 100, 180_000, 180_000],
            )
            .await;
            let surfaced = out.expect("401/403 must never retry");
            assert!(surfaced.contains(auth_code), "trial {trial}: 401/403 was masked as {surfaced:?}");
            assert!(msgs[5].images.is_some(), "trial {trial}: 401/403 must never drop images");
        }
    }

    // Part C: 200 random RequestSpend charge/cap/admit invariants.
    for _ in 0..200 {
        let total_lim = rng.gen_bool().then(|| rng.gen_range(1, 50_000));
        let out_cap = rng.gen_bool().then(|| rng.gen_range(1, 20_000));
        let out_atomic = out_cap.map(|c| (c, Arc::new(AtomicUsize::new(0))));
        let settings = Settings {
            max_agent_tokens: total_lim,
            max_agent_output_tokens: out_atomic.clone(),
            ..Default::default()
        };
        let mut spend = RequestSpend::for_settings(&settings);
        let mut expected_total = 0usize;
        let mut expected_out = 0usize;

        for _ in 0..rng.gen_range(1, 10) {
            let est = rng.gen_range(0, 10_000);
            let want_admit_out = out_cap.is_none_or(|c| expected_out < c);
            assert_eq!(spend.admits_output(), want_admit_out);
            let want_admit = total_lim.is_none_or(|c| expected_total.saturating_add(est) <= c) && want_admit_out;
            assert_eq!(spend.admits(est), want_admit);

            let req_lim = rng.gen_range(1, 30_000);
            let capped = spend.cap_reply(req_lim);
            assert!(capped >= 1 && capped <= req_lim);
            if let Some(c) = out_cap {
                assert_eq!(capped, req_lim.min(c.saturating_sub(expected_out).max(1)));
            }

            if rng.gen_bool() {
                let pt = rng.gen_range(0, 5_000) as u64;
                let ot = rng.gen_range(0, 3_000) as u64;
                spend.charge(
                    &core,
                    &sid,
                    Usage { prompt_tokens: pt, completion_tokens: ot, output_tokens: ot, ..Default::default() },
                );
                expected_total = expected_total.saturating_add((pt + ot) as usize);
                expected_out = expected_out.saturating_add(ot as usize);
            } else {
                let txt = "a".repeat(rng.gen_range(0, 400));
                let r = CompletionResult { content: txt.clone(), finish_reason: "stop".into(), ..Default::default() };
                spend.record(&core, &sid, est, &r);
                let out_est = crate::types::estimate_tokens(txt.len());
                expected_total = expected_total.saturating_add(est.saturating_add(out_est));
                expected_out = expected_out.saturating_add(out_est);
            }
            assert_eq!(spend_tokens(&spend), expected_total);
            if let Some((_, ref a)) = out_atomic {
                assert_eq!(a.load(Ordering::Relaxed), expected_out);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T1-11: EpochController, Small-Window Clamp, Regime Pruner, tier2_tail_start & Failed-Notes Preservation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_11_epoch_controller_small_window_pruner_tail_and_failed_notes() {
    let mut rng = Rng::new(0x7111_0011);
    let est = &ChatMessage::estimated_tokens;
    let settings = Settings::default();

    // Build reusable transcripts at several active token sizes (~30k, ~130k, ~250k).
    let build_ms = |n_ex: usize, body_bytes: usize| {
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        for i in 0..n_ex {
            ms.extend(tool_exchange(&format!("x{i}"), "bash", r#"{"command":"cargo test"}"#, &"a".repeat(body_bytes)));
        }
        ms
    };
    let ms_small = build_ms(16, 4_000);   // ~16k tok
    let ms_mid = build_ms(34, 15_500);    // ~132k tok (between 120k floor and 175k anti-rot)
    let ms_cliff = build_ms(32, 31_000);  // ~248k tok (near 272k cliff!)

    // Part A: 500 random (context_tokens 512..1M, compaction_tokens 0..ctx, cache_ratio 1..25, epoch_turns, verified_clean, tariff_cliff).
    for trial in 0..500usize {
        let ctx = match rng.gen_range(0, 5) {
            0 => rng.gen_range(512, 32_768),
            1 => rng.gen_range(32_768, 128_000),
            2 => rng.gen_range(128_000, 260_000),
            _ => rng.gen_range(260_000, 1_048_577),
        };
        let comp_tok = rng.gen_range(0, ctx + 1);
        let ratio = 1.0 + rng.gen_f64() * 24.0; // 1.0..25.0
        let has_cliff = rng.gen_bool();
        let model = if has_cliff && rng.gen_bool() { "gpt-6-luna" } else { "deepseek-v4" };
        let long_above = if has_cliff && model != "gpt-6-luna" { Some(272_000) } else { None };
        let prices = Prices {
            input: ratio,
            cached_input: 1.0,
            output: ratio * 3.0,
            cache_write: None,
            long_above,
            long_multiplier: long_above.map(|_| 2.0),
        };
        let ep = mk_endpoint(model, ctx, comp_tok, Some(ReasoningEffort::High), Some(prices));
        let ep_turns = rng.gen_range(0, 120) as u32;
        let verified_clean = rng.gen_bool();

        let ms = match rng.gen_range(0, 3) {
            0 => &ms_small,
            1 => &ms_mid,
            _ => &ms_cliff,
        };
        let budget = ctx.saturating_sub(1024).max(512);

        // Zero-panic guarantee across EOQ, turn_ceiling, compaction_trigger, metrics, and plan!
        let _ = eoq_threshold(ratio, 20_000.0, 2_000.0, 10_000.0, budget, ep.tariff_cliff_tokens());
        let _ = turn_ceiling(comp_tok, ctx, rng.gen_range(0, 6) as u32, rng.gen_bool());
        let _ = compaction_trigger(budget, 500, comp_tok, 20_000, None, ms, est);

        let mut ctrl = EpochController::default();
        ctrl.turns_since_fold = ep_turns;
        ctrl.turns_since_prune = ep_turns;
        ctrl.folds = rng.gen_range(0, 4) as u32;
        ctrl.prunes = u32::from(rng.gen_bool());
        ctrl.verified_clean = verified_clean;
        let (t1, tail, act, _, c) = ctrl.metrics(&ep, (budget, true, EPOCH_KEEP_MIN_TOKENS), ms, 1.0, est);
        assert!(t1 <= tail && tail <= ms.len());
        if let Some(cl) = ep.tariff_cliff_tokens() {
            assert!(c <= cl - 24_000 && c < cl - 16_384, "trial {trial}: cliff c={c} must stay < {cl}-16384");
        }

        let plan = ctrl.plan(&ep, &settings, budget, 500, 1.0, None, true, false, ms, est);
        let near_cliff = ep.tariff_cliff_tokens().is_some_and(|cl| act >= cl.saturating_sub(28_000));
        if verified_clean && !plan.fold && act < OBS_PRUNE_ANTI_ROT_ACT_TEST && !near_cliff {
            assert!(
                !plan_has_prune(&plan),
                "trial {trial}: verified_clean must suppress prune below cliff & anti-rot (act={act}, ctx={ctx})"
            );
        }
    }

    // Explicit tariff cliff trigger check: gpt-6-luna near 272k wakes pruner at cooldown=10 even with verified_clean=true!
    let luna = mk_endpoint("gpt-6-luna", 1_000_000, 800_000, Some(ReasoningEffort::High), None);
    let mut ctrl_cd = EpochController::default();
    ctrl_cd.turns_since_fold = 40;
    ctrl_cd.prunes = 1;
    ctrl_cd.turns_since_prune = OBS_PRUNE_CLIFF_COOLDOWN_TURNS - 1;
    ctrl_cd.verified_clean = true;
    assert!(!plan_has_prune(&ctrl_cd.plan(&luna, &settings, 980_000, 500, 1.0, None, true, false, &ms_cliff, est)));
    ctrl_cd.turns_since_prune = OBS_PRUNE_CLIFF_COOLDOWN_TURNS;
    assert!(plan_has_prune(&ctrl_cd.plan(&luna, &settings, 980_000, 500, 1.0, None, true, false, &ms_cliff, est)));

    // Part B: 200 random transcripts for `tier2_tail_start` (never lands on role=="tool", satisfies visible floor).
    for trial in 0..200usize {
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
        if rng.gen_bool() {
            ms.push(ChatMessage::note(format!("{MILESTONE_PREFIX}1 | folded 4 msgs (~10000 tok)]\nsummary")));
        }
        let n_turns = rng.gen_range(2, 26);
        for t in 0..n_turns {
            if rng.gen_range(0, 5) == 0 {
                ms.push(ChatMessage::user(format!("followup {t}")));
            }
            let n_tools = rng.gen_range(0, 4);
            let calls: Vec<ToolCall> = (0..n_tools).map(|j| mk_call(&format!("c_{t}_{j}"), "bash", "{}")).collect();
            let mut a = ChatMessage::assistant(
                Some("a".repeat(rng.gen_range(20, 1_500))),
                (!calls.is_empty()).then_some(calls),
            );
            if rng.gen_bool() {
                a.reasoning_content = Some("r".repeat(rng.gen_range(200, 12_000)));
            }
            ms.push(a);
            for j in 0..n_tools {
                ms.push(ChatMessage::tool(format!("c_{t}_{j}"), "o".repeat(rng.gen_range(50, 4_000))));
            }
        }
        let t1 = tier1_end(&ms, pinned_head(&ms).min(ms.len()));
        let k = rng.gen_range(1, 10);
        let m = rng.gen_range(2_000, 30_000);
        let f = 0.75 + rng.gen_f64() * 1.5;
        let at = tier2_tail_start(&ms, t1, k, m, f, est);
        assert!(t1 <= at && at <= ms.len(), "trial {trial}: bounds violated");
        if at > t1 && at < ms.len() {
            assert_ne!(ms[at].role, "tool", "trial {trial}: tier2_tail_start landed on tool message at {at}");
            assert_eq!(ms[at].role, "assistant", "trial {trial}: tier2_tail_start must land on assistant");
        }
        // Check visible floor & total floor invariant against the prior assistant index!
        let act = to_real(ms[t1..].iter().map(est).sum(), f);
        let cap = tail_cap_tokens_for_test(act, m);
        let vis_floor = (m / 2).min(cap);
        let vis_of = |xs: &[ChatMessage]| xs.iter().map(|x| x.estimated_tokens_with_replay(false, false)).sum::<usize>();
        let tail_vis = to_real(vis_of(&ms[at..]), f);
        if tail_vis < vis_floor {
            // Only allowed if there is NO earlier assistant > t1 whose inclusion stays <= cap!
            if let Some(prev_a) = (t1 + 1..at).rev().find(|&i| ms[i].role == "assistant") {
                let with_prev = to_real(ms[prev_a..].iter().map(est).sum(), f);
                assert!(
                    with_prev > cap,
                    "trial {trial}: stopped short of vis_floor ({tail_vis} < {vis_floor}) even though prev_a={prev_a} fits cap ({with_prev} <= {cap})"
                );
            }
        }
    }

    // Part C: Failed-notes preservation on fold #2 keeps Milestone 1 intact alongside fallback Milestone 2.
    let dir = TempDir::new("failed-notes");
    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let (core, _rx) = Core::new(dir.join("data")).unwrap();
    let sid = sessions::create(&core, proj.display().to_string()).unwrap().id;
    let (url, _, _, srv) = spawn_raw_server(vec![http_status(400, "", r#"{"error":{"message":"notes refused"}}"#)]).await;
    let client = ChatClient::new(url, None, "fixture".into(), None, 512);
    let hooks = Hooks::default();
    let cancel = Arc::new(CancelToken::default());
    let mut f2_msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("task"),
        ChatMessage::note(format!("{MILESTONE_PREFIX}1 | folded 8 msgs (~40000 tok)]\nSummary:\nKEEP_THIS_M1_FACT\nArchive: a.jsonl")),
    ];
    for i in 0..14 {
        f2_msgs.extend(tool_exchange(&format!("f{i}"), "bash", r#"{"command":"cargo test"}"#, &"z".repeat(12_000)));
    }
    assert!(sessions::save_messages(&core, &sid, &f2_msgs, &mut 0, true));
    let ctx = CompactionCtx {
        core: &core,
        session_id: &sid,
        project_root: &proj,
        client: &client,
        estimate: est,
        hooks: &hooks,
        cancelled: &cancel,
        schemas: "[]",
        factor: 1.0,
        keep: 0,
        waited: false,
    };
    let mut sp = RequestSpend::new(None);
    let dropped = fold_core(&ctx, &mut f2_msgs, 20, 2, "", Some(&mut sp), None).await.unwrap();
    srv.await.unwrap();
    assert!(dropped > 0);
    assert!(f2_msgs[2].content.as_deref().unwrap().contains("KEEP_THIS_M1_FACT"), "Milestone 1 lost on failed notes!");
    assert!(is_milestone_message(&f2_msgs[3]), "Fallback Milestone 2 must append beside Milestone 1");
}

// ---------------------------------------------------------------------------
// T1-12: Apex v14a L1 Stale Observation Pruner (plan_stale_observations / apply_stale_observations)
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_12_stale_observation_pruner() {
    let mut rng = Rng::new(0x7112_0012);
    let est = &ChatMessage::estimated_tokens;
    let dir = TempDir::new("obs-prune");
    let proj = dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    let files = ["a.rs", "b.rs", "c.rs", "d.rs"];
    for f in files {
        let body: String = (1..=120).map(|l| format!("fn f_{l}() {{ let v = {}; }}\n", "x".repeat(40))).collect();
        std::fs::write(proj.join(f), &body).unwrap();
    }
    let cancel = Arc::new(CancelToken::default());
    let caps = crate::tools::OutputCaps::default();
    let full_reads: HashMap<&str, String> = files
        .iter()
        .map(|&f| {
            let out = crate::tools::read_file_for_test(&proj, &json!({"path": f}), caps, &cancel);
            (f, out.output)
        })
        .collect();

    let glm = mk_endpoint(
        "zai-org/GLM-5.3",
        200_000,
        160_000,
        Some(ReasoningEffort::High),
        Some(Prices { input: 1.0, cached_input: 0.2, output: 3.0, cache_write: None, long_above: None, long_multiplier: None }),
    );
    let families = [
        ("cargo", "cargo test --lib"),
        ("cargo", "cd sub && cargo test --lib"),
        ("pytest", "pytest -q"),
        ("npm", "npm test"),
        ("echo", "echo ok"),
    ];

    for trial in 0..250usize {
        let mut rc = crate::tools::ReadCache::with_caps(&proj, caps);
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];

        // Track ground-truth metadata for every generated exchange
        #[derive(Clone)]
        enum Kind {
            Bash { fams: Vec<&'static str>, array_form: bool, failing: bool },
            Grep { err: bool },
            Read { file: &'static str, unchanged_stub: bool },
            Edit { file: &'static str },
        }
        let mut records: Vec<(String, usize, Kind)> = Vec::new(); // (call_id, asst_idx, Kind)

        let n_old = rng.gen_range(12, 24);
        for i in 0..n_old {
            let cid = format!("o_{trial}_{i}");
            let asst_idx = ms.len();
            match rng.gen_range(0, 6) {
                0..=1 => {
                    // String or array-form bash, failing or passing across families
                    let array_form = rng.gen_bool();
                    let failing = rng.gen_bool();
                    let n_cmds = if array_form { rng.gen_range(1, 3) } else { 1 };
                    let mut cmds = Vec::new();
                    let mut fams = Vec::new();
                    for _ in 0..n_cmds {
                        let (fam, cmd) = *rng.choose(&families);
                        cmds.push(cmd);
                        fams.push(fam);
                    }
                    let args = if array_form {
                        json!({"commands": cmds}).to_string()
                    } else {
                        json!({"command": cmds[0]}).to_string()
                    };
                    let body = if failing {
                        format!("exit code 1\nFAIL {}\n", "e".repeat(rng.gen_range(4_000, 12_000)))
                    } else {
                        format!("ok\n{}\n", "p".repeat(rng.gen_range(4_000, 12_000)))
                    };
                    ms.extend(tool_exchange(&cid, "bash", &args, &body));
                    records.push((cid, asst_idx, Kind::Bash { fams, array_form, failing }));
                }
                2 => {
                    // Grep with distinct flags (ignore_case, fixed, files_only, context, path)
                    let err = rng.gen_range(0, 4) == 0;
                    let args = json!({
                        "pattern": *rng.choose(&["fn", "struct", "let", "impl"]),
                        "path": *rng.choose(&files),
                        "ignore_case": rng.gen_bool(),
                        "fixed": rng.gen_bool(),
                        "files_only": rng.gen_bool(),
                        "context": rng.gen_range(0, 4),
                    })
                    .to_string();
                    let body = if err {
                        format!("Error: grep regex error {}", "x".repeat(4_000))
                    } else {
                        format!("a.rs:1: match {}\n", "g".repeat(rng.gen_range(4_000, 12_000)))
                    };
                    ms.extend(tool_exchange(&cid, "grep", &args, &body));
                    records.push((cid, asst_idx, Kind::Grep { err }));
                }
                3..=4 => {
                    // read_file (full read or [unchanged:] stub)
                    let f = *rng.choose(&files);
                    let args = json!({"path": f});
                    let already_read = records.iter().any(|(_, _, k)| matches!(k, Kind::Read { file, unchanged_stub: false } if *file == f));
                    let make_stub = already_read && rng.gen_bool();
                    if make_stub {
                        let body = format!("[unchanged: {f} (lines 1-120) is already in context above]");
                        ms.extend(tool_exchange(&cid, "read_file", &args.to_string(), &body));
                        records.push((cid, asst_idx, Kind::Read { file: f, unchanged_stub: true }));
                    } else {
                        let mut out = crate::tools::read_file_for_test(&proj, &args, caps, &cancel);
                        rc.observe("read_file", &args, &mut out, false);
                        ms.extend(tool_exchange(&cid, "read_file", &args.to_string(), &full_reads[f]));
                        records.push((cid, asst_idx, Kind::Read { file: f, unchanged_stub: false }));
                    }
                }
                _ => {
                    // edit_file superseding an earlier read
                    let f = *rng.choose(&files);
                    let args = json!({"path": f, "old_string": "a", "new_string": "b"}).to_string();
                    ms.extend(tool_exchange(&cid, "edit_file", &args, &format!("edited {f}\n{}", "+d\n".repeat(700))));
                    records.push((cid, asst_idx, Kind::Edit { file: f }));
                }
            }
        }

        // Protected tail (14 exchanges, mixing reads + distinct-flag greps)
        for i in 0..OBS_PRUNE_KEEP_TURNS {
            let cid = format!("tail_{trial}_{i}");
            let asst_idx = ms.len();
            if i % 3 == 0 {
                let args = json!({"pattern": "fn", "files_only": i % 2 == 0, "context": i % 4}).to_string();
                ms.extend(tool_exchange(&cid, "grep", &args, &"t".repeat(10_000)));
                records.push((cid, asst_idx, Kind::Grep { err: false }));
            } else {
                let f = files[i % files.len()];
                ms.extend(tool_exchange(&cid, "read_file", &json!({"path": f}).to_string(), &full_reads[f]));
                records.push((cid, asst_idx, Kind::Read { file: f, unchanged_stub: false }));
            }
        }

        let tail = tier2_tail_start(&ms, 2, OBS_PRUNE_KEEP_TURNS, OBS_PRUNE_KEEP_MIN_TOKENS, 1.0, est);
        let pre_ms = ms.clone();

        if let Some((picks, _)) = plan_stale_for_test(&proj, &glm, &ms, (2, tail), (40, true), 1.0, est) {
            let picked_set: HashSet<usize> = picks.iter().map(|p| p.0).collect();
            // No message inside protected tail may ever be picked!
            assert!(picks.iter().all(|p| p.0 < tail), "trial {trial}: pruned inside protected tail");

            let (_, any_rd) = apply_stale_for_test(&proj, &mut ms, 2, picks, &mut rc);

            // Compute ground-truth last passing bash per family across the ENTIRE tier2 transcript!
            let mut last_ok_fam: HashMap<&str, usize> = HashMap::new();
            for (_, aidx, kind) in &records {
                if let Kind::Bash { fams, failing: false, .. } = kind {
                    for &f in fams {
                        last_ok_fam.entry(f).and_modify(|e| *e = (*e).max(*aidx)).or_insert(*aidx);
                    }
                }
            }
            // Compute ground-truth last touch per file across read_file(full) and edit_file!
            let mut last_file_touch: HashMap<&str, usize> = HashMap::new();
            for (_, aidx, kind) in &records {
                match kind {
                    Kind::Edit { file } | Kind::Read { file, unchanged_stub: false } => {
                        last_file_touch.entry(file).and_modify(|e| *e = (*e).max(*aidx)).or_insert(*aidx);
                    }
                    _ => {}
                }
            }

            let mut pruned_read_files: HashSet<&str> = HashSet::new();
            for (cid, aidx, kind) in &records {
                let tm_idx = aidx + 1;
                let tm = &ms[tm_idx];
                assert_eq!(tm.tool_call_id.as_deref(), Some(cid.as_str()));
                let was_pruned = picked_set.contains(&tm_idx);
                match kind {
                    Kind::Bash { fams, array_form, failing } => {
                        let resolved = !failing || fams.iter().all(|f| last_ok_fam.get(f).is_some_and(|&ok| ok > *aidx));
                        if !resolved {
                            assert!(!was_pruned && !is_obs_prune_stub(tm), "trial {trial}: unresolved failing bash {cid} was pruned!");
                        }
                        if was_pruned {
                            let body = tm.content.as_deref().unwrap();
                            assert!(is_obs_prune_stub(tm));
                            if *array_form {
                                assert!(!body.contains("`?`"), "trial {trial}: commands[] bash stub showed `?`: {body}");
                            }
                        }
                    }
                    Kind::Grep { err } => {
                        if *err || tm_idx >= tail {
                            assert!(!was_pruned && !is_obs_prune_stub(tm), "trial {trial}: error or tail grep {cid} pruned!");
                        }
                    }
                    Kind::Read { file, unchanged_stub } => {
                        if *unchanged_stub {
                            assert!(!was_pruned, "trial {trial}: [unchanged:] stub should not be picked as stale obs");
                        } else if was_pruned {
                            // Must have been superseded by a strictly later real read/edit (never solely by grep!).
                            assert!(
                                last_file_touch.get(file).is_some_and(|&l| l > *aidx),
                                "trial {trial}: read_file {file} pruned without superseding touch (grep collision?)"
                            );
                            pruned_read_files.insert(*file);
                        }
                    }
                    Kind::Edit { .. } => {}
                }
            }

            // Forward check: ZERO dangling `[unchanged: <file>` stubs anywhere in ms[2..]!
            let mut seen_fresh_full: HashSet<&str> = HashSet::new();
            for (cid, aidx, kind) in &records {
                let body = ms[aidx + 1].content.as_deref().unwrap_or("");
                if let Kind::Read { file, unchanged_stub } = kind {
                    if *unchanged_stub {
                        if body.contains("[unchanged:") {
                            assert!(
                                seen_fresh_full.contains(file),
                                "trial {trial}: dangling [unchanged: {file} at {cid} after pruning!"
                            );
                        } else {
                            assert_eq!(body, ARCHIVED_READ_STUB_TEST);
                        }
                    } else if !is_obs_prune_stub(&ms[aidx + 1]) && body != ARCHIVED_READ_STUB_TEST {
                        seen_fresh_full.insert(*file);
                    }
                }
            }

            // If any read was pruned, ReadCache must invalidate any pruned file NOT freshly read in full later!
            if any_rd {
                for f in &pruned_read_files {
                    if !seen_fresh_full.contains(f) {
                        assert!(
                            rc.lookup("read_file", &json!({"path": f})).is_none(),
                            "trial {trial}: ReadCache kept pruned read {f}!"
                        );
                    }
                }
            }
            // Verify min token floor: every pruned message originally had >= OBS_PRUNE_MIN_MSG_TOKENS.
            for &pi in &picked_set {
                assert!(est(&pre_ms[pi]) >= OBS_PRUNE_MIN_MSG_TOKENS);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T1-13: Sliding Session Image Byte & Count Cap (MAX_SESSION_IMAGES=16) & Filename Interleaving
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prop_t1_13_sliding_session_image_cap_and_filename_interleaving() {
    let mut rng = Rng::new(0x7113_0013);
    let dir = TempDir::new("img-cap");
    let (core, _rx) = Core::new(dir.join("data")).unwrap();
    let sid = sessions::create(&core, dir.path().display().to_string()).unwrap().id;
    core.sessions.lock().await.insert(sid.clone(), SessionData::default());

    // Part A: 300 random transcripts with 0..=25 turns x 0..=4 images x random sizes & caps.
    for trial in 0..300usize {
        // Reset learned session byte limit between trials
        core.sessions.lock().await.get_mut(&sid).unwrap().image_bytes = None;
        let n_turns = rng.gen_range(0, 26);
        let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("inspect")];
        let mut img_id = 0usize;

        for t in 0..n_turns {
            let n_tools = rng.gen_range(1, 3);
            let calls: Vec<ToolCall> = (0..n_tools).map(|j| mk_call(&format!("t{t}_{j}"), "read_file", "{}")).collect();
            ms.push(ChatMessage::assistant(None, Some(calls)));
            for j in 0..n_tools {
                let mut tm = ChatMessage::tool(format!("t{t}_{j}"), format!("file_{t}_{j}.png"));
                let k = rng.gen_range(0, 5);
                if k > 0 {
                    let imgs: Vec<Image> = (0..k)
                        .map(|_| {
                            img_id += 1;
                            let sz = rng.gen_range(8, 1200) & !3; // valid base64 multiple of 4
                            Image {
                                mime: "image/png".into(),
                                data: "A".repeat(sz.max(4)),
                                width: 32,
                                height: 32,
                                label: Some(format!("img_{img_id}.png")),
                            }
                        })
                        .collect();
                    tm.images = Some(imgs);
                }
                ms.push(tm);
            }
        }

        let cap = if rng.gen_bool() { Some(rng.gen_range(400, 8_000)) } else { None };
        let eff_cap = cap.unwrap_or(crate::compaction::IMAGE_BYTES);
        let at = after_last_assistant_for_test(&ms);
        let orig_newest: Vec<Option<Vec<Image>>> = ms[at..].iter().map(|m| m.images.clone()).collect();
        let orig_old_counts: Vec<usize> = ms[..at].iter().map(|m| m.images.as_ref().map_or(0, Vec::len)).collect();
        let orig_cnt: usize = ms.iter().filter_map(|m| m.images.as_ref().map(Vec::len)).sum();
        let orig_bytes = image_bytes(&ms);

        bound_session_images(&core, &sid, &mut ms, cap).await;

        // 1. Newest turn ALWAYS preserved verbatim!
        let after_newest: Vec<Option<Vec<Image>>> = ms[at..].iter().map(|m| m.images.clone()).collect();
        assert_eq!(after_newest, orig_newest, "trial {trial}: newest turn images must never be evicted");

        // 2. If initially within both count & byte caps, ZERO eviction occurs.
        let after_cnt: usize = ms.iter().filter_map(|m| m.images.as_ref().map(Vec::len)).sum();
        let after_bytes = image_bytes(&ms);
        if orig_cnt <= MAX_SESSION_IMAGES_TEST && orig_bytes <= eff_cap {
            assert_eq!((after_cnt, after_bytes), (orig_cnt, orig_bytes), "trial {trial}: unexpected eviction under caps");
            continue;
        }

        // 3. Count cap & byte cap respected: any remaining excess can ONLY come from newest turn (older must be empty).
        let older_remaining: usize = ms[..at].iter().filter_map(|m| m.images.as_ref().map(Vec::len)).sum();
        if after_cnt > MAX_SESSION_IMAGES_TEST {
            assert_eq!(older_remaining, 0, "trial {trial}: count={after_cnt} > {MAX_SESSION_IMAGES_TEST} with {older_remaining} older images left");
        }
        if orig_cnt > MAX_SESSION_IMAGES_TEST && older_remaining > 0 {
            assert!(
                after_cnt <= MAX_SESSION_IMAGES_KEEP_TEST,
                "trial {trial}: count eviction batch must drop to <= {MAX_SESSION_IMAGES_KEEP_TEST} when older images remain, got {after_cnt}"
            );
        }
        if after_bytes > eff_cap {
            assert_eq!(older_remaining, 0, "trial {trial}: bytes={after_bytes} > {eff_cap} with {older_remaining} older images left");
        }

        // 4. Oldest-first monotonicity across ms[..at] + evicted messages carry text replacement lines!
        let mut saw_kept = false;
        for (idx, m) in ms[..at].iter().enumerate() {
            if orig_old_counts[idx] == 0 {
                continue;
            }
            let kept = m.images.is_some();
            if kept {
                saw_kept = true;
            } else {
                assert!(!saw_kept, "trial {trial}: evicted newer message at {idx} while keeping an older image!");
                let body = m.content.as_deref().unwrap_or("");
                assert_eq!(
                    body.matches(" not shown: ").count(),
                    orig_old_counts[idx],
                    "trial {trial}: missing replacement lines at {idx}"
                );
            }
        }
    }

    // Part B: 100 random multi-image tool runs verifying exact filename interleaving across all 3 wire APIs.
    for trial in 0..100usize {
        let n_imgs = rng.gen_range(1, 5);
        let mut imgs = Vec::new();
        let mut labels = Vec::new();
        for k in 0..n_imgs {
            let lbl = format!("screen_{trial}_{k}.png");
            labels.push(lbl.clone());
            imgs.push(Image { mime: "image/png".into(), data: format!("AAAA{k:04}"), width: 10, height: 10, label: Some(lbl) });
        }
        let mut tm = ChatMessage::tool("c1", "images returned");
        tm.images = Some(imgs);
        let hist = [ChatMessage::user("go"), ChatMessage::assistant(None, Some(vec![mk_call("c1", "read_file", "{}")])), tm];

        // Chat Completions: user message after tool run with exact "Image {i+1}: {label}" interleaved before each image_url
        let mut cc = ChatClient::new("https://api.example.invalid/v1".into(), None, "m".into(), None, 64);
        cc.images = true;
        let chat_v: Value = serde_json::from_slice(&serialize_chat_for_test(&cc, &hist, 64, "[]").unwrap()).unwrap();
        let img_msg = chat_v["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(img_msg["role"], "user");
        let parts = img_msg["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1 + 2 * n_imgs);
        for (i, lbl) in labels.iter().enumerate() {
            assert_eq!(parts[1 + 2 * i]["text"], format!("Image {}: {lbl}", i + 1));
            assert_eq!(parts[2 + 2 * i]["type"], "image_url");
            assert!(parts[2 + 2 * i]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        }

        // Responses & Anthropic: >=2 images interleave "Image {i+1}: {lbl}" before each image; 1 image omits redundant header
        for wire in [WireApi::Responses, WireApi::Anthropic] {
            set_wire_api(&mut cc, wire);
            let body: Value = match wire {
                WireApi::Responses => serde_json::from_slice(&resp_serialize_for_test(&cc, &hist, 64, "[]").unwrap()).unwrap(),
                WireApi::Anthropic => serde_json::from_slice(&serialize_with_prefix_for_test(&cc, &hist, 64, "[]").unwrap().0).unwrap(),
                WireApi::ChatCompletions => unreachable!(),
            };
            let arr = match wire {
                WireApi::Responses => body["input"].as_array().unwrap().last().unwrap()["output"].as_array().unwrap(),
                WireApi::Anthropic => body["messages"].as_array().unwrap().last().unwrap()["content"][0]["content"].as_array().unwrap(),
                WireApi::ChatCompletions => unreachable!(),
            };
            if n_imgs == 1 {
                assert_eq!(arr.len(), 2, "{wire:?} 1-image layout");
            } else {
                assert_eq!(arr.len(), 1 + 2 * n_imgs, "{wire:?} multi-image layout");
                for (i, lbl) in labels.iter().enumerate() {
                    assert_eq!(arr[1 + 2 * i]["text"], format!("Image {}: {lbl}", i + 1));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T1-14: Apex v14a M6 inspect_manifests Symlink & 64 KiB UTF-8 Split + defuse_note_header + project_map
// ---------------------------------------------------------------------------

#[test]
fn prop_t1_14_inspect_manifests_symlink_utf8_defuse_and_project_map() {
    let mut rng = Rng::new(0x7114_0014);
    let reg = Registry::builtin_only();

    // Part A: Escaping vs internal symlink manifests (Unix).
    #[cfg(unix)]
    {
        let outside = TempDir::new("m6-outside");
        let cases = [
            ("Cargo.toml", "[package]\nname = \"leaked-cargo\"\n"),
            ("go.mod", "module github.com/leaked/mod\n"),
            ("pyproject.toml", "[project]\nname = \"leaked-py\"\n[tool.pytest.ini_options]\n"),
            ("setup.cfg", "[metadata]\nname = leaked-cfg\n[pytest]\n"),
            ("package.json", r#"{"name":"leaked-pkg","scripts":{"test":"vitest"}}"#),
            ("pnpm-workspace.yaml", "packages:\n  - 'leaked-ws/*'\n"),
            ("Makefile", "test:\n\t@echo leaked-make\n"),
        ];
        for (name, body) in cases {
            std::fs::write(outside.join(name), body).unwrap();
            let ws = TempDir::new("m6-ext");
            if name == "pnpm-workspace.yaml" {
                std::fs::write(ws.join("package.json"), r#"{"name":"safe-js","scripts":{"test":"vitest"}}"#).unwrap();
            }
            std::os::unix::fs::symlink(outside.join(name), ws.join(name)).unwrap();
            let prompt = system_prompt_for_test(ws.path(), &reg);
            assert!(!prompt.contains("leaked"), "external symlink {name} leaked into prompt");
            if name != "pnpm-workspace.yaml" {
                assert_eq!(inspect_manifests_for_test(ws.path(), false), (None, (None, None)), "external symlink {name} accepted");
            }
        }

        // Chained escape via symlinked subdir -> outside must also be rejected!
        let chain_ws = TempDir::new("m6-chain");
        std::os::unix::fs::symlink(outside.path(), chain_ws.join("sub")).unwrap();
        std::os::unix::fs::symlink(chain_ws.join("sub/Cargo.toml"), chain_ws.join("Cargo.toml")).unwrap();
        assert_eq!(inspect_manifests_for_test(chain_ws.path(), false), (None, (None, None)));

        // Internal symlink inside project_root IS allowed.
        let int_ws = TempDir::new("m6-int");
        std::fs::create_dir_all(int_ws.join("nested")).unwrap();
        std::fs::write(int_ws.join("nested/Cargo.toml"), "[package]\nname = \"safe-internal\"\n").unwrap();
        std::os::unix::fs::symlink(int_ws.join("nested/Cargo.toml"), int_ws.join("Cargo.toml")).unwrap();
        let (runner, (ws_name, run)) = inspect_manifests_for_test(int_ws.path(), false);
        assert_eq!((runner, ws_name.as_deref(), run), (Some("cargo test"), Some("safe-internal"), Some("cargo test <name>")));
    }

    // Part B: Exhaustive 2-, 3-, and 4-byte UTF-8 chars straddling byte 65,536 across manifest types.
    for ch in ['é', 'Ω', '—', '中', '🦀', '🧪'] {
        let ch_len = ch.len_utf8();
        for keep in 1..ch_len {
            // Cargo.toml
            let p_cargo = TempDir::new("utf8-cargo");
            let pfx = "[package]\nname = \"u8crate\"\n# ";
            let pad = 65_536 - pfx.len() - keep;
            std::fs::write(p_cargo.join("Cargo.toml"), format!("{pfx}{}{ch}tail\n", "a".repeat(pad))).unwrap();
            assert_eq!(
                inspect_manifests_for_test(p_cargo.path(), false),
                (Some("cargo test"), (Some("u8crate".into()), Some("cargo test <name>"))),
                "Cargo.toml failed for {ch:?} keep={keep}"
            );

            // go.mod
            let p_go = TempDir::new("utf8-go");
            let gpfx = "module github.com/acme/u8go\n// ";
            std::fs::write(p_go.join("go.mod"), format!("{gpfx}{}{ch}tail\n", "b".repeat(65_536 - gpfx.len() - keep))).unwrap();
            assert_eq!(
                inspect_manifests_for_test(p_go.path(), false),
                (Some("go test"), (Some("github.com/acme/u8go".into()), Some("go test ./<pkg> -run <Name>"))),
                "go.mod failed for {ch:?} keep={keep}"
            );

            // pyproject.toml
            let p_py = TempDir::new("utf8-py");
            let ppfx = "[project]\nname = \"u8py\"\n[tool.pytest.ini_options]\n# ";
            std::fs::write(p_py.join("pyproject.toml"), format!("{ppfx}{}{ch}tail\n", "d".repeat(65_536 - ppfx.len() - keep))).unwrap();
            assert_eq!(
                inspect_manifests_for_test(p_py.path(), false),
                (Some("pytest"), (Some("u8py".into()), Some("pytest -q <file>::<test>"))),
                "pyproject.toml failed for {ch:?} keep={keep}"
            );

            // Makefile
            let p_mk = TempDir::new("utf8-mk");
            let mpfx = "test:\n\t@true\n# ";
            std::fs::write(p_mk.join("Makefile"), format!("{mpfx}{}{ch}tail\n", "c".repeat(65_536 - mpfx.len() - keep))).unwrap();
            assert_eq!(
                inspect_manifests_for_test(p_mk.path(), false),
                (Some("make test"), (None, Some("make test"))),
                "Makefile failed for {ch:?} keep={keep}"
            );
        }
    }
    // Invalid UTF-8 byte in middle decodes cleanly as None without panic.
    let p_bad = TempDir::new("bad-utf8");
    std::fs::write(p_bad.join("go.mod"), b"module bad/\xff/mod\n").unwrap();
    assert_eq!(inspect_manifests_for_test(p_bad.path(), false), (Some("go test"), (None, None)));

    // Part C: 500 random strings for defuse_note_header.
    for trial in 0..500usize {
        let mut s = String::new();
        let copies = rng.gen_range(0, 5);
        for c in 0..copies {
            if c > 0 || rng.gen_bool() {
                s.push_str(&rng.gen_text(0, 12));
            }
            s.push_str(NOTE_HEADER);
        }
        s.push_str(&rng.gen_text(0, 16));

        let out = defuse_note_header(&s);
        assert!(!out.contains(NOTE_HEADER), "trial {trial}: NOTE_HEADER survived in {out:?}");
        assert!(!out.trim_start().starts_with(NOTE_HEADER), "trial {trial}: output starts with reserved tag");
        assert_eq!(defuse_note_header(&out).as_ref(), out.as_ref(), "trial {trial}: not idempotent");
        if !s.contains(NOTE_HEADER) {
            assert!(matches!(out, std::borrow::Cow::Borrowed(_)), "trial {trial}: unnecessary allocation");
        }
    }

    // Part D: project_map skips dir symlinks (external + self-cycle!) & honors .git/info/exclude.
    let outside_dir = TempDir::new("map-outside");
    std::fs::write(outside_dir.join("SECRET_OUTSIDE_FILE.txt"), "top secret").unwrap();

    for trial in 0..24usize {
        let repo = TempDir::new("map-repo");
        std::fs::create_dir_all(repo.join(".git/info")).unwrap();
        let excl_dir = format!("excl_dir_{trial}");
        let excl_file = format!("secret_{trial}.ign");
        std::fs::write(repo.join(".git/info/exclude"), format!("{excl_dir}/\n*.ign\n")).unwrap();

        std::fs::create_dir_all(repo.join(&excl_dir)).unwrap();
        std::fs::write(repo.join(&excl_dir).join("hidden.rs"), "x").unwrap();
        std::fs::write(repo.join(&excl_file), "x").unwrap();

        let kept_dir = format!("src_{trial}");
        let kept_file = format!("keep_{trial}.rs");
        std::fs::create_dir_all(repo.join(&kept_dir)).unwrap();
        std::fs::write(repo.join(&kept_dir).join(&kept_file), "fn main() {}\n").unwrap();

        #[cfg(unix)]
        {
            // External dir symlink AND self-looping cycle symlink must NEVER be traversed!
            std::os::unix::fs::symlink(outside_dir.path(), repo.join("ext_dir_link")).unwrap();
            std::os::unix::fs::symlink(repo.path(), repo.join("self_cycle_link")).unwrap();
        }

        let m_direct = project_map_for_test(repo.path()).expect("map must be non-empty");
        let m_scan = project_map_with_scan_for_test(repo.path()).expect("scan map must be non-empty");
        assert_eq!(m_direct, m_scan, "trial {trial}: RootScan map diverged from direct map");
        assert!(m_direct.contains(&kept_file), "trial {trial}: missing {kept_file} in {m_direct}");
        assert!(!m_direct.contains("SECRET_OUTSIDE_FILE"), "trial {trial}: followed external dir symlink! {m_direct}");
        assert!(!m_direct.contains("ext_dir_link/"), "trial {trial}: treated dir symlink as directory! {m_direct}");
        assert!(!m_direct.contains("self_cycle_link/"), "trial {trial}: treated cycle symlink as directory! {m_direct}");
        assert!(!m_direct.contains(&excl_dir) && !m_direct.contains("hidden.rs"), "trial {trial}: ignored .git/info/exclude dir! {m_direct}");
        assert!(!m_direct.contains(&excl_file), "trial {trial}: ignored .git/info/exclude glob! {m_direct}");

        let body_no_trailer = m_direct.rsplit_once("\n… ").map_or(m_direct.as_str(), |(h, _)| h);
        assert!(body_no_trailer.len() <= MAX_MAP_BYTES_TEST + 64, "trial {trial}: exceeded map cap: {}", body_no_trailer.len());
    }
}

// ---------------------------------------------------------------------------
// T1-15: Context Token Calibration & TokenBatcher Exact Delta Conservation
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn prop_t1_15_context_token_calibration_and_token_batcher() {
    let mut rng = Rng::new(0x7115_0015);

    // Part A: 500 random calibration tuples (finite, positive, <1.0 preserved, base64 discounted ~20 B/tok).
    for trial in 0..500usize {
        let raw_opt = match rng.gen_range(0, 10) {
            0 => None,
            1 => Some(f64::NAN),
            2 => Some(f64::INFINITY),
            3 => Some(f64::NEG_INFINITY),
            4 => Some(-rng.gen_f64() * 10.0),
            5 => Some(0.0),
            6 => Some(0.1 + rng.gen_f64() * 0.39), // < 0.5 -> clamps to 0.5
            7 => Some(0.5 + rng.gen_f64() * 0.49), // [0.5, 0.99) -> preserved!
            8 => Some(1.0 + rng.gen_f64() * 3.0),  // [1.0, 4.0] -> preserved!
            _ => Some(4.1 + rng.gen_f64() * 50.0), // > 4.0 -> clamps to 4.0
        };
        let f = token_factor(raw_opt);
        assert!(f.is_finite() && (0.5..=4.0).contains(&f), "trial {trial}: token_factor({raw_opt:?})={f}");
        if let Some(x) = raw_opt {
            if x.is_finite() && (0.5..=4.0).contains(&x) {
                assert!((f - x).abs() < 1e-12, "trial {trial}: <1.0 or valid factor not preserved: {x} -> {f}");
            }
        }

        // updated_prompt_ratio invariants
        let est_tok = rng.gen_range(100, 50_000);
        let prompt_tok = rng.gen_range(0, 100_000) as u64;
        let cached = rng.gen_bool().then(|| rng.gen_range(0, (prompt_tok as usize).saturating_add(500).max(1)) as u64);
        let fr = *rng.choose(&["stop", "tool_calls", "length", TRUNCATED, "cancelled"]);
        let prev = match rng.gen_range(0, 3) {
            0 => None,
            1 => Some(0.1), // invalid prev < 0.25
            _ => Some(0.25 + rng.gen_f64() * 3.5),
        };
        let rep = CompletionResult {
            finish_reason: fr.into(),
            usage: Some(Usage { prompt_tokens: prompt_tok, cached_tokens: cached, ..Default::default() }),
            ..Default::default()
        };
        let upd = updated_prompt_ratio(prev, &rep, est_tok);
        if let Some(r) = upd {
            assert!(r.is_finite() && r >= 0.25, "trial {trial}: bad updated_prompt_ratio={r}");
        }
        // Clean completion with ratio in [0.25, 1.0) and cached <= prompt MUST preserve < 1.0 ratio!
        let exact_r = prompt_tok as f64 / est_tok as f64;
        let clean_done = !matches!(fr, TRUNCATED | "cancelled");
        if prompt_tok > 0 && clean_done && (0.25..1.0).contains(&exact_r) && cached.is_none_or(|c| c <= prompt_tok) {
            assert_eq!(upd, Some(exact_r), "trial {trial}: <1.0 clean ratio must be preserved");
        }
        // Truncated/cancelled reply must NEVER pull ratio below 1.0!
        if !clean_done && prev.is_none() && exact_r < 1.0 {
            assert_eq!(upd, None, "trial {trial}: truncated reply pulled ratio below 1.0");
        }

        // to_estimate / to_real round-trip & refusal_ratio bounds
        let t = rng.gen_range(100, 500_000);
        let back = to_real(to_estimate(t, f), f);
        assert!(back.abs_diff(t) <= 5, "trial {trial}: to_real(to_estimate({t}, {f}))={back}");
        let rr = counted_prompt_ratio(est_tok, t, f);
        if let Some(r) = rr {
            assert!(r > f && r <= 4.0 && r.is_finite());
        }
        assert!(refusal_ratio("backend returned 400: unrelated error", est_tok, t, f).is_none());
    }

    // Encrypted base64 discounting (~20 B/tok) vs plain reasoning (~4 B/tok) across 100 random blobs.
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=-_";
    for trial in 0..100usize {
        let len = rng.gen_range(4_000, 32_000);
        let b64: String = (0..len).map(|_| *rng.choose(B64) as char).collect();
        let v = if trial % 2 == 0 {
            json!([{"type":"reasoning","encrypted_content":b64}])
        } else {
            json!({"type":"reasoning","encrypted_content":b64})
        };
        let mut enc_msg = ChatMessage::assistant(Some("ok".into()), None);
        enc_msg.reasoning_details = Some(RawValue::from_string(v.to_string()).unwrap());
        let enc_tok = enc_msg.estimated_tokens();

        let mut plain_msg = ChatMessage::assistant(Some("ok".into()), None);
        plain_msg.reasoning_content = Some("a".repeat(len));
        let plain_tok = plain_msg.estimated_tokens();

        // Encrypted base64 bytes are discounted by 4/5 -> ~len / 20 tokens (+ small JSON wrapper overhead + 8).
        let approx = len / 20;
        assert!(
            enc_tok >= approx && enc_tok <= approx + 60,
            "trial {trial}: encrypted base64 len={len} estimated {enc_tok} tok (expected ~{approx})"
        );
        assert!(plain_tok >= len / 4 && enc_tok * 4 <= plain_tok + 120, "trial {trial}: enc={enc_tok} plain={plain_tok}");
    }

    // Part B: 200 random TokenBatcher push/flush sequences conserving exact bytes & ordering.
    let dir = TempDir::new("batcher");
    let (core, mut rx) = Core::new(dir.join("data")).unwrap();

    for trial in 0..200usize {
        let sid = format!("s_{trial}");
        let mut batcher = TokenBatcher::new(core.clone(), sid);
        let mut want_content = String::new();
        let mut want_thinking = String::new();
        let mut want_usages: Vec<(u64, u64)> = Vec::new();
        let mut want_refused = false;
        let mut retry_checkpoints: Vec<(usize, usize, u32)> = Vec::new();

        for _ in 0..rng.gen_range(1, 30) {
            match rng.gen_range(0, 8) {
                0..=2 => {
                    let s = if rng.gen_range(0, 5) == 0 { String::new() } else { rng.gen_text(1, 20) };
                    want_content.push_str(&s);
                    batcher.push(StreamDelta::Content(s));
                }
                3..=4 => {
                    let s = if rng.gen_range(0, 5) == 0 { String::new() } else { rng.gen_text(1, 20) };
                    want_thinking.push_str(&s);
                    batcher.push(StreamDelta::Reasoning(s));
                }
                5 => {
                    let att = rng.gen_range(2, 6) as u32;
                    retry_checkpoints.push((want_content.len(), want_thinking.len(), att));
                    batcher.push(StreamDelta::Retry { attempt: att, max_attempts: 8, reason: "retry".into() });
                }
                6 => {
                    let u = Usage { prompt_tokens: rng.gen_range(1, 1000) as u64, completion_tokens: rng.gen_range(1, 500) as u64, ..Default::default() };
                    want_usages.push((u.prompt_tokens, u.completion_tokens));
                    batcher.push(StreamDelta::Usage(u));
                }
                _ => {
                    want_refused = true;
                    batcher.push(StreamDelta::ThoughtRepresentationRefused);
                }
            }
            match rng.gen_range(0, 4) {
                0 => tokio::time::advance(Duration::from_millis(rng.gen_range(1, 10) as u64)).await,
                1 => {
                    let _ = batcher.flush_if_stale();
                }
                2 => batcher.flush(),
                _ => {}
            }
        }
        batcher.flush();

        let mut got_content = String::new();
        let mut got_thinking = String::new();
        let mut got_retry_idx = 0usize;
        while let Ok(env) = rx.try_recv() {
            match env.event {
                AgentEvent::Token { text } => {
                    assert!(!text.is_empty(), "trial {trial}: emitted empty Token event");
                    got_content.push_str(&text);
                }
                AgentEvent::Thinking { text } => {
                    assert!(!text.is_empty(), "trial {trial}: emitted empty Thinking event");
                    got_thinking.push_str(&text);
                }
                AgentEvent::Retry { attempt, .. } => {
                    let (want_c_len, want_t_len, want_att) = retry_checkpoints[got_retry_idx];
                    got_retry_idx += 1;
                    assert_eq!(attempt, want_att);
                    assert_eq!((got_content.len(), got_thinking.len()), (want_c_len, want_t_len), "trial {trial}: Retry did not flush prior buffered deltas!");
                }
                _ => {}
            }
        }
        assert_eq!(got_content, want_content, "trial {trial}: content bytes not conserved");
        assert_eq!(got_thinking, want_thinking, "trial {trial}: thinking bytes not conserved");
        assert_eq!(got_retry_idx, retry_checkpoints.len());
        assert_eq!(batcher.thought_refused, want_refused);
        let got_usages: Vec<(u64, u64)> = batcher.resent.iter().map(|u| (u.prompt_tokens, u.completion_tokens)).collect();
        assert_eq!(got_usages, want_usages);
    }

    // Verify spawn_stale_flusher flushes buffered content after FLUSH_INTERVAL with 0 idle fires.
    IDLE_FIRES.with(|n| n.set(0));
    let batcher = Arc::new(Mutex::new(TokenBatcher::new(core.clone(), "stale".into())));
    let flusher = spawn_stale_flusher(&batcher);
    batcher.lock().unwrap().push(StreamDelta::Content("delayed 🦀".into()));
    tokio::time::advance(FLUSH_INTERVAL + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    tokio::time::advance(FLUSH_INTERVAL * 5).await;
    tokio::task::yield_now().await;
    let mut got = String::new();
    while let Ok(env) = rx.try_recv() {
        if let AgentEvent::Token { text } = env.event {
            got.push_str(&text);
        }
    }
    flusher.abort();
    assert_eq!(got, "delayed 🦀");
    assert_eq!(IDLE_FIRES.with(std::cell::Cell::get), 0);
}
