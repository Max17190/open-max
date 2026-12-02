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

const WINDOW: usize = 200_000;
const TASK: &str = "Report the receipt code.";
const ASK: &str = "[context note: earlier exchanges";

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

fn multi_bash(prefix: &str, commands: &[&str], prompt_tokens: usize) -> WireReply {
    let calls: Vec<Value> = commands
        .iter()
        .enumerate()
        .map(|(i, cmd)| {
            json!({
                "index": i,
                "id": format!("{prefix}_{i}"),
                "type": "function",
                "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}
            })
        })
        .collect();
    reply(json!({"tool_calls": calls}), "tool_calls", prompt_tokens)
}

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    reply(json!({"content":content}), "stop", prompt_tokens)
}

fn bad_request() -> WireReply {
    (400, "application/json", json!({"error":{"message":"notes request refused"}}).to_string())
}

/// ~2,000 estimated tokens per pair (`seed(42)` ~= 84k tokens, above the 80k cliff floor), none of it file reads.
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
    run_seeded("fixture", prices, max_resets, seed(42), replies).await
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
    sessions::write_atomic(&project.join("big.txt"), format!("{}\n", "z".repeat(200)).repeat(260)).unwrap();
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
/// tool definitions) and embeds the working-set header + returned summary in the context note.
#[tokio::test]
async fn declared_prices_trigger_cached_prefix_summary_cliff_after_edit() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let filler = "printf '%12000s' '' | tr ' ' z";
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 85_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77; printf '%12000s' '' | tr ' ' k"}), 85_000),
        multi_bash("b2", &[filler, filler, filler, filler, filler, filler], 92_000),
        text_reply("Changed: a.txt updated. Decisions: derived key 0xdeadbeef. Open: report cedar-86.", 92_000),
        text_reply("cedar-86", 16_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![3], "priced cliff sends one cached-prefix notes ask");
    assert_eq!(requests[3]["tools"], requests[2]["tools"], "notes ask preserves tools for prompt cache hit");
    assert_eq!(requests[3]["max_tokens"], 4096, "Chat Completions cliff notes use CLIFF_SUMMARY_MAX_TOKENS");
    assert_eq!(requests.len(), 5);
    assert_eq!(compacted_count(&events), 1, "one cliff compaction event");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::CompactionSkipped { .. })));
    let last = requests.last().unwrap().to_string();
    assert!(last.contains(TASK), "original task survives");
    assert!(last.contains("Modified files: a.txt"), "working-set header paired with LLM notes: {last}");
    assert!(last.contains("derived key 0xdeadbeef"), "handoff notes survive: {last}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}

/// If the cached-prefix notes request fails during a priced cliff, compaction
/// still commits using the deterministic action skeleton fallback.
#[tokio::test]
async fn priced_cliff_falls_back_to_action_skeleton_on_summary_error() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let filler = "printf '%12000s' '' | tr ' ' z";
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 85_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77; printf '%12000s' '' | tr ' ' k"}), 85_000),
        multi_bash("b2", &[filler, filler, filler, filler, filler, filler], 92_000),
        bad_request(),
        text_reply("cedar-86", 16_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), vec![3], "notes ask attempted once before skeleton fallback");
    assert_eq!(compacted_count(&events), 1);
    let last = requests.last().unwrap().to_string();
    assert!(last.contains("Modified files: a.txt"), "fallback skeleton names modified file: {last}");
    assert!(last.contains("edit_file(a.txt)"), "fallback skeleton records edit: {last}");
    assert!(last.contains("check-ok-77"), "fallback skeleton records bash output: {last}");
}

/// Before any workspace edit (including /tmp redirects and pure inspect-command
/// redirects like `grep ... > out.txt`), or below the 80k token floor, priced
/// cliff never triggers even when rent exceeds cost.
#[tokio::test]
async fn priced_cliff_respects_edit_gate_and_min_token_floor() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let pre_edit = vec![
        tool_reply("p1", "bash", json!({"command": "echo probe > /tmp/openmax-probe.txt"}), 86_000),
        tool_reply("p2", "bash", json!({"command": "grep old a.txt > inspect-dump.txt"}), 86_000),
        tool_reply("p3", "list_dir", json!({"path": "."}), 86_000),
        text_reply("done", 86_000),
    ];
    let (requests, events) = run(Some(prices.clone()), None, pre_edit).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(compacted_count(&events), 0, "non-workspace and inspect-dump redirects must not unlock cliff");

    // Below the 80k real-token floor (~60k seeded), even after a real edit + rent, cliff stays off.
    let small_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 60_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 60_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 60_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 60_000),
        text_reply("done", 60_000),
    ];
    let (small_reqs, small_events) = run_seeded("fixture", Some(prices.clone()), None, seed(30), small_turn).await;
    assert_eq!(asks(&small_reqs), Vec::<usize>::new());
    assert_eq!(compacted_count(&small_events), 0, "below 80k floor must not cliff");

    // Above the 80k real-token floor (~84k seeded), post-edit rent triggers cliff once break-even is reached.
    let large_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 84_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 84_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 84_000),
        text_reply("Notes: a.txt updated in 84k context.", 84_000),
        text_reply("done", 16_000),
    ];
    let (lg_reqs, lg_events) = run_seeded("fixture", Some(prices), None, seed(42), large_turn).await;
    assert_eq!(asks(&lg_reqs), vec![3], "84k context above 80k floor should cliff once rent pays for it");
    assert_eq!(compacted_count(&lg_events), 1);
}

/// `compaction_max_resets` disables priced cliff at 0 and caps it at 1, and a
/// second priced cliff waits through the 8-round post-cut cooldown.
#[tokio::test]
async fn compaction_max_resets_and_cooldown_bound_priced_cliff() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies_zero = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 86_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 86_000),
        text_reply("done", 86_000),
    ];
    let (requests, events) = run(Some(prices.clone()), Some(0), replies_zero).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(compacted_count(&events), 0, "max_resets=0 disables priced cliff");

    // Trigger cut #1 after edit + 2 rounds, then grow context past 80k across 8 cooldown rounds to reach cut #2.
    let mut long_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 86_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 86_000),
        text_reply("Notes 1: a.txt updated.", 86_000),
    ];
    let pad = "echo step >> a.txt && printf '%11500s' '' | tr ' ' x";
    for i in 0..8 {
        let pt = if i < 4 { 40_000 } else { 90_000 };
        let cmd = if i == 0 { "echo c0 > a.txt && printf '%11500s' '' | tr ' ' x" } else { pad };
        long_turn.push(multi_bash(&format!("c{i}"), &[cmd, pad, pad, pad], pt));
    }
    let mut for_one = long_turn.clone();
    for_one.push(text_reply("done", 90_000));
    let (reqs_one, events_one) = run(Some(prices.clone()), Some(1), for_one).await;
    assert_eq!(asks(&reqs_one).len(), 1);
    assert_eq!(compacted_count(&events_one), 1, "max_resets=1 caps priced cliff at 1");

    let mut for_three = long_turn;
    for_three.push(text_reply("Notes 2: post-cooldown.", 90_000));
    for i in 0..8 {
        let pt = if i < 4 { 40_000 } else { 90_000 };
        let cmd = if i == 0 { "echo d0 > a.txt && printf '%11500s' '' | tr ' ' x" } else { pad };
        for_three.push(multi_bash(&format!("d{i}"), &[cmd, pad, pad, pad], pt));
    }
    for_three.push(text_reply("Notes 3: third cliff.", 90_000));
    for i in 0..8 {
        let pt = if i < 4 { 40_000 } else { 90_000 };
        let cmd = if i == 0 { "echo e0 > a.txt && printf '%11500s' '' | tr ' ' x" } else { pad };
        for_three.push(multi_bash(&format!("e{i}"), &[cmd, pad, pad, pad], pt));
    }
    for_three.push(text_reply("done", 90_000));
    let (reqs_three, events_three) = run(Some(prices.clone()), None, for_three).await;
    assert_eq!(asks(&reqs_three), vec![3, 12, 21], "second and third cliffs wait for 8 cooldown rounds and default caps at 3");
    assert_eq!(compacted_count(&events_three), 3, "unset compaction_max_resets defaults to 3");

    // Post-cut round 1 edit followed by heavy readonly re-reads (+50k across rounds 2-8)
    // must NOT terminate aftermath at round 1 with (0, 0); honest learning blocks cut #2.
    let mut reread_turn = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 86_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 86_000),
        text_reply("Notes 1: a.txt updated.", 86_000),
    ];
    let ro_pad = "printf '%11500s' '' | tr ' ' x";
    for i in 0..8 {
        let pt = if i < 4 { 40_000 } else { 90_000 };
        let cmd = if i == 0 { "echo c0 > a.txt && printf '%11500s' '' | tr ' ' x" } else { ro_pad };
        reread_turn.push(multi_bash(&format!("r{i}"), &[cmd, ro_pad, ro_pad, ro_pad], pt));
    }
    reread_turn.push(text_reply("done", 90_000));
    let (reqs_reread, events_reread) = run(Some(prices), None, reread_turn).await;
    assert_eq!(asks(&reqs_reread), vec![3], "honest 8-round aftermath learning blocks wasteful cut #2 after post-edit readonly re-reads");
    assert_eq!(compacted_count(&events_reread), 1);
}

/// Two consecutive cuts that refill past 80k within 3 rounds open the rapid-refill
/// circuit breaker and stop a third priced cliff cut.
#[tokio::test]
async fn rapid_refill_circuit_breaker_blocks_third_priced_cut() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let mut turns = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 86_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 86_000),
        text_reply("Notes 1: first cut.", 86_000),
    ];
    for i in 0..8 {
        turns.push(tool_reply(&format!("c{i}"), "bash", json!({"command": "printf '%44000s' '' | tr ' ' x"}), 90_000));
    }
    turns.push(text_reply("Notes 2: second cut after rapid refill #1.", 90_000));
    for i in 0..8 {
        turns.push(tool_reply(&format!("d{i}"), "bash", json!({"command": "printf '%44000s' '' | tr ' ' x"}), 90_000));
    }
    turns.push(text_reply("done", 90_000));
    let (reqs, events) = run(Some(prices), None, turns).await;
    assert_eq!(asks(&reqs), vec![3, 12], "two consecutive rapid refills open breaker and block cut #3");
    assert_eq!(compacted_count(&events), 2);
}

/// Without declared `prices` on a synthetic model, the same turn runs unchanged with no compaction.
#[tokio::test]
async fn without_declared_prices_the_turn_makes_the_requests_it_made() {
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77"}), 86_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 86_000),
        text_reply("cedar-86", 86_000),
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
        reply(json!({"reasoning_content": "thinking-1"}), "length", 86_000),
        reply(json!({"reasoning_content": "thinking-2"}), "length", 88_000),
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 90_000),
        tool_reply("b1", "bash", json!({"command": "echo after-edit-1"}), 90_000),
        tool_reply("b2", "bash", json!({"command": "echo after-edit-2"}), 90_000),
        text_reply("Notes: edit complete.", 90_000),
        text_reply("done", 16_000),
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
    let big_thought = "r".repeat(80_000);
    let make_replies = || {
        vec![
            tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
            tool_reply("b0", "bash", json!({"command": "echo step-1"}), 86_000),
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
                86_000,
            ),
            text_reply("Notes: kept derivation.", 86_000),
            text_reply("done", 16_000),
        ]
    };

    let (requests, events) = run_seeded("fixture", Some(prices.clone()), None, seed(42), make_replies()).await;
    assert_eq!(asks(&requests), vec![3]);
    assert_eq!(requests.len(), 5);
    assert_eq!(compacted_count(&events), 1);
    let after = events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
    assert!(after < 20_000, "non-DeepSeek cliff must strip kept-tail reasoning: tokens_after={after}");
    assert!(!requests[4].to_string().contains("reasoning_content"), "wire tail must omit stripped reasoning");

    for preserved in ["deepseek-ai/DeepSeek-V4.1-Flash", "glm-5.3-flash", "Ripple-65B-Preview", "flint-preview", "Inkling-8B"] {
        let (p_requests, p_events) = run_seeded(preserved, Some(prices.clone()), None, seed(42), make_replies()).await;
        assert_eq!(asks(&p_requests), vec![3], "{preserved}");
        assert_eq!(p_requests.len(), 5, "{preserved}");
        assert_eq!(compacted_count(&p_events), 1, "{preserved}");
        let p_after = p_events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
        assert!(p_after > after + 5_000, "{preserved} cliff must keep tail reasoning: p_after={p_after}, after={after}");
        assert!(p_requests[4].to_string().contains("reasoning_content"), "{preserved} wire tail must preserve reasoning_content");
    }
}

/// Concurrent read-only batches (2x read_file / 2x grep in one response) settle
/// rent after an edit and advance cooldown once per round (never zero, never twice).
#[tokio::test]
async fn parallel_readonly_batches_settle_rent_and_advance_cooldown_once_per_round() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let mut turns = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 86_000),
        parallel_readonly("r1_", "read_file", json!({"path": "a.txt"}), 86_000),
        parallel_readonly("r2_", "read_file", json!({"path": "a.txt"}), 86_000),
        text_reply("Notes 1: after parallel reads.", 86_000),
    ];
    // 8 pure parallel read-only rounds (each running 2x grep on big.txt so context grows past
    // the 80k floor without inflating dropped_reads) must advance cooldown once per round
    // (not 0 and not 2), firing cut #2 right after round 8.
    for i in 0..8 {
        turns.push(parallel_readonly(&format!("c{i}_"), "grep", json!({"pattern": "zzzz", "path": "big.txt"}), 90_000));
    }
    turns.push(text_reply("Notes 2: after 8 parallel readonly rounds.", 90_000));
    turns.push(text_reply("done", 16_000));
    let (requests, events) = run(Some(prices), None, turns).await;
    assert_eq!(asks(&requests), vec![3, 12], "parallel batches accrue rent for cut #1 and tick cooldown once per round for cut #2");
    assert_eq!(compacted_count(&events), 2);
}

/// With the 40% re-read prior, a read-dominated transcript (>50% dropped file
/// reads) resists premature cliffing on short bursts, while a transcript where
/// dropped reads are a smaller fraction still cliffs once post-edit rent covers
/// the 40% re-read prior + handoff + rebuild.
#[tokio::test]
async fn read_heavy_dropped_reads_respect_forty_percent_prior() {
    use open_max_core::types::{ToolCall, ToolCallFunction};
    let build = |read_count: usize, qa_pairs: usize| {
        let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
        for i in 0..read_count {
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
        for _ in 0..qa_pairs {
            messages.push(ChatMessage::user("q ".repeat(2_000)));
            messages.push(ChatMessage::assistant(Some("a ".repeat(2_000)), None));
        }
        messages
    };
    let prices = json!({"input": 0.10, "cached_input": 0.03, "output": 0.0, "cache_write": 0.10});
    // 24 dropped reads (~60k tokens) out of ~88k: 40% prior (~24k re-reads) blocks premature cliff.
    let blocked_replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 85_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 87_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 89_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 91_000),
        tool_reply("b4", "bash", json!({"command": "echo step-4"}), 93_000),
        text_reply("done", 93_000),
    ];
    let (blocked_reqs, blocked_events) = run_seeded("fixture", Some(prices.clone()), None, build(24, 14), blocked_replies).await;
    assert_eq!(asks(&blocked_reqs), Vec::<usize>::new(), "40% re-read prior blocks premature cliff on read-dominated history");
    assert_eq!(compacted_count(&blocked_events), 0);

    // 6 dropped reads (~15k tokens, 40% prior = ~6k re-reads) out of ~95k: cliffs once post-edit rent pays for it.
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 92_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 96_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 100_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 104_000),
        tool_reply("b4", "bash", json!({"command": "echo step-4"}), 108_000),
        tool_reply("b5", "bash", json!({"command": "echo step-5"}), 112_000),
        text_reply("Notes: read-heavy handoff summary.", 112_000),
        text_reply("done", 16_000),
    ];
    let (requests, events) = run_seeded("fixture", Some(prices), None, build(6, 40), replies).await;
    assert_eq!(compacted_count(&events), 1, "cliffs once 40% prior cost is paid: {:?}", asks(&requests));
    assert!(requests.last().unwrap().to_string().contains("read-heavy handoff summary"));
}

/// When observed server prompt_tokens are well below the char/4 estimate
/// (`prompt_ratio < 1.0`), `plan()` aligns real tokens with server units so
/// sub-80k real context does not cliff prematurely.
#[tokio::test]
async fn low_prompt_ratio_aligns_cliff_floor_with_server_tokens() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 50_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 50_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 50_000),
        tool_reply("b3", "bash", json!({"command": "echo step-3"}), 50_000),
        text_reply("done", 50_000),
    ];
    let (requests, events) = run_seeded("fixture", Some(prices), None, seed(42), replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new(), "50k real prompt must not cliff despite 84k char estimate");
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
        text_reply("done", 16_000),
    ];
    let (requests, events) = run_seeded_window("fixture", 400_000, Some(prices.clone()), None, seed(134), replies).await;
    assert_eq!(asks(&requests), vec![0], "pre-tier lookahead cliffs before crossing 272k");
    assert_eq!(compacted_count(&events), 1);
    assert!(requests[1].to_string().contains("pre-tier handoff before 272k"));

    let (off_reqs, off_events) = run_seeded_window("fixture", 400_000, Some(prices), Some(0), seed(134), vec![text_reply("done", 269_000)]).await;
    assert_eq!(asks(&off_reqs), Vec::<usize>::new(), "max_resets=0 disables tier lookahead");
    assert_eq!(compacted_count(&off_events), 0);
}

/// A failing tool round defers priced cliff (`rent_due`) below 160k until a
/// clean round finishes, while pre-`long_above` tier lookahead stays unblocked.
#[tokio::test]
async fn failing_round_defers_priced_cliff_until_clean_round_while_tier_lookahead_runs() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 85_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 85_000),
        tool_reply("f1", "bash", json!({"command": "echo fail >&2; exit 1"}), 85_000),
        tool_reply("b2", "bash", json!({"command": "true"}), 85_000),
        text_reply("Notes: compacted after recovery.", 85_000),
        text_reply("done", 16_000),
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
        tool_reply("f1", "bash", json!({"command": "printf '%12000s' '' | tr ' ' e; exit 1"}), 264_000),
        text_reply("Notes: pre-tier handoff despite failure.", 270_000),
        text_reply("done", 16_000),
    ];
    let (tier_reqs, tier_events) = run_seeded_window("fixture", 400_000, Some(tiered), None, seed(132), tier_replies).await;
    assert_eq!(asks(&tier_reqs), vec![1], "tier lookahead fires immediately after a failing round");
    assert_eq!(compacted_count(&tier_events), 1);
}

/// Built-in `default_model_prices` activates priced cliff automatically without
/// explicit `prices`, and on `EFFORT_UPDATES`-capable Responses models (`gpt-6-luna`)
/// cliff handoff notes run at `Effort::Low` with `max_output_tokens = 1500`
/// and `text.verbosity = "low"`, while preserving `high` effort on the resumed turn.
#[tokio::test]
async fn builtin_default_prices_and_low_effort_responses_cliff_notes() {
    let resp = |text: &str, input: u64| -> WireReply {
        let ev = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": text}]}],
                "usage": {"input_tokens": input, "output_tokens": 40}
            }
        });
        (200, "text/event-stream", format!("data: {ev}\n\n"))
    };
    let resp_call = |call_id: &str, name: &str, args: Value, input: u64| -> WireReply {
        let ev = json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": [{"type": "function_call", "status": "completed", "call_id": call_id, "name": name, "arguments": args.to_string()}],
                "usage": {"input_tokens": input, "output_tokens": 30}
            }
        });
        (200, "text/event-stream", format!("data: {ev}\n\n"))
    };
    let (url, requests) = common::recording_http_script(vec![
        resp_call("b1", "bash", json!({"command": "printf '%12000s' '' | tr ' ' x"}), 264_000),
        resp("Low-effort handoff: keep symbol table 0x401000.", 270_000),
        resp("all done", 18_000),
    ])
    .await;
    let dir = std::env::temp_dir().join(format!("openmax-luna-cliff-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    sessions::write_atomic(
        &data.join("settings.json"),
        json!({"provider": "openai", "model": "gpt-6-luna", "reasoning_effort": "high", "max_tokens": 4096}).to_string(),
    )
    .unwrap();
    sessions::write_atomic(
        &data.join("providers.json"),
        json!({"providers": {"openai": {
            "base_url": url,
            "api_key": "fixture-key",
            "wire_api": "responses",
            "models": [{"id": "gpt-6-luna", "context_tokens": 400_000}]
        }}})
        .to_string(),
    )
    .unwrap();
    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    assert!(sessions::save_messages(&core, &id, &seed(132), &mut 0, true));
    let events = common::drive_turn(&core, &mut rx, &id, &project, "Go on.").await;
    common::close(&core, &id).await;
    let bodies: Vec<Value> = requests.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(bodies.len(), 3, "initial tool round + pre-tier cliff notes + resumed turn");
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(bodies[1]["max_output_tokens"], 1_500, "EFFORT_UPDATES cliff notes cap at 1,500");
    assert_eq!(bodies[1]["reasoning"]["effort"], "high", "top-level effort stays high for 100% cache hit");
    assert_eq!(bodies[1]["text"], json!({"verbosity": "low"}), "GPT-6 Responses sends text.verbosity=low: {}", bodies[1]);
    let notes_input = bodies[1]["input"].as_array().unwrap();
    assert!(
        notes_input.iter().any(|i| i["type"] == "configuration_update" && i["reasoning"]["effort"] == "low"),
        "EFFORT_UPDATES cliff notes inject low effort configuration_update: {}",
        bodies[1]
    );
    assert_eq!(bodies[2]["reasoning"]["effort"], "high");
    assert!(bodies[2].to_string().contains("keep symbol table 0x401000"), "handoff notes survive: {}", bodies[2]);
}

/// Tier-1 observation pruning intercepts a priced cliff with zero LLM summary
/// requests, elides only old (`> 6` turns) large (`>= 1,200` B) tool outputs,
/// preserves system/user/assistant/`reasoning_content`/`tool_calls`/images/
/// recent-12-turn errors/recent-6-turn tail/`tool_call_id` pairing, and clears
/// `read_cache` so elided files can be re-read cleanly.
#[tokio::test]
async fn tier1_obs_prune_elides_old_tool_outputs_without_summary_and_preserves_invariants() {
    use open_max_core::types::{Image, ToolCall, ToolCallFunction};
    let make_call = |id: &str, name: &str, args: &str, thought: &str| {
        let mut msg = ChatMessage::assistant(
            Some(format!("step-{id}")),
            Some(vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: ToolCallFunction { name: name.into(), arguments: args.into() },
                extra_content: None,
            }]),
        );
        msg.reasoning_content = Some(thought.into());
        msg
    };

    let mut seeded = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    // Mix of old large read_file (2) + grep/bash (18) outputs (~82k tokens, keeping dropped_reads
    // low enough that priced cliff rent_due fires after edit + 2 rounds).
    for i in 0..20 {
        let (name, args) = match i {
            0 | 1 => ("read_file", format!(r#"{{"path":"src/f{i}.rs"}}"#)),
            _ if i % 2 == 0 => ("grep", format!(r#"{{"pattern":"sym_{i}","path":"src"}}"#)),
            _ => ("bash", format!(r#"{{"command":"echo run-{i}"}}"#)),
        };
        let id = format!("old_{i}");
        seeded.push(make_call(&id, name, &args, &format!("kept-reasoning-{i}")));
        seeded.push(ChatMessage::tool(id, format!("1 old-body-{i}\n{}", "x".repeat(16_000))));
    }
    // Old small (< 1,200 B) output, old image output, and failed error inside last 12 turns -> all preserved!
    seeded.push(make_call("old_small", "read_file", r#"{"path":"tiny.rs"}"#, "kept-reasoning-small"));
    seeded.push(ChatMessage::tool("old_small", "1 TINY_KEPT\n"));
    seeded.push(make_call("old_img", "read_file", r#"{"path":"plot.png"}"#, "kept-reasoning-img"));
    let mut img_res = ChatMessage::tool("old_img", format!("IMG_KEPT {}", "i".repeat(2_000)));
    img_res.images = Some(vec![Image { mime: "image/png".into(), data: "AAAA".into(), width: 64, height: 64 }]);
    seeded.push(img_res);
    seeded.push(make_call("recent_err", "bash", r#"{"command":"pytest"}"#, "kept-reasoning-err"));
    seeded.push(ChatMessage::tool("recent_err", format!("Error: exit code 1\nRECENT_ERR_KEPT {}", "e".repeat(2_000))));
    // 1 seeded recent turn (+ 5 live turns below = 6 protected recent assistant turns).
    seeded.push(make_call("tail_0", "read_file", r#"{"path":"tail0.rs"}"#, "tail-reasoning-0"));
    seeded.push(ChatMessage::tool("tail_0", format!("TAIL_BODY_0 {}", "y".repeat(6_000))));

    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("live_r0", "read_file", json!({"path": "big.txt", "offset": 1, "limit": 20}), 90_000),
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 93_000),
        reply(
            json!({
                "reasoning_content": "LIVE_THOUGHT_KEPT",
                "tool_calls": [{
                    "index": 0,
                    "id": "b1",
                    "type": "function",
                    "function": {"name": "bash", "arguments": json!({"command": "echo after-edit-1"}).to_string()}
                }]
            }),
            "tool_calls",
            96_000,
        ),
        tool_reply("b2", "bash", json!({"command": "echo after-edit-2"}), 99_000),
        tool_reply("b3", "bash", json!({"command": "echo after-edit-3"}), 102_000),
        // After Tier-1 obs prune fires before req 5, re-read big.txt to verify read_cache was cleared!
        tool_reply("live_r1", "read_file", json!({"path": "big.txt", "offset": 1, "limit": 20}), 35_000),
        text_reply("all-preserved", 36_000),
    ];
    let (requests, events) = run_seeded("fixture", Some(prices), None, seeded, replies).await;

    assert_eq!(asks(&requests), Vec::<usize>::new(), "Tier-1 obs prune must send ZERO LLM summary requests");
    assert_eq!(requests.len(), 7, "no extra summary round trip");
    assert_eq!(compacted_count(&events), 1, "one Tier-1 obs prune Compacted event");
    let (before_tok, after_tok, pruned_cnt) = events.iter().find_map(|e| match e {
        AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages } => Some((*tokens_before, *tokens_after, *compacted_messages)),
        _ => None,
    }).unwrap();
    assert_eq!(pruned_cnt, 20, "pruned exactly the 20 old large tool outputs");
    assert!(after_tok + 40_000 < before_tok, "before={before_tok} after={after_tok}");

    // Inspect the wire request sent right after Tier-1 obs pruning (index 5).
    let post_prune = requests[5]["messages"].as_array().unwrap();
    let wire_text = requests[5].to_string();
    assert!(wire_text.contains(TASK), "original user task intact");
    assert!(wire_text.contains("LIVE_THOUGHT_KEPT"), "assistant reasoning_content stays intact on wire");
    assert!(wire_text.contains("TINY_KEPT"), "small <1,200B tool output intact");
    assert!(wire_text.contains("IMG_KEPT"), "image tool output intact");
    assert!(wire_text.contains("RECENT_ERR_KEPT"), "recent 12-turn error intact");
    assert!(wire_text.contains("TAIL_BODY_0"), "recent 6-turn tail intact");
    assert!(wire_text.contains("[read_file src/f0.rs elided (~"), "old read_file elided to 1-line stub with path hint");
    assert!(wire_text.contains("[grep output elided (~"), "old grep elided to 1-line stub");
    assert!(wire_text.contains("[bash output elided (~"), "old bash elided to 1-line stub");
    // Verify ALL assistant messages + tool_call_id pairing remain intact in adjacency.
    for w in post_prune.windows(2) {
        if let Some(calls) = w[0]["tool_calls"].as_array() {
            let expected_id = calls[0]["id"].as_str().unwrap();
            assert_eq!(w[1]["role"], "tool", "tool reply stays adjacent after assistant call {expected_id}");
            assert_eq!(w[1]["tool_call_id"], expected_id);
        }
    }
    // Verify post-prune read_file returned full file content (read_cache was cleared!).
    let rereads = requests[6]["messages"].as_array().unwrap();
    let reread_body = rereads.iter().rev()
        .find(|m| m["tool_call_id"] == "live_r1")
        .and_then(|m| m["content"].as_str())
        .unwrap();
    assert!(reread_body.contains("zzzzzzzz"), "read_cache cleared so re-read returns actual file content: {reread_body}");
}

/// If context keeps growing past `cliff_min_tokens` after Tier-1 observation
/// pruning (while the 18-request observation-prune cooldown is active), normal
/// destructive LLM-summary cliff compaction still fires seamlessly.
#[tokio::test]
async fn destructive_cliff_fires_cleanly_after_tier1_obs_prune_when_context_regrows() {
    use open_max_core::types::{ToolCall, ToolCallFunction};
    let mut seeded = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..24 {
        let id = format!("gr_{i}");
        let call = ToolCall {
            id: id.clone(),
            kind: "function".into(),
            function: ToolCallFunction { name: "grep".into(), arguments: format!(r#"{{"pattern":"p{i}","path":"src"}}"#) },
            extra_content: None,
        };
        seeded.push(ChatMessage::assistant(None, Some(vec![call])));
        seeded.push(ChatMessage::tool(id, "x".repeat(16_000)));
    }
    for i in 0..4 {
        let id = format!("t_{i}");
        let call = ToolCall {
            id: id.clone(),
            kind: "function".into(),
            function: ToolCallFunction { name: "bash".into(), arguments: r#"{"command":"echo ok"}"#.into() },
            extra_content: None,
        };
        seeded.push(ChatMessage::assistant(None, Some(vec![call])));
        seeded.push(ChatMessage::tool(id, "ok\n"));
    }

    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let pad = "echo step >> a.txt && printf '%11500s' '' | tr ' ' z";
    let mut replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 96_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 96_000),
        tool_reply("b2", "bash", json!({"command": "echo step-2"}), 96_000),
    ];
    // Tier-1 obs prune fires before req 3 (zero summary ask!). Then 8 rounds regrow context past 80k
    // while obs_cooldown (18) is still active -> destructive LLM cliff fires at req 11!
    for i in 0..8 {
        let pt = if i < 4 { 45_000 } else { 92_000 };
        let cmd = if i == 0 { "echo g0 > a.txt && printf '%11500s' '' | tr ' ' z" } else { pad };
        replies.push(multi_bash(&format!("g{i}"), &[cmd, pad, pad, pad], pt));
    }
    replies.push(text_reply("Notes: destructive cliff after obs prune kept 0xbeef.", 92_000));
    replies.push(text_reply("done", 18_000));

    let (requests, events) = run_seeded("fixture", Some(prices), None, seeded, replies).await;
    assert_eq!(asks(&requests), vec![11], "first cut is zero-LLM Tier-1 obs prune; second cut is destructive cliff at req 11");
    assert_eq!(compacted_count(&events), 2, "1 Tier-1 obs prune + 1 destructive cliff");
    assert!(requests[3].to_string().contains("[grep output elided (~"), "req 3 sent with Tier-1 elided stubs");
    assert!(requests.last().unwrap().to_string().contains("0xbeef"), "destructive cliff handoff notes survive");
}

/// End-to-end zero-reasoning collapse breaker: after initial reasoning, 10
/// consecutive zero-reasoning tool calls emit the reflection harness note via
/// `agent.rs`, and 15 consecutive zero-reasoning calls bypass Tier-1 obs prune
/// to force a tight-tail cliff compaction that evicts the collapsed turns.
#[tokio::test]
async fn zero_reason_collapse_breaker_emits_note_and_forces_tight_cliff_compaction() {
    let reason_call = |id: &str, cmd: &str, rt: u64, pt: usize| -> WireReply {
        let delta = json!({
            "tool_calls": [{
                "index": 0,
                "id": id,
                "type": "function",
                "function": {"name": "bash", "arguments": json!({"command": cmd}).to_string()}
            }]
        });
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":delta,"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":pt,"completion_tokens":20,"completion_tokens_details":{"reasoning_tokens":rt}}}),
        );
        (200, "text/event-stream", body)
    };
    let mut replies = vec![reason_call("r0", "echo step-0", 80, 30_000)];
    for i in 1..=15 {
        replies.push(reason_call(&format!("c{i}"), &format!("echo probe-{i}"), 0, 30_000 + i * 500));
    }
    replies.push(text_reply("Notes: evicted 15 collapsed probe turns.", 38_000));
    replies.push(text_reply("recovered", 6_000));

    let (url, requests) = common::recording_http_script(replies).await;
    let dir = std::env::temp_dir().join(format!("openmax-collapse-cliff-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    sessions::write_atomic(
        &data.join("settings.json"),
        json!({
            "provider": "fixture",
            "model": "glm-5.3-flash",
            "reasoning_effort": "medium",
            "max_tokens": 4096,
            "max_agent_iterations": 40
        })
        .to_string(),
    )
    .unwrap();
    sessions::write_atomic(
        &data.join("providers.json"),
        json!({"providers": {"fixture": {
            "base_url": url,
            "api_key": "fixture-key",
            "models": [{"id": "glm-5.3-flash", "context_tokens": 1_048_576}]
        }}})
        .to_string(),
    )
    .unwrap();
    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = common::drive_turn(&core, &mut rx, &id, &project, "Fix the bug.").await;
    common::close(&core, &id).await;
    let bodies: Vec<Value> = requests.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text.contains("10 tool calls without explicit reasoning or edits"))),
        "reflection note must emit at streak 10"
    );
    assert_eq!(asks(&bodies), vec![16], "collapse cliff summary fires immediately after 15th zero-reason turn");
    assert_eq!(compacted_count(&events), 1);
    let post_msgs = bodies[17]["messages"].as_array().unwrap();
    assert!(
        post_msgs.len() <= 9,
        "tight-tail collapse compaction must evict collapsed turns (kept {} messages)",
        post_msgs.len()
    );
    assert!(bodies[17].to_string().contains("evicted 15 collapsed probe turns"));
}
