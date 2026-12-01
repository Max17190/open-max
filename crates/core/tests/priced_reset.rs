//! Priced cliff compaction: a model entry declaring `prices` runs a cached-prefix
//! handoff summary (falling back to a deterministic action skeleton if the notes
//! request fails) once a workspace edit has landed, context passes the minimum
//! floor, cooldown has elapsed, and accumulated cached-input rent pays for the
//! reset; respects `compaction_max_resets`; and never changes behavior when
//! `prices` is unset.
mod common;

use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, ChatMessage};
use serde_json::{json, Value};

const WINDOW: usize = 262_144;
const TASK: &str = "Report the receipt code.";
const ASK: &str = "[context note: everything above";

type WireReply = (u16, &'static str, String);

fn reply(delta: Value, finish: &str, prompt_tokens: usize) -> WireReply {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":delta,"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":finish}]}),
        json!({"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":10}}),
    );
    (200, "text/event-stream", body)
}

fn tool_reply(id: &str, name: &str, arguments: Value, prompt_tokens: usize) -> WireReply {
    let call = json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]});
    reply(call, "tool_calls", prompt_tokens)
}

fn parallel_readonly(prefix: &str, name: &str, args: Value, prompt_tokens: usize) -> WireReply {
    let args = args.to_string();
    let call = json!({"tool_calls":[
        {"index":0,"id":format!("{prefix}a"),"type":"function","function":{"name":name,"arguments":args}},
        {"index":1,"id":format!("{prefix}b"),"type":"function","function":{"name":name,"arguments":args}}
    ]});
    reply(call, "tool_calls", prompt_tokens)
}

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    reply(json!({"content":content}), "stop", prompt_tokens)
}

fn bad_request() -> WireReply {
    (400, "application/json", json!({"error":{"message":"notes request refused"}}).to_string())
}

/// ~52,000 estimated tokens of earlier work (above the 48k cliff floor), none of it file reads.
fn seed(pairs: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for _ in 0..pairs {
        messages.push(ChatMessage::user("q ".repeat(2_000)));
        messages.push(ChatMessage::assistant(Some("a ".repeat(2_000)), None));
    }
    messages
}

async fn run(
    prices: Option<Value>,
    max_resets: Option<u32>,
    replies: Vec<WireReply>,
) -> (Vec<Value>, Vec<AgentEvent>) {
    run_seeded("fixture", prices, max_resets, seed(26), replies).await
}

async fn run_seeded(
    model_id: &str,
    prices: Option<Value>,
    max_resets: Option<u32>,
    messages: Vec<ChatMessage>,
    replies: Vec<WireReply>,
) -> (Vec<Value>, Vec<AgentEvent>) {
    run_seeded_window(model_id, WINDOW, prices, max_resets, messages, replies).await
}

async fn run_seeded_window(
    model_id: &str,
    window: usize,
    prices: Option<Value>,
    max_resets: Option<u32>,
    messages: Vec<ChatMessage>,
    replies: Vec<WireReply>,
) -> (Vec<Value>, Vec<AgentEvent>) {
    let (url, requests) = common::recording_http_script(replies).await;
    let dir = std::env::temp_dir().join(format!("openmax-priced-cliff-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let mut settings = json!({
        "provider": "fixture",
        "model": model_id,
        "max_tokens": 4096,
        "max_agent_iterations": 40
    });
    if let Some(cap) = max_resets {
        settings["compaction_max_resets"] = json!(cap);
    }
    sessions::write_atomic(&data.join("settings.json"), settings.to_string()).unwrap();
    let mut model = json!({"id": model_id, "context_tokens": window});
    if let Some(prices) = prices {
        model["prices"] = prices;
    }
    let providers = json!({"providers": {"fixture": {"base_url": url, "api_key": "fixture-key", "models": [model]}}});
    sessions::write_atomic(&data.join("providers.json"), providers.to_string()).unwrap();
    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    sessions::write_atomic(&project.join("a.txt"), "old-value\n").unwrap();
    sessions::write_atomic(&project.join("big.txt"), format!("{}\n", "z".repeat(160)).repeat(180)).unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    assert!(sessions::save_messages(&core, &id, &messages, &mut 0, true));
    let events = common::drive_turn(&core, &mut rx, &id, &project, "Go on.").await;
    common::close(&core, &id).await;
    let bodies = requests.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    (bodies, events)
}

fn asks(requests: &[Value]) -> Vec<usize> {
    let last = |r: &Value| r["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or("").to_string();
    requests.iter().enumerate().filter(|(_, r)| last(r).starts_with(ASK)).map(|(i, _)| i).collect()
}

fn compacted_count(events: &[AgentEvent]) -> usize {
    events.iter().filter(|e| matches!(e, AgentEvent::Compacted { .. })).count()
}

/// After an edit, once cached-input rent exceeds the summary + rebuild cost,
/// priced cliff sends one cached-prefix handoff notes request (keeping the same
/// tool definitions) and embeds the returned summary in the context note.
#[tokio::test]
async fn declared_prices_trigger_cached_prefix_summary_cliff_after_edit() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 55_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77"}), 55_000),
        tool_reply("b2", "bash", json!({"command": "true"}), 55_000),
        text_reply("Changed: a.txt updated. Decisions: derived key 0xdeadbeef. Open: report cedar-86.", 55_000),
        text_reply("cedar-86", 10_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![3], "priced cliff sends one cached-prefix notes ask");
    assert_eq!(requests[3]["tools"], requests[2]["tools"], "notes ask preserves tools for prompt cache hit");
    assert_eq!(requests.len(), 5);
    assert_eq!(compacted_count(&events), 1, "one cliff compaction event");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::CompactionSkipped { .. })));
    let last = requests.last().unwrap().to_string();
    assert!(last.contains(TASK), "original task survives");
    assert!(last.contains("derived key 0xdeadbeef"), "handoff notes survive: {last}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}

/// If the cached-prefix notes request fails during a priced cliff, compaction
/// still commits using the deterministic action skeleton fallback.
#[tokio::test]
async fn priced_cliff_falls_back_to_action_skeleton_on_summary_error() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 55_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77; printf '%14000s' '' | tr ' ' k"}), 55_000),
        tool_reply("b2", "bash", json!({"command": "printf '%20000s' '' | tr ' ' z"}), 62_000),
        bad_request(),
        text_reply("cedar-86", 10_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![3], "notes ask attempted once before skeleton fallback");
    assert_eq!(compacted_count(&events), 1);
    let last = requests.last().unwrap().to_string();
    assert!(last.contains("Modified files: a.txt"), "fallback skeleton names modified file: {last}");
    assert!(last.contains("edit_file(a.txt)"), "fallback skeleton records edit: {last}");
    assert!(last.contains("check-ok-77"), "fallback skeleton records bash output: {last}");
}

/// Before any workspace edit (including /tmp and /dev/tcp redirects), or below
/// the 36k token floor, priced cliff never triggers even when rent exceeds cost.
#[tokio::test]
async fn priced_cliff_respects_edit_gate_and_min_token_floor() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let pre_edit = vec![
        tool_reply("p1", "bash", json!({"command": "echo probe > /tmp/openmax-probe.txt"}), 60_000),
        tool_reply("p2", "list_dir", json!({"path": "."}), 60_000),
        tool_reply("p3", "list_dir", json!({"path": "."}), 60_000),
        text_reply("done", 60_000),
    ];
    let (requests, events) = run(Some(prices.clone()), None, pre_edit).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(compacted_count(&events), 0, "non-workspace redirects must not unlock cliff");

    // Below the 36k real-token floor (~24k seeded), even after a real edit + rent, cliff stays off.
    let small_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 28_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 28_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 28_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 28_000),
        text_reply("done", 28_000),
    ];
    let (small_reqs, small_events) = run_seeded("fixture", Some(prices.clone()), None, seed(12), small_turn).await;
    assert_eq!(asks(&small_reqs), Vec::<usize>::new());
    assert_eq!(compacted_count(&small_events), 0, "below 36k floor must not cliff");

    // Above the 36k real-token floor (~40k seeded), post-edit rent triggers cliff once break-even is reached.
    let medium_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 40_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 40_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 40_000),
        text_reply("Notes: a.txt updated in medium context.", 40_000),
        text_reply("done", 12_000),
    ];
    let (med_reqs, med_events) = run_seeded("fixture", Some(prices), None, seed(20), medium_turn).await;
    assert_eq!(asks(&med_reqs), vec![3], "medium ~40k context above 36k floor should cliff once rent pays for it");
    assert_eq!(compacted_count(&med_events), 1);
}

/// `compaction_max_resets` disables priced cliff at 0 and caps it at 1, and a
/// second priced cliff waits through the 8-round post-cut cooldown.
#[tokio::test]
async fn compaction_max_resets_and_cooldown_bound_priced_cliff() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies_zero = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 60_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 60_000),
        text_reply("done", 60_000),
    ];
    let (requests, events) = run(Some(prices.clone()), Some(0), replies_zero).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(compacted_count(&events), 0, "max_resets=0 disables priced cliff");

    // Trigger cut #1 after edit + 2 rounds, then grow context past 48k across 8 cooldown rounds to reach cut #2.
    let mut long_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 60_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 60_000),
        text_reply("Notes 1: a.txt updated.", 60_000),
    ];
    for i in 0..8 {
        let pt = if i < 4 { 25_000 } else { 65_000 };
        long_turn.push(tool_reply(&format!("c{i}"), "bash", json!({"command": "printf '%26000s' '' | tr ' ' x"}), pt));
    }
    let mut for_one = long_turn.clone();
    for_one.push(text_reply("done", 65_000));
    let (reqs_one, events_one) = run(Some(prices.clone()), Some(1), for_one).await;
    assert_eq!(asks(&reqs_one).len(), 1);
    assert_eq!(compacted_count(&events_one), 1, "max_resets=1 caps priced cliff at 1");

    let mut for_three = long_turn;
    for_three.push(text_reply("Notes 2: post-cooldown.", 65_000));
    for i in 0..8 {
        let pt = if i < 4 { 25_000 } else { 65_000 };
        for_three.push(tool_reply(&format!("d{i}"), "bash", json!({"command": "printf '%26000s' '' | tr ' ' x"}), pt));
    }
    for_three.push(text_reply("Notes 3: third cliff.", 65_000));
    for i in 0..8 {
        let pt = if i < 4 { 25_000 } else { 65_000 };
        for_three.push(tool_reply(&format!("e{i}"), "bash", json!({"command": "printf '%26000s' '' | tr ' ' x"}), pt));
    }
    for_three.push(text_reply("done", 65_000));
    let (reqs_three, events_three) = run(Some(prices), None, for_three).await;
    assert_eq!(asks(&reqs_three), vec![3, 12, 21], "second and third cliffs wait for 8 cooldown rounds and default caps at 3");
    assert_eq!(compacted_count(&events_three), 3, "unset compaction_max_resets defaults to 3");
}

/// Two consecutive cuts that refill past 36k within 3 rounds open the rapid-refill
/// circuit breaker and stop a third priced cliff cut.
#[tokio::test]
async fn rapid_refill_circuit_breaker_blocks_third_priced_cut() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let mut turns = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 60_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 60_000),
        text_reply("Notes 1: first cut.", 60_000),
    ];
    for i in 0..8 {
        turns.push(tool_reply(&format!("c{i}"), "bash", json!({"command": "printf '%26000s' '' | tr ' ' x"}), 65_000));
    }
    turns.push(text_reply("Notes 2: second cut after rapid refill #1.", 65_000));
    for i in 0..8 {
        turns.push(tool_reply(&format!("d{i}"), "bash", json!({"command": "printf '%26000s' '' | tr ' ' x"}), 65_000));
    }
    turns.push(text_reply("done", 65_000));
    let (reqs, events) = run(Some(prices), None, turns).await;
    assert_eq!(asks(&reqs), vec![3, 12], "two consecutive rapid refills open breaker and block cut #3");
    assert_eq!(compacted_count(&events), 2);
}

/// Without declared `prices`, the same turn runs unchanged with no compaction.
#[tokio::test]
async fn without_declared_prices_the_turn_makes_the_requests_it_made() {
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 55_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77"}), 55_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 55_000),
        text_reply("cedar-86", 55_000),
    ];
    let (requests, events) = run(None, None, replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 4);
    assert_eq!(compacted_count(&events), 0);
}

/// Pre-edit cut-reply continuations accrue zero rent, so edit #1 never fires a
/// premature cliff; only post-edit rent triggers the cliff on a later request.
#[tokio::test]
async fn pre_edit_cut_replies_accrue_zero_rent_and_do_not_cliff_on_first_edit() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        reply(json!({"reasoning_content": "thinking-1"}), "length", 60_000),
        reply(json!({"reasoning_content": "thinking-2"}), "length", 62_000),
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 64_000),
        tool_reply("b1", "bash", json!({"command": "echo after-edit-1"}), 64_000),
        tool_reply("b2", "bash", json!({"command": "echo after-edit-2"}), 64_000),
        text_reply("Notes: edit complete.", 64_000),
        text_reply("done", 10_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![5]);
    assert_eq!(requests.len(), 7);
    assert!(!requests[3].to_string().contains("[context note:"), "must not cliff immediately after edit #1");
    assert!(requests[6].to_string().contains("[context note:"), "cliff fires once post-edit rent accrues");
    assert_eq!(compacted_count(&events), 1);
}

/// Cliff compaction strips dead kept-tail reasoning on non-DeepSeek models and
/// preserves it intact on DeepSeek models.
#[tokio::test]
async fn cliff_strips_tail_reasoning_except_on_deepseek() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let big_thought = "r".repeat(64_000);
    let make_replies = || {
        vec![
            tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
            tool_reply("b0", "bash", json!({"command": "echo step-1"}), 60_000),
            reply(
                json!({
                    "reasoning_content": big_thought,
                    "tool_calls": [{
                        "index": 0,
                        "id": "b1",
                        "type": "function",
                        "function": {"name": "bash", "arguments": json!({"command": "echo step-2"}).to_string()}
                    }]
                }),
                "tool_calls",
                60_000,
            ),
            text_reply("Notes: kept derivation.", 60_000),
            text_reply("done", 10_000),
        ]
    };

    let (requests, events) = run_seeded("fixture", Some(prices.clone()), None, seed(26), make_replies()).await;
    assert_eq!(asks(&requests), vec![3]);
    assert_eq!(requests.len(), 5);
    assert_eq!(compacted_count(&events), 1);
    let after = events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
    assert!(after < 12_000, "non-DeepSeek cliff must strip kept-tail reasoning: tokens_after={after}");
    assert!(!requests[4].to_string().contains("reasoning_content"), "wire tail must omit stripped reasoning");

    let (ds_requests, ds_events) = run_seeded("deepseek-ai/DeepSeek-V4.1-Flash", Some(prices), None, seed(26), make_replies()).await;
    assert_eq!(asks(&ds_requests), vec![3]);
    assert_eq!(ds_requests.len(), 5);
    assert_eq!(compacted_count(&ds_events), 1);
    let ds_after = ds_events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
    assert!(ds_after > 15_000, "DeepSeek cliff must keep tail reasoning: tokens_after={ds_after}");
    assert!(ds_requests[4].to_string().contains("reasoning_content"), "DeepSeek wire tail must preserve reasoning_content");
}

/// Concurrent read-only batches (2x read_file / 2x grep in one response) settle
/// rent after an edit and advance cooldown once per round (never zero, never twice).
#[tokio::test]
async fn parallel_readonly_batches_settle_rent_and_advance_cooldown_once_per_round() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let mut turns = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
        parallel_readonly("r1_", "read_file", json!({"path": "a.txt"}), 60_000),
        parallel_readonly("r2_", "read_file", json!({"path": "a.txt"}), 60_000),
        text_reply("Notes 1: after parallel reads.", 60_000),
    ];
    // 8 pure parallel read-only rounds (each running 2x grep on big.txt so context grows past
    // the 48k floor without inflating dropped_reads) must advance cooldown once per round
    // (not 0 and not 2), firing cut #2 right after round 8.
    for i in 0..8 {
        turns.push(parallel_readonly(&format!("c{i}_"), "grep", json!({"pattern": "zzzz", "path": "big.txt"}), 65_000));
    }
    turns.push(text_reply("Notes 2: after 8 parallel readonly rounds.", 65_000));
    turns.push(text_reply("done", 12_000));
    let (requests, events) = run(Some(prices), None, turns).await;
    assert_eq!(asks(&requests), vec![3, 12], "parallel batches accrue rent for cut #1 and tick cooldown once per round for cut #2");
    assert_eq!(compacted_count(&events), 2);
}

/// A read-heavy transcript (>50% dropped file reads) still triggers cut #1
/// under the 10% re-read prior once post-edit rent covers handoff + rebuild.
#[tokio::test]
async fn read_heavy_dropped_reads_trigger_cliff_with_ten_percent_prior() {
    use open_max_core::types::{ToolCall, ToolCallFunction};
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..16 {
        let id = format!("rf_{i}");
        let call = ToolCall {
            id: id.clone(),
            kind: "function".into(),
            function: ToolCallFunction { name: "read_file".into(), arguments: format!(r#"{{"path":"src/f{i}.rs"}}"#) },
            extra_content: None,
        };
        messages.push(ChatMessage::assistant(None, Some(vec![call])));
        messages.push(ChatMessage::tool(id, "x".repeat(10_000)));
    }
    for _ in 0..6 {
        messages.push(ChatMessage::user("q ".repeat(2_000)));
        messages.push(ChatMessage::assistant(Some("a ".repeat(2_000)), None));
    }
    let prices = json!({"input": 0.10, "cached_input": 0.03, "output": 0.0, "cache_write": 0.10});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 55_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 57_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 59_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 61_000),
        text_reply("Notes: read-heavy handoff summary.", 61_000),
        text_reply("done", 12_000),
    ];
    let (requests, events) = run_seeded("fixture", Some(prices), None, messages, replies).await;
    assert_eq!(asks(&requests), vec![4], "read-heavy session cliffs once 10% prior cost is paid");
    assert_eq!(compacted_count(&events), 1);
    assert!(requests.last().unwrap().to_string().contains("read-heavy handoff summary"));
}

/// When observed server prompt_tokens are well below the char/4 estimate
/// (`prompt_ratio < 1.0`), `plan()` aligns real tokens with server units so
/// sub-36k real context does not cliff prematurely.
#[tokio::test]
async fn low_prompt_ratio_aligns_cliff_floor_with_server_tokens() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 26_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 26_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 26_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 26_000),
        text_reply("done", 26_000),
    ];
    let (requests, events) = run_seeded("fixture", Some(prices), None, seed(26), replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new(), "26k real prompt must not cliff despite 52k char estimate");
    assert_eq!(compacted_count(&events), 0);
}

/// Pre-`long_above` tier lookahead triggers a priced cliff right before crossing
/// the 272k tier threshold even before any workspace edit or accumulated rent,
/// and stays disabled when `compaction_max_resets` is 0.
#[tokio::test]
async fn pre_tier_lookahead_triggers_cliff_before_long_above_threshold() {
    let prices = json!({
        "input": 0.10,
        "cached_input": 0.01,
        "output": 0.50,
        "cache_write": 0.125,
        "long_above": 272_000,
        "long_multiplier": 2.0
    });
    let replies = vec![
        text_reply("Notes: pre-tier handoff before 272k.", 269_000),
        text_reply("done", 10_000),
    ];
    let (requests, events) = run_seeded_window("fixture", 400_000, Some(prices.clone()), None, seed(134), replies).await;
    assert_eq!(asks(&requests), vec![0], "pre-tier lookahead cliffs before crossing 272k");
    assert_eq!(compacted_count(&events), 1);
    assert!(requests[1].to_string().contains("pre-tier handoff before 272k"));

    let (off_reqs, off_events) = run_seeded_window("fixture", 400_000, Some(prices), Some(0), seed(134), vec![text_reply("done", 269_000)]).await;
    assert_eq!(asks(&off_reqs), Vec::<usize>::new(), "max_resets=0 disables tier lookahead");
    assert_eq!(compacted_count(&off_events), 0);
}

/// A failing tool round defers priced cliff (`rent_due`) below 72k until a
/// clean round finishes, while pre-`long_above` tier lookahead stays unblocked.
#[tokio::test]
async fn failing_round_defers_priced_cliff_until_clean_round_while_tier_lookahead_runs() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 55_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 55_000),
        tool_reply("f1", "bash", json!({"command": "echo fail >&2; exit 1"}), 55_000),
        tool_reply("b2", "bash", json!({"command": "true"}), 55_000),
        text_reply("Notes: compacted after recovery.", 55_000),
        text_reply("done", 10_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![4], "failing round at req 2 defers cliff from req 3 until clean round at req 3");
    assert_eq!(compacted_count(&events), 1);

    let tiered = json!({
        "input": 0.10,
        "cached_input": 0.01,
        "output": 0.50,
        "cache_write": 0.125,
        "long_above": 272_000,
        "long_multiplier": 2.0
    });
    let tier_replies = vec![
        tool_reply("f1", "bash", json!({"command": "printf '%20000s' '' | tr ' ' e; exit 1"}), 264_000),
        text_reply("Notes: pre-tier handoff despite failure.", 270_000),
        text_reply("done", 10_000),
    ];
    let (tier_reqs, tier_events) = run_seeded_window("fixture", 400_000, Some(tiered), None, seed(132), tier_replies).await;
    assert_eq!(asks(&tier_reqs), vec![1], "tier lookahead fires immediately after a failing round");
    assert_eq!(compacted_count(&tier_events), 1);
}
