#![allow(clippy::disallowed_methods)]
mod common;

use common::{
    chat_sse, chat_sse_tool_delta, drive_turn, parse_bodies, recording_http_script, sse_event,
    tool_call_msg, tool_exchange, TempWorkspace, WireReply,
};
use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::types::{AgentEvent, ChatMessage};
use serde_json::{json, Value};

const WINDOW: usize = 300_000;
const TASK: &str = "Investigate and fix the issue.";
const MILESTONE: &str = "[epoch milestone ";

fn chat_reply(delta: Value, finish: &str, prompt_tokens: usize) -> WireReply {
    chat_sse(&[delta], finish, json!({"prompt_tokens": prompt_tokens, "completion_tokens": 10}))
}

fn tool_reply(id: &str, name: &str, args: Value, prompt_tokens: usize) -> WireReply {
    chat_reply(chat_sse_tool_delta(0, id, name, &args.to_string()), "tool_calls", prompt_tokens)
}

fn reasoned_tool_reply(id: &str, text: &str, thought: &str, name: &str, args: Value, prompt_tokens: usize) -> WireReply {
    chat_reply(
        json!({"content": text, "reasoning_content": thought, "tool_calls": [{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]}),
        "tool_calls",
        prompt_tokens,
    )
}

fn edit_reply(id: &str, path: &str, content: &str, prompt_tokens: usize) -> WireReply {
    tool_reply(id, "write_file", json!({"path": path, "content": content}), prompt_tokens)
}

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    chat_reply(json!({"content": content}), "stop", prompt_tokens)
}

fn error_reply(status: u16, msg: &str) -> WireReply {
    (status, "application/json", json!({"error": {"message": msg}}).to_string())
}

fn seed_exchanges(pairs: usize, payload_chars: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..pairs {
        let id = format!("seed_{i}");
        let mut a = ChatMessage::assistant(None, Some(vec![tool_call_msg(&id, "bash", r#"{"command":"cargo test"}"#)]));
        a.reasoning_content = Some(format!("seed-thought-{i}"));
        messages.push(a);
        messages.push(ChatMessage::tool(id, format!("seed-out-{i}: {}", "x".repeat(payload_chars))));
    }
    messages
}

fn seed_read_exchanges(pairs: usize, payload_chars: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..pairs {
        messages.extend(tool_exchange(
            &format!("rseed_{i}"),
            "read_file",
            &json!({"path": format!("f{i}.txt")}).to_string(),
            format!("1 {}", "r".repeat(payload_chars)),
        ));
    }
    messages
}

struct RunOpts {
    model_id: String,
    window: usize,
    wire_api: Option<&'static str>,
    prices: Option<Value>,
    max_resets: Option<u32>,
    compaction_tokens: Option<usize>,
    reasoning_effort: Option<&'static str>,
    init_git: bool,
}

impl Default for RunOpts {
    fn default() -> Self {
        Self {
            model_id: "fixture-frontier".into(),
            window: WINDOW,
            wire_api: None,
            prices: None,
            max_resets: None,
            compaction_tokens: None,
            reasoning_effort: None,
            init_git: false,
        }
    }
}

async fn run_turn(
    opts: RunOpts,
    files: &[(&str, &str)],
    seeded: Vec<ChatMessage>,
    replies: Vec<WireReply>,
) -> (Vec<Value>, Vec<AgentEvent>, Vec<ChatMessage>, String) {
    let (url, requests) = recording_http_script(replies).await;
    let ws = TempWorkspace::new("eoq");
    for (rel, body) in files {
        ws.write_project(rel, body);
    }
    if opts.init_git {
        ws.init_git();
    }
    let mut settings = json!({"provider": "fixture", "model": opts.model_id, "max_tokens": 4096, "max_agent_iterations": 80});
    if let Some(cap) = opts.max_resets { settings["compaction_max_resets"] = json!(cap); }
    if let Some(ct) = opts.compaction_tokens { settings["compaction_tokens"] = json!(ct); }
    if let Some(eff) = opts.reasoning_effort { settings["reasoning_effort"] = json!(eff); }
    ws.write_settings(settings);

    let mut model = json!({"id": opts.model_id, "context_tokens": opts.window});
    if let Some(prices) = opts.prices { model["prices"] = prices; }
    let mut provider = json!({"base_url": url, "models": [model]});
    if let Some(wire) = opts.wire_api { provider["wire_api"] = json!(wire); }
    ws.write_providers(json!({"providers": {"fixture": provider}}));
    ws.trust(ApprovalMode::Auto);

    let (core, mut rx, id) = ws.core_session();
    assert!(sessions::save_messages(&core, &id, &seeded, &mut 0, true));
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "continue").await;
    let transcript = core.sessions.lock().await[&id].messages.clone();
    let archive = std::fs::read_to_string(core.data_dir.join("sessions").join(format!("{id}.archive.jsonl"))).unwrap_or_default();
    (parse_bodies(&requests), events, transcript, archive)
}

fn compacted_count(events: &[AgentEvent]) -> usize {
    events.iter().filter(|e| matches!(e, AgentEvent::Compacted { .. })).count()
}

fn milestones(msgs: &[ChatMessage]) -> Vec<String> {
    msgs.iter()
        .filter(|m| m.role == "user" && m.content.as_deref().is_some_and(|c| c.starts_with(MILESTONE)))
        .filter_map(|m| m.content.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mega_window_below_112k_takes_zero_proactive_folds_even_after_edits() {
    for (pairs, chars, prompt_tok, label) in [(5, 36_000, 45_000, "45k"), (10, 40_000, 102_000, "100k")] {
        let replies = vec![edit_reply("e1", "work.txt", "updated\n", prompt_tok), text_reply("done", prompt_tok + 1_000)];
        let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seed_exchanges(pairs, chars), replies).await;
        assert_eq!((reqs.len(), compacted_count(&events)), (2, 0), "{label}");
        assert!(milestones(&transcript).is_empty(), "{label}");
    }
    // 1M flat window takes zero proactive folds below its 110k anti-rot EOQ floor (v2026.12.19 caps 1M EOQ at 110k..175k instead of 734k).
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 100_000), text_reply("done", 100_500)];
    let (reqs, events, transcript, _) = run_turn(RunOpts { window: 1_000_000, ..Default::default() }, &[], seed_exchanges(10, 40_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (2, 0), "1m-flat-100k");
    assert!(milestones(&transcript).is_empty(), "1m-flat-100k");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_exploration_unlocks_proactive_epoch_fold_above_eoq_threshold() {
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 208_000),
        text_reply("Findings: scratch exploration summary.", 208_500),
        text_reply("done", 55_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seed_exchanges(24, 34_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downward_token_factor_calibration_prevents_false_fold_when_estimator_overcounts() {
    let replies = vec![edit_reply("e1", "work.txt", "v1\n", 65_000), text_reply("done", 65_500)];
    let (_, _, transcript, _) = run_turn(RunOpts::default(), &[], seed_exchanges(24, 28_000), replies).await;
    assert_eq!(milestones(&transcript).len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_folds_epoch_with_cached_semantic_handoff() {
    let summary = "Changed: work.txt.\nDecisions: xor_key=0x5A.\nFailed: shift-by-3.\nOpen: finish verification.";
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 192_000), text_reply(summary, 192_500), text_reply("done", 55_000)];
    let (reqs, events, transcript, _) = run_turn(RunOpts { reasoning_effort: Some("high"), ..Default::default() }, &[], seed_exchanges(24, 32_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (3, 1));
    assert!(reqs.iter().all(|r| r["reasoning_effort"] == "high"));
    assert!(reqs[1].to_string().contains("write the notes you will continue from"));
    let (r0, r1) = (reqs[0]["messages"].as_array().unwrap(), reqs[1]["messages"].as_array().unwrap());
    assert_eq!(&r1[..r0.len()], r0.as_slice());
    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 1);
    assert!(ms[0].starts_with("[epoch milestone 1 | folded ") && ms[0].contains("Summary:\nChanged: work.txt.\nDecisions: xor_key=0x5A."));
    assert_eq!((transcript[0].role.as_str(), transcript[1].content.as_deref()), ("system", Some(TASK)));
    assert_eq!(reqs[0]["messages"][0], reqs[2]["messages"][0]);
    assert!(reqs.iter().all(|r| !r.to_string().contains("[checkpoint next turn:")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_handoff_falls_back_cleanly_to_deterministic_projection_on_error_or_empty() {
    for (handoff, label) in [(error_reply(400, "handoff refused"), "http-400"), (text_reply("   \n", 194_500), "empty")] {
        let mut seeded = seed_exchanges(16, 36_000);
        seeded.push(ChatMessage::assistant(
            Some("State: fallback gloss preserved from dropped zone.".into()),
            Some(vec![tool_call_msg("gl", "bash", r#"{"command":"true"}"#)]),
        ));
        seeded.push(ChatMessage::tool("gl", "ok"));
        seeded.extend(seed_exchanges(8, 18_000).into_iter().skip(2));

        let replies = vec![edit_reply("e1", "work.txt", "ok\n", 194_000), handoff, text_reply("done", 55_000)];
        let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
        assert_eq!((reqs.len(), compacted_count(&events)), (3, 1), "{label}");
        assert!(events.iter().any(|e| matches!(e, AgentEvent::CompactionSkipped { .. })), "{label}");
        let ms = milestones(&transcript);
        assert_eq!(ms.len(), 1, "{label}");
        assert!(ms[0].starts_with("[epoch milestone 1 | folded ") && ms[0].contains("fallback gloss preserved from dropped zone"), "{label}");
        assert_eq!(transcript.last().and_then(|m| m.content.as_deref()), Some("done"), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_works_with_universal_default_ratio_without_declared_prices() {
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 192_000), text_reply("Changed: work.txt. Open: finish.", 192_500), text_reply("done", 55_000)];
    let (reqs, events, transcript, _) = run_turn(RunOpts { prices: None, ..Default::default() }, &[], seed_exchanges(24, 32_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_epoch_folds_replace_single_slot_milestone_and_archive_prior_losslessly() {
    let mut replies = vec![edit_reply("e1", "work.txt", "v1\n", 192_000), text_reply("Changed: work.txt. Open: epoch 2.", 192_500)];
    for i in 0..15 {
        let cmd = format!("python3 -c \"print('{i}:' + 'y' * 48000)\"");
        replies.push(tool_reply(&format!("r{i}"), "bash", json!({"command": cmd}), 60_000 + i * 14_000));
    }
    replies.extend([
        edit_reply("e2", "work.txt", "v2\n", 265_000),
        text_reply("Changed: work.txt v1+v2. Open: finish.", 265_500),
        tool_reply("v2", "bash", json!({"command": "test -s work.txt"}), 70_000),
        text_reply("all done", 70_500),
    ]);
    let (reqs, events, transcript, archive) = run_turn(RunOpts { window: 350_000, ..Default::default() }, &[], seed_exchanges(24, 32_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (21, 2));
    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 1);
    assert!(ms[0].starts_with("[epoch milestone 1..2 | ") && ms[0].contains("Changed: work.txt v1+v2."), "{}", ms[0]);
    assert!(archive.contains("[epoch milestone 1 | ") && archive.contains("Open: epoch 2."), "prior milestone must be archived losslessly");
    assert!(reqs[18].to_string().contains("prior [epoch milestone] appears above"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_cooldown_blocks_consecutive_folds_within_sixteen_turns() {
    let mut replies = vec![edit_reply("e1", "work.txt", "v1\n", 192_000), text_reply("Changed: work.txt. Open: inspect.", 192_500)];
    for i in 0..12 {
        let cmd = format!("python3 -c \"print('{i}:' + 'a' * 60000)\"");
        replies.push(tool_reply(&format!("r{i}"), "bash", json!({"command": cmd}), 55_000 + i * 15_000));
    }
    replies.push(text_reply("done", 235_000));
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seed_exchanges(24, 32_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (15, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monotonicity_guard_blocks_epoch_fold_when_shrinkage_below_50_percent() {
    let mut seeded = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    seeded.extend(tool_exchange("old", "bash", r#"{"command":"true"}"#, "tiny"));
    for i in 0..5 {
        seeded.extend(tool_exchange(&format!("big_{i}"), "bash", r#"{"command":"true"}"#, "b".repeat(120_000)));
    }
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 152_000), text_reply("done", 152_500)];
    let (_, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!((compacted_count(&events), milestones(&transcript).len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_max_resets_caps_epoch_folds() {
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 182_000), text_reply("done", 182_500)];
    let (_, events, transcript, _) = run_turn(RunOpts { max_resets: Some(0), ..Default::default() }, &[], seed_exchanges(18, 40_000), replies).await;
    assert_eq!((compacted_count(&events), milestones(&transcript).len()), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_above_price_tier_caps_eoq_threshold_before_tier_cliff() {
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 252_000), text_reply("Changed: work.txt. Open: finish.", 252_500), text_reply("done", 65_000)];
    let opts = RunOpts { window: 1_000_000, prices: Some(json!({"input": 5.0, "cached_input": 0.25, "output": 15.0, "long_above": 272_000})), ..Default::default() };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seed_read_exchanges(25, 40_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_window_32k_uses_classic_notes_ask_instead_of_epoch_fold() {
    let replies = vec![text_reply("Changed: none. Open: finish.", 30_000), text_reply("done", 10_000)];
    let (reqs, events, transcript, _) = run_turn(RunOpts { window: 32_768, ..Default::default() }, &[], seed_exchanges(10, 14_000), replies).await;
    assert_eq!(compacted_count(&events), 1);
    assert!(reqs[0].to_string().contains("write the notes you will continue from"));
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_compaction_tokens_uses_classic_notes_ask_override() {
    let replies = vec![text_reply("Changed: none. Open: done.", 46_000), text_reply("done", 12_000)];
    let opts = RunOpts { window: 200_000, compaction_tokens: Some(40_000), ..Default::default() };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seed_exchanges(10, 18_000), replies).await;
    assert_eq!(compacted_count(&events), 1);
    assert!(reqs[0].to_string().contains("write the notes you will continue from"));
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_preserves_eight_exchange_tail_reasoning_verbatim_on_deepseek() {
    let replies = vec![
        reasoned_tool_reply("live1", "", "live-thought-1", "write_file", json!({"path": "work.txt", "content": "ok\n"}), 182_000),
        text_reply("Changed: work.txt. Open: verify.", 182_500),
        text_reply("done", 55_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts { model_id: "deepseek-reasoner".into(), ..Default::default() }, &[], seed_exchanges(24, 30_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
    let tail: Vec<&Value> = reqs[2]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").collect();
    assert_eq!(tail.len(), 8);
    assert_eq!(tail[0]["tool_calls"][0]["id"], "seed_17");
    assert_eq!(tail[7]["reasoning_content"], "live-thought-1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_works_on_responses_wire_preserving_tier0_and_milestone() {
    let resp = |id: &str, output: Value, in_tok: usize, out_tok: usize| -> WireReply {
        (200, "text/event-stream", sse_event(json!({"type":"response.completed","response":{"id":id,"status":"completed","output":output,"usage":{"input_tokens":in_tok,"output_tokens":out_tok}}})))
    };
    let replies = vec![
        resp("r1", json!([{"type":"function_call","call_id":"rc1","name":"write_file","arguments":r#"{"path":"work.txt","content":"ok\n"}"#}]), 182_000, 10),
        resp("r_notes", json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Changed: work.txt. Open: verify."}]}]), 182_500, 12),
        resp("r2", json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]), 65_000, 5),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts { wire_api: Some("responses"), ..Default::default() }, &[], seed_exchanges(24, 30_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
    assert!(reqs[1].to_string().contains("write the notes you will continue from"));
    let r2 = reqs[2].to_string();
    assert!(r2.contains("[epoch milestone 1 ") && r2.contains("Changed: work.txt. Open: verify."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_marks_anthropic_milestone_cache_control_ephemeral_breakpoint() {
    let start = sse_event(json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":182000,"output_tokens":0}}}));
    let ant_tool = (
        200,
        "text/event-stream",
        start.clone()
            + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"ac1","name":"write_file","input":{}}}))
            + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"work.txt","content":"ok\n"}"#}}))
            + &sse_event(json!({"type":"content_block_stop","index":0}))
            + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}))
            + &sse_event(json!({"type":"message_stop"})),
    );
    let ant_text = |text: &str| {
        (
            200,
            "text/event-stream",
            start.clone()
                + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))
                + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}))
                + &sse_event(json!({"type":"content_block_stop","index":0}))
                + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}))
                + &sse_event(json!({"type":"message_stop"})),
        )
    };
    let opts = RunOpts { model_id: "claude-sonnet-4-5".into(), wire_api: Some("anthropic"), ..Default::default() };
    let (reqs, events, _, _) = run_turn(opts, &[], seed_exchanges(24, 30_000), vec![ant_tool, ant_text("Changed: work.txt. Open: verify."), ant_text("done")]).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (3, 1));
    assert_eq!(reqs[2].to_string().matches("cache_control").count(), 3);
    let ms_block = reqs[2]["messages"][0]["content"].as_array().unwrap().iter().find(|b| b["text"].as_str().is_some_and(|t| t.starts_with(MILESTONE))).unwrap();
    assert_eq!(ms_block["cache_control"], json!({"type": "ephemeral"}));
    assert!(ms_block["text"].as_str().unwrap().contains("Changed: work.txt. Open: verify."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_projection_captures_git_status_diff_stat_and_last_failed_bash_tail() {
    let mut seeded = seed_exchanges(16, 36_000);
    seeded.push(ChatMessage::assistant(
        Some("State: parser bug localized to line 42.".into()),
        Some(vec![tool_call_msg("bf", "bash", r#"{"command":"cargo test"}"#)]),
    ));
    seeded.push(ChatMessage::tool("bf", "Error: exit code 101\ntest parser::edge ... FAILED\nassertion failed: left == right"));
    seeded.extend(seed_exchanges(7, 20_000).into_iter().skip(2));

    let replies = vec![
        tool_reply("e1", "edit_file", json!({"path": "app.rs", "old_string": "v1", "new_string": "v2"}), 194_000),
        text_reply("", 194_500),
        tool_reply("ok", "bash", json!({"command": "test -s app.rs"}), 26_000),
        text_reply("done", 26_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts { init_git: true, ..Default::default() }, &[("app.rs", "fn main() { /* v1 */ }\n")], seeded, replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (4, 1));
    let ms = &milestones(&transcript)[0];
    assert!(ms.contains("app.rs") && ms.contains("Active diff:\n+++ b/app.rs") && ms.contains("@@ ") && ms.contains("+fn main() { /* v2 */ }"), "{ms}");
    assert!(ms.contains("parser bug localized to line 42") && ms.contains("`cargo test` -> exit code 101") && ms.contains("assertion failed: left == right"), "{ms}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_projection_falls_back_to_edited_paths_in_non_git_workspace() {
    let mut seeded = seed_exchanges(16, 36_000);
    seeded.extend(tool_exchange("ew", "write_file", r#"{"path":"notes.txt","content":"hi"}"#, "wrote notes.txt"));
    seeded.extend(seed_exchanges(8, 18_000).into_iter().skip(2));
    let replies = vec![edit_reply("e1", "other.txt", "ok\n", 194_000), text_reply("Changed: notes.txt, other.txt.", 194_500), text_reply("done", 26_000)];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (3, 1));
    let ms = &milestones(&transcript)[0];
    assert!(ms.contains("Workspace (modified): notes.txt") && !ms.contains("Active diff:"), "{ms}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_cache_clears_archived_reads_and_preserves_fresh_tail_reads_across_epoch_fold() {
    let big = "line of context payload for tail floor verification\n".repeat(1_800);
    let mut replies = vec![
        tool_reply("r_old", "read_file", json!({"path": "old_memo.txt"}), 150_000),
        tool_reply("pad_big1", "read_file", json!({"path": "big.txt", "offset": 1, "limit": 550}), 152_000),
        tool_reply("pad_big2", "read_file", json!({"path": "big.txt", "offset": 551, "limit": 550}), 154_000),
        tool_reply("pad_big3", "read_file", json!({"path": "big.txt", "offset": 1101, "limit": 550}), 156_000),
    ];
    for i in 0..3 {
        replies.push(tool_reply(&format!("pad_{i}"), "bash", json!({"command": format!("echo pad-{i}")}), 158_000 + i * 2_000));
    }
    replies.extend([
        tool_reply("r_tail", "read_file", json!({"path": "tail_memo.txt"}), 170_000),
        edit_reply("e1", "work.txt", "ok\n", 215_000),
        text_reply("Read: old_memo.txt, tail_memo.txt. Open: reread both.", 215_500),
        tool_reply("r_old_2", "read_file", json!({"path": "old_memo.txt"}), 65_000),
        tool_reply("r_tail_2", "read_file", json!({"path": "tail_memo.txt"}), 65_500),
        text_reply("done", 66_000),
    ]);
    let (_, events, transcript, _) = run_turn(
        RunOpts::default(),
        &[("old_memo.txt", "archived line\n"), ("tail_memo.txt", "tail line\n"), ("big.txt", &big)],
        seed_exchanges(18, 34_000),
        replies,
    ).await;
    assert_eq!(milestones(&transcript).len(), 1);
    assert!(compacted_count(&events) >= 1);
    let r_old_2 = transcript.iter().find(|m| m.tool_call_id.as_deref() == Some("r_old_2")).unwrap().content.as_deref().unwrap();
    assert!(r_old_2.contains("archived line") && !r_old_2.contains("[unchanged:"), "{r_old_2}");
    let r_tail_2 = transcript.iter().find(|m| m.tool_call_id.as_deref() == Some("r_tail_2")).unwrap().content.as_deref().unwrap();
    assert!(r_tail_2.contains("[unchanged: tail_memo.txt"), "{r_tail_2}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_archives_dropped_exchanges_losslessly_and_names_recall_archive() {
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 182_000), text_reply("Changed: work.txt.", 182_500), text_reply("done", 65_000)];
    let (reqs, events, transcript, archive) = run_turn(RunOpts::default(), &[], seed_exchanges(24, 30_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events)), (3, 1));
    assert!(milestones(&transcript)[0].contains("openmax --recall"));
    assert!(archive.contains("seed-out-0:") && archive.contains("seed-thought-0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lean_eoq_curve_folds_both_r5_and_r10_cleanly_at_170k_past_cooldown() {
    // At 110k (below 170k EOQ fold), zero-LLM obs_prune may prune stale test outputs, but zero epoch_fold milestones fire.
    let (_, _, tr0, _) = run_turn(RunOpts::default(), &[], seed_exchanges(24, 18_000), vec![edit_reply("e0", "work.txt", "ok\n", 110_000), text_reply("done", 110_500)]).await;
    assert_eq!(milestones(&tr0).len(), 0);

    let seeded = seed_exchanges(24, 28_000);
    for (prices, label) in [
        (json!({"input": 1.0, "cached_input": 0.2, "output": 3.0}), "r=5"),
        (json!({"input": 2.5, "cached_input": 0.25, "output": 10.0}), "r=10"),
    ] {
        let replies = vec![edit_reply("e1", "work.txt", "ok\n", 172_000), text_reply("Changed: work.txt.", 172_500), text_reply("done", 55_000)];
        let (reqs, ev, tr, _) = run_turn(RunOpts { prices: Some(prices), ..Default::default() }, &[], seeded.clone(), replies).await;
        assert_eq!((reqs.len(), compacted_count(&ev), milestones(&tr).len()), (3, 1, 1), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_verify_clean_state_suppresses_late_eoq_fold_until_1_5x_threshold() {
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 110_000),
        tool_reply("v1", "bash", json!({"command": "test -s work.txt"}), 156_000),
        text_reply("done", 156_500),
    ];
    let (reqs, _, tr, _) = run_turn(RunOpts::default(), &[], seed_exchanges(26, 24_000), replies).await;
    assert_eq!((reqs.len(), milestones(&tr).len()), (3, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_floored_tail_retains_working_context_past_five_tiny_edit_exchanges() {
    let mut seeded = seed_exchanges(18, 40_000);
    for i in 0..8 {
        seeded.extend(tool_exchange(
            &format!("tiny_{i}"),
            "edit_file",
            r#"{"path":"work.txt","old_string":"a","new_string":"b"}"#,
            format!("edit-ack-{i}: {}", "e".repeat(5_000)),
        ));
    }
    let replies = vec![edit_reply("live_e1", "work.txt", "ok\n", 192_000), text_reply("Changed: work.txt.", 192_500), text_reply("done", 14_000)];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
    assert!(reqs[2]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "assistant").count() > 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_single_slot_fold_two_places_breakpoint_on_merged_milestone() {
    let start = sse_event(json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5","usage":{"input_tokens":192_000,"output_tokens":1}}}));
    let ant_tool = (
        200,
        "text/event-stream",
        start.clone()
            + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a1","name":"write_file","input":{}}}))
            + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"w.txt","content":"ok\n"}"#}}))
            + &sse_event(json!({"type":"content_block_stop","index":0}))
            + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}))
            + &sse_event(json!({"type":"message_stop"})),
    );
    let ant_text = |text: &str| {
        (
            200,
            "text/event-stream",
            start.clone()
                + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))
                + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}))
                + &sse_event(json!({"type":"content_block_stop","index":0}))
                + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}))
                + &sse_event(json!({"type":"message_stop"})),
        )
    };
    let mut seeded = vec![
        ChatMessage::system("sys"),
        ChatMessage::user(TASK),
        ChatMessage { harness_note: true, ..ChatMessage::user("[epoch milestone 1 | folded 20 msgs (~120000 tok)]\nSummary:\nPrior epoch 1 state.\nArchive: old.jsonl") },
    ];
    seeded.extend(seed_exchanges(24, 30_000).into_iter().skip(2));
    let opts = RunOpts { model_id: "claude-sonnet-4-5".into(), wire_api: Some("anthropic"), ..Default::default() };
    let (reqs, events, transcript, archive) = run_turn(
        opts,
        &[],
        seeded,
        vec![ant_tool, ant_text("Merged epoch 1..2 state."), ant_text("done")],
    ).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));
    assert!(milestones(&transcript)[0].starts_with("[epoch milestone 1..2 | folded "));
    assert!(archive.contains("Prior epoch 1 state."));
    let ms_block = reqs[2]["messages"][0]["content"].as_array().unwrap().iter().find(|b| b["text"].as_str().is_some_and(|t| t.starts_with("[epoch milestone 1..2 "))).unwrap();
    assert_eq!(ms_block["cache_control"], json!({"type": "ephemeral"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gpt6_without_declared_prices_shields_272k_tariff_cliff_via_prune_and_fold() {
    // 1. Without declared prices, gpt-6-luna auto-detects the 272k tariff cliff and folds unprunable unique reads before 272k.
    let replies = vec![edit_reply("e1", "work.txt", "ok\n", 252_000), text_reply("Changed: work.txt. Open: finish.", 252_500), text_reply("done", 65_000)];
    let opts = RunOpts { model_id: "gpt-6-luna".into(), window: 1_000_000, prices: None, ..Default::default() };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seed_read_exchanges(25, 40_000), replies).await;
    assert_eq!((reqs.len(), compacted_count(&events), milestones(&transcript).len()), (3, 1, 1));

    // 2. With stale bash/grep observations on gpt-6.2-sol (no declared prices), cliff shield prunes proactively at 0 LLM cost before 272k.
    let mut seeded = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..25 {
        seeded.extend(tool_exchange(&format!("s{i}"), "bash", r#"{"command":"pnpm test"}"#, format!("ok-{i} {}", "x".repeat(40_000))));
    }
    let replies2 = vec![edit_reply("e1", "work.txt", "ok\n", 246_000), text_reply("done", 160_000)];
    let opts2 = RunOpts { model_id: "gpt-6.2-sol".into(), window: 1_000_000, prices: None, ..Default::default() };
    let (reqs2, events2, transcript2, _) = run_turn(opts2, &[], seeded, replies2).await;
    assert_eq!((reqs2.len(), compacted_count(&events2), milestones(&transcript2).len()), (2, 1, 0));
    assert!(transcript2.iter().any(|m| m.content.as_deref().is_some_and(|c| c.starts_with("[pruned: bash "))));
}
