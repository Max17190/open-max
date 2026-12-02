//! Monotonic Two-Tier EOQ Epoch Ledger & Deterministic `WorkspaceProjection`
//! end-to-end integration tests across ChatCompletions, Responses, and Anthropic.
mod common;

use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, ChatMessage, ToolCall, ToolCallFunction};
use serde_json::{json, Value};

const WINDOW: usize = 200_000;
const TASK: &str = "Investigate and fix the issue.";
const MILESTONE: &str = "[epoch milestone ";
const GLOSS_CUE: &str = "[checkpoint next turn: include a 2-3 line state/hypothesis summary alongside your next tool call]";

type WireReply = (u16, &'static str, String);

fn chat_reply(delta: Value, finish: &str, prompt_tokens: usize) -> WireReply {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"delta":delta,"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":finish}]}),
        json!({"choices":[],"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":10}}),
    );
    (200, "text/event-stream", body)
}

fn tool_reply(id: &str, name: &str, args: Value, prompt_tokens: usize) -> WireReply {
    let call = json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]});
    chat_reply(call, "tool_calls", prompt_tokens)
}

fn reasoned_tool_reply(
    id: &str,
    text: &str,
    thought: &str,
    name: &str,
    args: Value,
    prompt_tokens: usize,
) -> WireReply {
    let call = json!({
        "content": text,
        "reasoning_content": thought,
        "tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]
    });
    chat_reply(call, "tool_calls", prompt_tokens)
}

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    chat_reply(json!({"content": content}), "stop", prompt_tokens)
}

fn seed_exchanges(pairs: usize, payload_chars: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..pairs {
        let id = format!("seed_{i}");
        let mut a = ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "bash".into(),
                    arguments: r#"{"command":"echo step"}"#.into(),
                },
                extra_content: None,
            }]),
        );
        a.reasoning_content = Some(format!("seed-thought-{i}"));
        messages.push(a);
        messages.push(ChatMessage::tool(
            id,
            format!("seed-out-{i}: {}", "x".repeat(payload_chars)),
        ));
    }
    messages
}

fn seed_read_exchanges(pairs: usize, payload_chars: usize) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    for i in 0..pairs {
        let id = format!("rseed_{i}");
        messages.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "read_file".into(),
                    arguments: json!({"path": format!("f{i}.txt")}).to_string(),
                },
                extra_content: None,
            }]),
        ));
        messages.push(ChatMessage::tool(
            id,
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
    let (url, requests) = common::recording_http_script(replies).await;
    let dir = std::env::temp_dir().join(format!("omx-eoq-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    for (rel, body) in files {
        let p = project.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        sessions::write_atomic(&p, body.as_bytes()).unwrap();
    }
    if opts.init_git {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&project)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());
    }
    let mut settings = json!({
        "provider": "fixture",
        "model": opts.model_id,
        "max_tokens": 4096,
        "max_agent_iterations": 40
    });
    if let Some(cap) = opts.max_resets {
        settings["compaction_max_resets"] = json!(cap);
    }
    if let Some(ct) = opts.compaction_tokens {
        settings["compaction_tokens"] = json!(ct);
    }
    sessions::write_atomic(&data.join("settings.json"), settings.to_string()).unwrap();
    let mut model = json!({"id": opts.model_id, "context_tokens": opts.window});
    if let Some(prices) = opts.prices {
        model["prices"] = prices;
    }
    let mut provider = json!({"base_url": url, "models": [model]});
    if let Some(wire) = opts.wire_api {
        provider["wire_api"] = json!(wire);
    }
    sessions::write_atomic(
        &data.join("providers.json"),
        json!({"providers": {"fixture": provider}}).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    open_max_core::trust::grant_trust(&core.data_dir, &project, ApprovalMode::Auto).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    assert!(sessions::save_messages(&core, &id, &seeded, &mut 0, true));
    let events = common::drive_turn(&core, &mut rx, &id, &project, "continue").await;
    let transcript = core.sessions.lock().await[&id].messages.clone();
    let archive_path = core
        .data_dir
        .join("sessions")
        .join(format!("{id}.archive.jsonl"));
    let archive = std::fs::read_to_string(&archive_path).unwrap_or_default();
    let recorded: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let _ = std::fs::remove_dir_all(dir);
    (recorded, events, transcript, archive)
}

fn compacted_count(events: &[AgentEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Compacted { .. }))
        .count()
}

fn milestones(msgs: &[ChatMessage]) -> Vec<String> {
    msgs.iter()
        .filter(|m| {
            m.role == "user"
                && m.content
                    .as_deref()
                    .is_some_and(|c| c.starts_with(MILESTONE))
        })
        .filter_map(|m| m.content.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_folds_epoch_deterministically_with_zero_llm_calls() {
    // 10 exchanges * ~16k chars (~4k tok) = ~40k tok > C* (~32k), shrinkage = 80% >= 50%.
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 42_000),
        text_reply("done", 10_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    // Zero extra LLM requests for compaction: exactly 2 model calls (tool + stop).
    assert_eq!(
        reqs.len(),
        2,
        "deterministic zero-LLM fold sends no NOTES_ASK request"
    );
    assert!(!reqs.iter().any(|r| r
        .to_string()
        .contains("write the notes you will continue from")));
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 1);
    assert!(
        ms[0].starts_with("[epoch milestone 1 | folded "),
        "{}",
        ms[0]
    );
    assert_eq!(transcript[0].role, "system");
    assert_eq!(
        reqs[0]["messages"][0], reqs[1]["messages"][0],
        "Tier-0 system prompt unchanged across fold"
    );
    assert_eq!(transcript[1].content.as_deref(), Some(TASK));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_works_with_universal_default_ratio_without_declared_prices() {
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 42_000),
        text_reply("done", 10_000),
    ];
    let (reqs, events, transcript, _) = run_turn(
        RunOpts {
            prices: None,
            ..Default::default()
        },
        &[],
        seeded,
        replies,
    )
    .await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_epoch_folds_append_immutable_milestones_preserving_prior_milestone_bytes() {
    let seeded = seed_exchanges(10, 16_000);
    let mut replies = vec![tool_reply("e1", "bash", json!({"command": "true"}), 42_000)];
    // Fold 1 happens before request 2. Run 8 tool rounds emitting ~20k chars (~5k tok) each
    // so Tier 2 regrows > C* and cooldown (8 turns) elapses before Fold 2!
    let big_cmd = "python3 -c \"print('y' * 20000)\"";
    for i in 0..8 {
        replies.push(tool_reply(
            &format!("r{i}"),
            "bash",
            json!({"command": big_cmd}),
            15_000 + i * 5_000,
        ));
    }
    replies.push(text_reply("all done", 12_000));
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(
        reqs.len(),
        10,
        "zero extra LLM calls across two epoch folds"
    );
    assert_eq!(compacted_count(&events), 2, "two deterministic epoch folds");

    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 2, "two append-only milestones: {ms:?}");
    assert!(ms[0].starts_with("[epoch milestone 1 "));
    assert!(ms[1].starts_with("[epoch milestone 2 "));
    // Verify Milestone 1 sent on request 2 is byte-for-byte identical to Milestone 1 on the final request!
    let m1_on_req2 = reqs[1]["messages"][2]["content"].as_str().unwrap();
    let m1_on_last = reqs.last().unwrap()["messages"][2]["content"]
        .as_str()
        .unwrap();
    assert_eq!(
        m1_on_req2, m1_on_last,
        "Milestone 1 must remain byte-for-byte immutable across Epoch 2!"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn piggybacked_gloss_cue_fires_at_85_percent_and_harvests_model_summary_into_milestone() {
    // 8 exchanges * ~14.4k chars (~3.6k tok) = ~29k tok (>= 0.85 * 32k = 27.2k, < 32k).
    let seeded = seed_exchanges(8, 14_400);
    let replies = vec![
        // Round 1: pushes Tier 2 to ~29.5k -> >= 0.85 * C*, appends GLOSS_CUE to tool result!
        tool_reply("c1", "bash", json!({"command": "echo small"}), 29_500),
        // Round 2: model sees cue and includes 2-line summary alongside tool call that pushes > 32k!
        reasoned_tool_reply(
            "c2",
            "State: parser bug localized to line 42.\nHypothesis: missing delimiter check.",
            "thinking about line 42",
            "bash",
            json!({"command": "python3 -c \"print('z' * 20000)\""}),
            35_000,
        ),
        // Fold fires before request 3!
        text_reply("done", 12_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3, "zero extra LLM calls for piggybacked gloss");
    assert!(
        reqs[1].to_string().contains(GLOSS_CUE),
        "cue appended once at >=85% C*"
    );
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 1);
    assert!(
        ms[0].contains("parser bug localized to line 42"),
        "gloss harvested into milestone: {}",
        ms[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_cooldown_blocks_consecutive_folds_within_eight_turns() {
    let seeded = seed_exchanges(10, 16_000);
    let big_cmd = "python3 -c \"print('a' * 40000)\"";
    let mut replies = vec![tool_reply("e1", "bash", json!({"command": "true"}), 42_000)];
    // Only 5 rounds after Fold 1 (< 8 cooldown) even though Tier 2 regrows > 50k.
    for i in 0..5 {
        replies.push(tool_reply(
            &format!("r{i}"),
            "bash",
            json!({"command": big_cmd}),
            20_000 + i * 10_000,
        ));
    }
    replies.push(text_reply("done", 60_000));
    let (_, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(
        compacted_count(&events),
        1,
        "second fold blocked during 8-turn cooldown"
    );
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monotonicity_guard_blocks_epoch_fold_when_shrinkage_below_50_percent() {
    // 1 tiny old exchange + 2 giant tail exchanges (~36k tok total, tail is >90% of Tier 2).
    let mut seeded = vec![ChatMessage::system("Rules."), ChatMessage::user(TASK)];
    seeded.push(ChatMessage::assistant(
        None,
        Some(vec![ToolCall {
            id: "old".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "bash".into(),
                arguments: r#"{"command":"true"}"#.into(),
            },
            extra_content: None,
        }]),
    ));
    seeded.push(ChatMessage::tool("old", "tiny"));
    for i in 0..2 {
        let id = format!("big_{i}");
        seeded.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "bash".into(),
                    arguments: r#"{"command":"true"}"#.into(),
                },
                extra_content: None,
            }]),
        ));
        seeded.push(ChatMessage::tool(id, "b".repeat(72_000)));
    }
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 38_000),
        text_reply("done", 38_000),
    ];
    let (_, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(
        compacted_count(&events),
        0,
        "monotonicity guard blocks <50% shrinkage fold"
    );
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_max_resets_caps_epoch_folds() {
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 42_000),
        text_reply("done", 42_000),
    ];
    let (_, events, transcript, _) = run_turn(
        RunOpts {
            max_resets: Some(0),
            ..Default::default()
        },
        &[],
        seeded,
        replies,
    )
    .await;
    assert_eq!(
        compacted_count(&events),
        0,
        "compaction_max_resets=0 disables epoch folds"
    );
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_above_price_tier_caps_eoq_threshold_before_tier_cliff() {
    // Declare long_above=56_000 => C* <= 56_000 - 24_000 = 32_000 even with high reads/cache ratio.
    let seeded = seed_read_exchanges(10, 15_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 38_000),
        text_reply("done", 12_000),
    ];
    let opts = RunOpts {
        prices: Some(
            json!({"input": 5.0, "cached_input": 0.25, "output": 15.0, "long_above": 56_000}),
        ),
        ..Default::default()
    };
    let (_, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(
        compacted_count(&events),
        1,
        "folds before crossing long_above tier"
    );
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_window_32k_uses_classic_notes_ask_instead_of_epoch_fold() {
    // On <= 32_768 windows, EOQ Epoch Ledger stays off; classic NOTES_ASK runs on overflow.
    let seeded = seed_exchanges(10, 14_000);
    let replies = vec![
        text_reply("Changed: none. Open: finish.", 30_000), // NOTES_ASK reply
        text_reply("done", 10_000),
    ];
    let opts = RunOpts {
        window: 32_768,
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(compacted_count(&events), 1);
    assert!(
        reqs[0]
            .to_string()
            .contains("write the notes you will continue from"),
        "small window uses classic NOTES_ASK"
    );
    assert!(
        milestones(&transcript).is_empty(),
        "small window never emits Tier-1 milestones"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_compaction_tokens_uses_classic_notes_ask_override() {
    let seeded = seed_exchanges(10, 18_000);
    let replies = vec![
        text_reply("Changed: none. Open: done.", 46_000), // NOTES_ASK reply
        text_reply("done", 12_000),
    ];
    let opts = RunOpts {
        compaction_tokens: Some(40_000),
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(compacted_count(&events), 1);
    assert!(reqs[0]
        .to_string()
        .contains("write the notes you will continue from"));
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_preserves_tail_reasoning_verbatim_on_deepseek_without_blacklists() {
    // DeepSeek and all ChatCompletions models keep W=2 tail reasoning verbatim after Milestone fold.
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        reasoned_tool_reply(
            "live1",
            "",
            "live-thought-1",
            "bash",
            json!({"command": "true"}),
            42_000,
        ),
        text_reply("done", 12_000),
    ];
    let opts = RunOpts {
        model_id: "deepseek-reasoner".into(),
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
    let second_msgs = reqs[1]["messages"].as_array().unwrap();
    let live_assistant = second_msgs
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(
        live_assistant["reasoning_content"], "live-thought-1",
        "W=2 tail reasoning preserved verbatim on DeepSeek"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_works_on_responses_wire_preserving_tier0_and_milestone() {
    let resp_tool = (
        200u16,
        "text/event-stream",
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "r1",
                    "status": "completed",
                    "output": [{"type": "function_call", "call_id": "rc1", "name": "bash", "arguments": r#"{"command":"true"}"#}],
                    "usage": {"input_tokens": 42000, "output_tokens": 10}
                }
            })
        ),
    );
    let resp_stop = (
        200u16,
        "text/event-stream",
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "r2",
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}],
                    "usage": {"input_tokens": 10000, "output_tokens": 5}
                }
            })
        ),
    );
    let seeded = seed_exchanges(10, 16_000);
    let opts = RunOpts {
        wire_api: Some("responses"),
        ..Default::default()
    };
    let (reqs, events, transcript, _) =
        run_turn(opts, &[], seeded, vec![resp_tool, resp_stop]).await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
    assert!(reqs[1].to_string().contains("[epoch milestone 1 "));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_marks_anthropic_milestone_cache_control_ephemeral_breakpoint() {
    let ant_ev = |v: Value| format!("event: {}\ndata: {}\n\n", v["type"].as_str().unwrap(), v);
    let start = ant_ev(
        json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":42000,"output_tokens":0}}}),
    );
    let ant_tool = (
        200u16,
        "text/event-stream",
        start.clone()
            + &ant_ev(
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"ac1","name":"bash","input":{}}}),
            )
            + &ant_ev(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"command":"true"}"#}}),
            )
            + &ant_ev(json!({"type":"content_block_stop","index":0}))
            + &ant_ev(
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}),
            )
            + &ant_ev(json!({"type":"message_stop"})),
    );
    let ant_stop = (
        200u16,
        "text/event-stream",
        start
            + &ant_ev(
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            )
            + &ant_ev(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}),
            )
            + &ant_ev(json!({"type":"content_block_stop","index":0}))
            + &ant_ev(
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}),
            )
            + &ant_ev(json!({"type":"message_stop"})),
    );
    let seeded = seed_exchanges(10, 16_000);
    let opts = RunOpts {
        model_id: "claude-sonnet-4-5".into(),
        wire_api: Some("anthropic"),
        ..Default::default()
    };
    let (reqs, events, _, _) = run_turn(opts, &[], seeded, vec![ant_tool, ant_stop]).await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(compacted_count(&events), 1);
    let req2 = &reqs[1];
    assert_eq!(
        req2.to_string().matches("cache_control").count(),
        3,
        "system + milestone + tail breakpoints: {req2}"
    );
    let user0 = req2["messages"][0]["content"].as_array().unwrap();
    let ms_block = user0
        .iter()
        .find(|b| b["text"].as_str().is_some_and(|t| t.starts_with(MILESTONE)))
        .unwrap();
    assert_eq!(ms_block["cache_control"], json!({"type": "ephemeral"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_projection_captures_git_status_diff_stat_and_last_failed_bash_tail() {
    let mut seeded = seed_exchanges(8, 16_000);
    seeded.push(ChatMessage::assistant(
        None,
        Some(vec![ToolCall {
            id: "bf".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "bash".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
            extra_content: None,
        }]),
    ));
    seeded.push(ChatMessage::tool(
        "bf",
        "Error: exit code 101\ntest parser::edge ... FAILED\nassertion failed: left == right",
    ));
    seeded.extend(seed_exchanges(2, 2_000).into_iter().skip(2));

    let replies = vec![
        tool_reply(
            "e1",
            "edit_file",
            json!({"path": "app.rs", "old_string": "v1", "new_string": "v2"}),
            42_000,
        ),
        tool_reply("ok", "bash", json!({"command": "true"}), 12_000),
        text_reply("done", 12_000),
    ];
    let opts = RunOpts {
        init_git: true,
        ..Default::default()
    };
    let (_, events, transcript, _) = run_turn(
        opts,
        &[("app.rs", "fn main() { /* v1 */ }\n")],
        seeded,
        replies,
    )
    .await;
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert!(
        ms[0].contains("app.rs"),
        "git status/diff includes modified file: {}",
        ms[0]
    );
    assert!(
        ms[0].contains("`cargo test` -> exit code 101"),
        "last failed check captured: {}",
        ms[0]
    );
    assert!(
        ms[0].contains("assertion failed: left == right"),
        "failure tail captured: {}",
        ms[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_projection_falls_back_to_edited_paths_in_non_git_workspace() {
    let mut seeded = seed_exchanges(8, 16_000);
    seeded.push(ChatMessage::assistant(
        None,
        Some(vec![ToolCall {
            id: "ew".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "write_file".into(),
                arguments: r#"{"path":"notes.txt","content":"hi"}"#.into(),
            },
            extra_content: None,
        }]),
    ));
    seeded.push(ChatMessage::tool("ew", "wrote notes.txt"));
    seeded.extend(seed_exchanges(2, 2_000).into_iter().skip(2));

    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 42_000),
        text_reply("done", 12_000),
    ];
    let (_, events, transcript, _) = run_turn(
        RunOpts {
            init_git: false,
            ..Default::default()
        },
        &[],
        seeded,
        replies,
    )
    .await;
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert!(
        ms[0].contains("Workspace (modified): notes.txt"),
        "non-git fallback lists edited paths: {}",
        ms[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_cache_clears_after_epoch_fold_so_reread_returns_fresh_contents() {
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        tool_reply("r1", "read_file", json!({"path": "memo.txt"}), 42_000),
        // Fold fires before request 2 and clears ReadCache!
        tool_reply("r2", "read_file", json!({"path": "memo.txt"}), 12_000),
        text_reply("done", 12_000),
    ];
    let (_, events, transcript, _) = run_turn(
        RunOpts::default(),
        &[("memo.txt", "fresh line\n")],
        seeded,
        replies,
    )
    .await;
    assert_eq!(compacted_count(&events), 1);
    let r2 = transcript
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("r2"))
        .unwrap()
        .content
        .as_deref()
        .unwrap();
    assert!(
        r2.contains("fresh line") && !r2.contains("[unchanged:"),
        "reread after epoch fold must return full file: {r2}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_read_risk_coupling_raises_eoq_threshold_for_read_heavy_sessions() {
    // Seed ~27.5k tok + 3 rounds (+3k, +6k, +7k) => ~43.5k tok, ema_delta ~= 6.3k, tail ~= 13k.
    // Bash-only (active_read_tok = 0): C* ~= 39.8k -> folds at ~43.5k!
    // Read-heavy (active_read_tok ~= 43.5k): read-risk term pushes C* ~= 49.1k -> defers fold!
    let make_lines = |ch: &str, n: usize| {
        (0..n)
            .map(|i| format!("{i:04} {}\n", ch.repeat(74)))
            .collect::<String>()
    };
    let f1 = make_lines("a", 150); // ~12k chars ~= 3k tok
    let f2 = make_lines("b", 300); // ~24k chars ~= 6k tok
    let f3 = make_lines("c", 350); // ~28k chars ~= 7k tok
    let files = &[
        ("f1.txt", f1.as_str()),
        ("f2.txt", f2.as_str()),
        ("f3.txt", f3.as_str()),
    ];

    let bash_replies = vec![
        tool_reply(
            "b1",
            "bash",
            json!({"command": "python3 -c \"print('a' * 12000)\""}),
            27_000,
        ),
        tool_reply(
            "b2",
            "bash",
            json!({"command": "python3 -c \"print('b' * 24000)\""}),
            30_000,
        ),
        tool_reply(
            "b3",
            "bash",
            json!({"command": "python3 -c \"print('c' * 28000)\""}),
            36_000,
        ),
        text_reply("done", 15_000),
    ];
    let (_, bash_events, _, _) = run_turn(
        RunOpts::default(),
        files,
        seed_exchanges(11, 10_000),
        bash_replies,
    )
    .await;
    assert_eq!(
        compacted_count(&bash_events),
        1,
        "bash-only epoch folds once > C*"
    );

    let read_replies = vec![
        tool_reply("r1", "read_file", json!({"path": "f1.txt"}), 27_000),
        tool_reply("r2", "read_file", json!({"path": "f2.txt"}), 30_000),
        tool_reply("r3", "read_file", json!({"path": "f3.txt"}), 36_000),
        text_reply("done", 43_000),
    ];
    let (_, read_events, read_transcript, _) = run_turn(
        RunOpts::default(),
        files,
        seed_read_exchanges(11, 10_000),
        read_replies,
    )
    .await;
    assert_eq!(
        compacted_count(&read_events),
        0,
        "read-risk coupling raises C* so read-heavy epoch avoids premature fold"
    );
    assert!(milestones(&read_transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_archives_dropped_exchanges_losslessly_and_names_recall_archive() {
    let seeded = seed_exchanges(10, 16_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 42_000),
        text_reply("done", 12_000),
    ];
    let (_, events, transcript, archive) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert!(
        ms[0].contains("openmax --recall"),
        "milestone references recall archive: {}",
        ms[0]
    );
    assert!(
        archive.contains("seed-out-0:"),
        "earliest dropped exchange archived losslessly"
    );
    assert!(
        archive.contains("seed-thought-0"),
        "dropped reasoning archived losslessly"
    );
}
