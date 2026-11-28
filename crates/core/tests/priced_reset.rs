//! Priced cliff compaction: a model entry declaring `prices` runs zero-LLM
//! deterministic cliff compaction after a workspace edit once accumulated
//! cached-input rent pays for the reset, respects `compaction_max_resets`, and
//! never changes behavior when `prices` is unset.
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

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    reply(json!({"content":content}), "stop", prompt_tokens)
}

/// ~24,000 estimated tokens of earlier work, none of it file reads.
fn seed() -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for _ in 0..12 {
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
    run_with_model("fixture", prices, max_resets, replies).await
}

async fn run_with_model(
    model_id: &str,
    prices: Option<Value>,
    max_resets: Option<u32>,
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
        "max_agent_iterations": 12
    });
    if let Some(cap) = max_resets {
        settings["compaction_max_resets"] = json!(cap);
    }
    sessions::write_atomic(&data.join("settings.json"), settings.to_string()).unwrap();
    let mut model = json!({"id": model_id, "context_tokens": WINDOW});
    if let Some(prices) = prices {
        model["prices"] = prices;
    }
    let providers = json!({"providers": {"fixture": {"base_url": url, "api_key": "fixture-key", "models": [model]}}});
    sessions::write_atomic(&data.join("providers.json"), providers.to_string()).unwrap();
    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    sessions::write_atomic(&project.join("a.txt"), "old-value\n").unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    assert!(sessions::save_messages(&core, &id, &seed(), &mut 0, true));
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

/// After an edit, once cached-input rent exceeds the rebuild cost, zero-LLM
/// cliff compaction fires with no notes ask on the wire and leaves a compact
/// skeleton carrying the edited path, bash result, and original task.
#[tokio::test]
async fn declared_prices_trigger_zero_llm_cliff_after_edit() {
    let prices = json!({"input": 0.25, "cached_input": 0.03, "output": 0.0, "cache_write": 0.25});
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 28_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77"}), 28_000),
        tool_reply("b2", "bash", json!({"command": "printf '%26000s' '' | tr ' ' z"}), 35_000),
        tool_reply("b3", "bash", json!({"command": "printf '%26000s' '' | tr ' ' y"}), 42_000),
        text_reply("cedar-86", 9_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new(), "zero-LLM cliff must not send a notes ask");
    assert_eq!(requests.len(), 5, "no extra notes round-trip");
    assert_eq!(compacted_count(&events), 1, "one cliff compaction event");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::CompactionSkipped { .. })));
    let last = requests.last().unwrap().to_string();
    assert!(last.contains(TASK), "original task survives");
    assert!(last.contains("Modified files: a.txt"), "skeleton names modified file: {last}");
    assert!(last.contains("edit_file(a.txt)"), "skeleton records edit: {last}");
    assert!(last.contains("check-ok-77"), "skeleton records bash output: {last}");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}

/// Before any workspace edit, priced cliff never triggers even when rent far
/// exceeds rebuild cost.
#[tokio::test]
async fn priced_cliff_never_triggers_before_workspace_edit() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        tool_reply("l1", "list_dir", json!({"path": "."}), 30_000),
        tool_reply("l2", "list_dir", json!({"path": "."}), 30_000),
        tool_reply("l3", "list_dir", json!({"path": "."}), 30_000),
        text_reply("done", 30_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 4);
    assert_eq!(compacted_count(&events), 0, "no compaction before edit");
    assert!(!requests.last().unwrap().to_string().contains("[context note:"));
}

/// `compaction_max_resets` disables priced cliff at 0 and caps it at 1.
#[tokio::test]
async fn compaction_max_resets_caps_or_disables_priced_cliff() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies_zero = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 30_000),
        tool_reply("b1", "bash", json!({"command": "echo step-1"}), 30_000),
        text_reply("done", 30_000),
    ];
    let (requests, events) = run(Some(prices.clone()), Some(0), replies_zero).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(compacted_count(&events), 0, "max_resets=0 disables priced cliff");

    let replies_one = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 30_000),
        tool_reply("b1", "bash", json!({"command": "printf '%16000s' '' | tr ' ' a"}), 30_000),
        tool_reply("b2", "bash", json!({"command": "printf '%16000s' '' | tr ' ' b"}), 30_000),
        tool_reply("b3", "bash", json!({"command": "printf '%16000s' '' | tr ' ' c"}), 30_000),
        tool_reply("b4", "bash", json!({"command": "printf '%16000s' '' | tr ' ' d"}), 30_000),
        text_reply("done", 30_000),
    ];
    let (requests, events) = run(Some(prices.clone()), Some(1), replies_one.clone()).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 6);
    assert_eq!(compacted_count(&events), 1, "max_resets=1 caps priced cliff at 1");

    let (requests, events) = run(Some(prices), None, replies_one).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 6);
    assert_eq!(compacted_count(&events), 2, "unset compaction_max_resets defaults to 2");
}

/// Without declared `prices`, the same turn runs unchanged with no compaction.
#[tokio::test]
async fn without_declared_prices_the_turn_makes_the_requests_it_made() {
    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 28_000),
        tool_reply("b1", "bash", json!({"command": "echo check-ok-77"}), 28_000),
        tool_reply("b2", "bash", json!({"command": "printf '%14000s' '' | tr ' ' z"}), 32_000),
        tool_reply("b3", "bash", json!({"command": "printf '%14000s' '' | tr ' ' y"}), 36_000),
        text_reply("cedar-86", 36_000),
    ];
    let (requests, events) = run(None, None, replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 5);
    assert_eq!(compacted_count(&events), 0);
}

/// Pre-edit cut-reply continuations accrue zero rent, so edit #1 never fires a
/// premature cliff; only post-edit rent triggers the cliff on a later request.
#[tokio::test]
async fn pre_edit_cut_replies_accrue_zero_rent_and_do_not_cliff_on_first_edit() {
    let prices = json!({"input": 0.05, "cached_input": 0.03, "output": 0.0, "cache_write": 0.05});
    let replies = vec![
        reply(json!({"reasoning_content": "thinking-1"}), "length", 30_000),
        reply(json!({"reasoning_content": "thinking-2"}), "length", 32_000),
        tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 34_000),
        tool_reply("b1", "bash", json!({"command": "echo after-edit-1"}), 34_000),
        text_reply("done", 9_000),
    ];
    let (requests, events) = run(Some(prices), None, replies).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 5);
    assert!(!requests[3].to_string().contains("[context note:"), "must not cliff immediately after edit #1");
    assert!(requests[4].to_string().contains("[context note:"), "cliff fires once post-edit rent accrues");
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
            tool_reply("e1", "edit_file", json!({"path": "a.txt", "edits": [{"old_string": "old-value", "new_string": "new-value"}]}), 28_000),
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
                28_000,
            ),
            text_reply("done", 8_000),
        ]
    };

    let (requests, events) = run_with_model("fixture", Some(prices.clone()), None, make_replies()).await;
    assert_eq!(asks(&requests), Vec::<usize>::new());
    assert_eq!(requests.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    let after = events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
    assert!(after < 10_000, "non-DeepSeek cliff must strip kept-tail reasoning: tokens_after={after}");
    assert!(!requests[2].to_string().contains("reasoning_content"), "wire tail must omit stripped reasoning");

    let (ds_requests, ds_events) = run_with_model("deepseek-ai/DeepSeek-V4.1-Flash", Some(prices), None, make_replies()).await;
    assert_eq!(asks(&ds_requests), Vec::<usize>::new());
    assert_eq!(ds_requests.len(), 3);
    assert_eq!(compacted_count(&ds_events), 1);
    let ds_after = ds_events.iter().find_map(|e| match e { AgentEvent::Compacted { tokens_after, .. } => Some(*tokens_after), _ => None }).unwrap();
    assert!(ds_after > 15_000, "DeepSeek cliff must keep tail reasoning: tokens_after={ds_after}");
    assert!(ds_requests[2].to_string().contains("reasoning_content"), "DeepSeek wire tail must preserve reasoning_content");
}
