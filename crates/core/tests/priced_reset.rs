//! Monotonic Two-Tier EOQ Epoch Ledger & Deterministic `WorkspaceProjection`
//! end-to-end integration tests across ChatCompletions, Responses, and Anthropic.
mod common;

use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, ChatMessage, ToolCall, ToolCallFunction};
use serde_json::{json, Value};

const WINDOW: usize = 1_000_000;
const TASK: &str = "Investigate and fix the issue.";
const MILESTONE: &str = "[epoch milestone ";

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

fn edit_reply(id: &str, path: &str, content: &str, prompt_tokens: usize) -> WireReply {
    tool_reply(
        id,
        "write_file",
        json!({"path": path, "content": content}),
        prompt_tokens,
    )
}

fn text_reply(content: &str, prompt_tokens: usize) -> WireReply {
    chat_reply(json!({"content": content}), "stop", prompt_tokens)
}

fn handoff_reply(summary: &str, prompt_tokens: usize) -> WireReply {
    text_reply(summary, prompt_tokens)
}

fn error_reply(status: u16, msg: &str) -> WireReply {
    (
        status,
        "application/json",
        json!({"error": {"message": msg}}).to_string(),
    )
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
        "max_agent_iterations": 80
    });
    if let Some(cap) = opts.max_resets {
        settings["compaction_max_resets"] = json!(cap);
    }
    if let Some(ct) = opts.compaction_tokens {
        settings["compaction_tokens"] = json!(ct);
    }
    if let Some(eff) = opts.reasoning_effort {
        settings["reasoning_effort"] = json!(eff);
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

    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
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
async fn mega_window_below_112k_takes_zero_proactive_folds_even_after_edits() {
    // 5 exchanges * ~36k chars (~45k tok, DeepSeek peak) and 10 exchanges * ~40k chars (~100k tok, < 112k EOQ_MIN_TOKENS).
    for (pairs, chars, prompt_tok, label) in [
        (5, 36_000, 45_000, "45k DeepSeek-scale"),
        (10, 40_000, 102_000, "100k below 112k floor"),
    ] {
        let seeded = seed_exchanges(pairs, chars);
        let replies = vec![
            edit_reply("e1", "work.txt", "updated\n", prompt_tok),
            text_reply("done", prompt_tok + 1_000),
        ];
        let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
        assert_eq!(reqs.len(), 2, "{label}");
        assert_eq!(
            compacted_count(&events),
            0,
            "{label}: sessions below 112k on a 1M window must take 0 proactive resets"
        );
        assert!(milestones(&transcript).is_empty(), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_edit_exploration_unlocks_proactive_epoch_fold_above_eoq_threshold() {
    // 24 exchanges * ~32k chars (~192k tok >= 180k large-window EOQ floor, >= 24-turn Fold #0 cooldown), read-only bash.
    let seeded = seed_exchanges(24, 32_000);
    let replies = vec![
        tool_reply("t1", "bash", json!({"command": "true"}), 192_000),
        handoff_reply("Findings: scratch exploration summary.", 192_500),
        text_reply("done", 55_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        compacted_count(&events),
        1,
        "!edited exploration above EOQ threshold must fold cleanly for scratch & read-only Q&A"
    );
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downward_token_factor_calibration_prevents_false_fold_when_estimator_overcounts() {
    // 24 exchanges * ~28k chars (~168k estimated tok, >= 24-turn cooldown), but provider reports real 65k prompt_tokens.
    // Downward calibration scales token_factor (~0.39), keeping calibrated Tier 2 (~65k) below 80k floor -> 0 folds!
    let seeded = seed_exchanges(24, 28_000);
    let replies = vec![
        edit_reply("e1", "work.txt", "v1\n", 65_000),
        text_reply("done", 65_500),
    ];
    let (_, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(
        compacted_count(&events),
        0,
        "downward token_factor calibration must prevent false fold when byte estimator overcounts"
    );
    assert!(milestones(&transcript).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_folds_epoch_with_cached_semantic_handoff() {
    // 24 exchanges * ~32k chars (~8k tok) = ~192k tok (>= 180k large-window EOQ floor), keeps W=5 (~40k >= 10k floor), drops 19 (>= 50%).
    let seeded = seed_exchanges(24, 32_000);
    let summary = "Changed: work.txt.\nDecisions: xor_key=0x5A.\nFailed: shift-by-3.\nOpen: finish verification.";
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 192_000),
        handoff_reply(summary, 192_500),
        text_reply("done", 55_000),
    ];
    let opts = RunOpts {
        reasoning_effort: Some("high"),
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(
        reqs.len(),
        3,
        "epoch fold sends 1 cached-prefix semantic handoff call between turn 1 and post-fold turn 2"
    );
    // On endpoints without mid-conversation effort updates, top-level reasoning_effort stays frozen so the KV prefix hits.
    assert_eq!(reqs[0]["reasoning_effort"], "high");
    assert_eq!(reqs[1]["reasoning_effort"], "high");
    assert_eq!(reqs[2]["reasoning_effort"], "high");
    assert!(
        reqs[1]
            .to_string()
            .contains("write the notes you will continue from"),
        "handoff request appends NOTES_ASK"
    );
    let r0_msgs = reqs[0]["messages"].as_array().unwrap();
    let r1_msgs = reqs[1]["messages"].as_array().unwrap();
    assert_eq!(
        &r1_msgs[..r0_msgs.len()],
        r0_msgs.as_slice(),
        "semantic handoff must preserve 100% of the prior cached prefix bytes"
    );
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 1);
    assert!(
        ms[0].starts_with("[epoch milestone 1 | folded "),
        "{}",
        ms[0]
    );
    assert!(
        ms[0].contains("Summary:\nChanged: work.txt.\nDecisions: xor_key=0x5A."),
        "semantic handoff embedded inside milestone: {}",
        ms[0]
    );
    assert_eq!(transcript[0].role, "system");
    assert_eq!(
        reqs[0]["messages"][0], reqs[2]["messages"][0],
        "Tier-0 system prompt unchanged across fold"
    );
    assert_eq!(transcript[1].content.as_deref(), Some(TASK));
    // Verify zero mid-conversation gloss cue injection noise!
    assert!(
        !reqs
            .iter()
            .any(|r| r.to_string().contains("[checkpoint next turn:")),
        "transcript must stay free of mid-conversation gloss cue injection"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_handoff_falls_back_cleanly_to_deterministic_projection_on_error_or_empty() {
    for (handoff, label) in [
        (error_reply(400, "handoff refused"), "http-400 error"),
        (handoff_reply("   \n", 194_500), "empty reply"),
    ] {
        let mut seeded = seed_exchanges(18, 36_000);
        seeded.push(ChatMessage::assistant(
            Some("State: fallback gloss preserved from dropped zone.".into()),
            Some(vec![ToolCall {
                id: "gl".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "bash".into(),
                    arguments: r#"{"command":"true"}"#.into(),
                },
                extra_content: None,
            }]),
        ));
        seeded.push(ChatMessage::tool("gl", "ok"));
        seeded.extend(seed_exchanges(5, 22_000).into_iter().skip(2));

        let replies = vec![
            edit_reply("e1", "work.txt", "ok\n", 194_000),
            handoff,
            text_reply("done", 55_000),
        ];
        let (reqs, events, transcript, _) =
            run_turn(RunOpts::default(), &[], seeded, replies).await;
        assert_eq!(reqs.len(), 3, "{label}: edit + failed/empty handoff + post-fold done");
        assert_eq!(
            compacted_count(&events),
            1,
            "{label}: fold must still succeed deterministically"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::CompactionSkipped { .. })),
            "{label}: failed/empty handoff emits CompactionSkipped before deterministic fallback"
        );
        let ms = milestones(&transcript);
        assert_eq!(ms.len(), 1, "{label}");
        assert!(
            ms[0].starts_with("[epoch milestone 1 | folded "),
            "{label}: {}",
            ms[0]
        );
        assert!(
            ms[0].contains("fallback gloss preserved from dropped zone"),
            "{label}: deterministic gloss fallback must populate Summary: {}",
            ms[0]
        );
        assert!(
            transcript
                .last()
                .and_then(|m| m.content.as_deref())
                .is_some_and(|c| c == "done"),
            "{label}: post-fold turn completed cleanly"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontier_window_works_with_universal_default_ratio_without_declared_prices() {
    let seeded = seed_exchanges(24, 32_000);
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 192_000),
        handoff_reply("Changed: work.txt. Open: finish.", 192_500),
        text_reply("done", 55_000),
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
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_epoch_folds_append_immutable_milestones_preserving_prior_milestone_bytes() {
    let seeded = seed_exchanges(24, 32_000);
    let mut replies = vec![
        edit_reply("e1", "work.txt", "v1\n", 192_000),
        handoff_reply("Changed: work.txt. Open: epoch 2.", 192_500),
    ];
    // Fold 1 happens before request 3 (reqs[2]). Run 15 tool rounds + 1 active edit (so verified_clean=false)
    // so Tier 2 regrows past 1.10x backoff (~198k) AND 16-turn cooldown elapses before Fold 2!
    let big_cmd = "python3 -c \"print('y' * 48000)\"";
    for i in 0..15 {
        replies.push(tool_reply(
            &format!("r{i}"),
            "bash",
            json!({"command": big_cmd}),
            60_000 + i * 14_000,
        ));
    }
    replies.push(edit_reply("e2", "work.txt", "v2\n", 265_000));
    replies.push(handoff_reply("Changed: work.txt. Open: finish.", 265_500));
    replies.push(tool_reply("v2", "bash", json!({"command": "test -s work.txt"}), 70_000));
    replies.push(text_reply("all done", 70_500));
    replies.push(text_reply("spec audit ok", 71_000));
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(
        reqs.len(),
        22,
        "19 author requests + 2 cached-prefix semantic handoff calls + 1-shot spec audit"
    );
    assert_eq!(compacted_count(&events), 2, "two semantic epoch folds");

    let ms = milestones(&transcript);
    assert_eq!(ms.len(), 2, "two append-only milestones: {ms:?}");
    assert!(ms[0].starts_with("[epoch milestone 1 "));
    assert!(ms[1].starts_with("[epoch milestone 2 "));
    let m1_on_req2 = reqs[2]["messages"][2]["content"].as_str().unwrap();
    let m1_on_last = reqs[21]["messages"][2]["content"]
        .as_str()
        .unwrap();
    assert_eq!(
        m1_on_req2, m1_on_last,
        "Milestone 1 must remain byte-for-byte immutable across Epoch 2!"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_cooldown_blocks_consecutive_folds_within_sixteen_turns() {
    let seeded = seed_exchanges(24, 32_000);
    let big_cmd = "python3 -c \"print('a' * 60000)\"";
    let mut replies = vec![
        edit_reply("e1", "work.txt", "v1\n", 192_000),
        handoff_reply("Changed: work.txt. Open: inspect.", 192_500),
    ];
    // Only 12 rounds after Fold 1 (< 16 cooldown) even though Tier 2 regrows > 230k.
    for i in 0..12 {
        replies.push(tool_reply(
            &format!("r{i}"),
            "bash",
            json!({"command": big_cmd}),
            55_000 + i * 15_000,
        ));
    }
    replies.push(text_reply("done", 235_000));
    replies.push(text_reply("spec audit ok", 236_000));
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(reqs.len(), 16);
    assert_eq!(
        compacted_count(&events),
        1,
        "second fold blocked during 16-turn cooldown"
    );
    assert_eq!(milestones(&transcript).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monotonicity_guard_blocks_epoch_fold_when_shrinkage_below_50_percent() {
    // 1 tiny old exchange + 5 giant tail exchanges (~150k tok total, tail is >99% of Tier 2).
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
    for i in 0..5 {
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
        seeded.push(ChatMessage::tool(id, "b".repeat(120_000)));
    }
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 152_000),
        text_reply("done", 152_500),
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
    let seeded = seed_exchanges(18, 40_000);
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 182_000),
        text_reply("done", 182_500),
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
    // Declare long_above=272_000 => C* <= 272_000 - 24_000 = 248_000 even with high reads/cache ratio.
    let seeded = seed_read_exchanges(25, 40_000);
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 252_000),
        handoff_reply("Changed: work.txt. Open: finish.", 252_500),
        text_reply("done", 65_000),
    ];
    let opts = RunOpts {
        prices: Some(
            json!({"input": 5.0, "cached_input": 0.25, "output": 15.0, "long_above": 272_000}),
        ),
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        compacted_count(&events),
        1,
        "folds cleanly below long_above - 24k (248k) before 272k tier cliff"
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
        window: 200_000,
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
async fn epoch_fold_preserves_five_exchange_tail_reasoning_verbatim_on_deepseek() {
    // DeepSeek and all ChatCompletions models keep W=5 tail reasoning verbatim after Milestone fold.
    let seeded = seed_exchanges(24, 30_000);
    let replies = vec![
        reasoned_tool_reply(
            "live1",
            "",
            "live-thought-1",
            "write_file",
            json!({"path": "work.txt", "content": "ok\n"}),
            182_000,
        ),
        handoff_reply("Changed: work.txt. Open: verify.", 182_500),
        text_reply("done", 55_000),
    ];
    let opts = RunOpts {
        model_id: "deepseek-reasoner".into(),
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(opts, &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
    let post_fold_msgs = reqs[2]["messages"].as_array().unwrap();
    let tail_assistants: Vec<&Value> = post_fold_msgs
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(
        tail_assistants.len(),
        5,
        "EPOCH_KEEP_EXCHANGES == 5 preserves 5 working-memory exchanges verbatim"
    );
    assert_eq!(
        tail_assistants[0]["tool_calls"][0]["id"], "seed_20",
        "oldest kept tail exchange is seed_20 (prior-turn reasoning stripped by DeepSeek API rule)"
    );
    assert_eq!(
        tail_assistants[4]["reasoning_content"], "live-thought-1",
        "newest current-turn tail reasoning preserved verbatim on DeepSeek"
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
                    "output": [{"type": "function_call", "call_id": "rc1", "name": "write_file", "arguments": r#"{"path":"work.txt","content":"ok\n"}"#}],
                    "usage": {"input_tokens": 182000, "output_tokens": 10}
                }
            })
        ),
    );
    let resp_handoff = (
        200u16,
        "text/event-stream",
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "id": "r_notes",
                    "status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Changed: work.txt. Open: verify."}]}],
                    "usage": {"input_tokens": 182500, "output_tokens": 12}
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
                    "usage": {"input_tokens": 65000, "output_tokens": 5}
                }
            })
        ),
    );
    let seeded = seed_exchanges(24, 30_000);
    let opts = RunOpts {
        wire_api: Some("responses"),
        ..Default::default()
    };
    let (reqs, events, transcript, _) =
        run_turn(opts, &[], seeded, vec![resp_tool, resp_handoff, resp_stop]).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
    assert!(reqs[1].to_string().contains("write the notes you will continue from"));
    assert!(reqs[2].to_string().contains("[epoch milestone 1 "));
    assert!(reqs[2].to_string().contains("Changed: work.txt. Open: verify."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn epoch_fold_marks_anthropic_milestone_cache_control_ephemeral_breakpoint() {
    let ant_ev = |v: Value| format!("event: {}\ndata: {}\n\n", v["type"].as_str().unwrap(), v);
    let start = ant_ev(
        json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":182000,"output_tokens":0}}}),
    );
    let ant_tool = (
        200u16,
        "text/event-stream",
        start.clone()
            + &ant_ev(
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"ac1","name":"write_file","input":{}}}),
            )
            + &ant_ev(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"work.txt","content":"ok\n"}"#}}),
            )
            + &ant_ev(json!({"type":"content_block_stop","index":0}))
            + &ant_ev(
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":10}}),
            )
            + &ant_ev(json!({"type":"message_stop"})),
    );
    let ant_text = |text: &str| {
        (
            200u16,
            "text/event-stream",
            start.clone()
                + &ant_ev(
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                )
                + &ant_ev(
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
                )
                + &ant_ev(json!({"type":"content_block_stop","index":0}))
                + &ant_ev(
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}),
                )
                + &ant_ev(json!({"type":"message_stop"})),
        )
    };
    let ant_handoff = ant_text("Changed: work.txt. Open: verify.");
    let ant_stop = ant_text("done");
    let seeded = seed_exchanges(24, 30_000);
    let opts = RunOpts {
        model_id: "claude-sonnet-4-5".into(),
        wire_api: Some("anthropic"),
        ..Default::default()
    };
    let (reqs, events, _, _) =
        run_turn(opts, &[], seeded, vec![ant_tool, ant_handoff, ant_stop]).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    let req2 = &reqs[2];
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
    assert!(ms_block["text"]
        .as_str()
        .unwrap()
        .contains("Changed: work.txt. Open: verify."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_projection_captures_git_status_diff_stat_and_last_failed_bash_tail() {
    let mut seeded = seed_exchanges(19, 36_000);
    seeded.push(ChatMessage::assistant(
        Some("State: parser bug localized to line 42.".into()),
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
    // Add 4 tail exchanges totaling ~24k tok (>= 20k token floor) so `bf` sits in the dropped zone (4 seeded + 1 live = 5).
    seeded.extend(seed_exchanges(4, 24_000).into_iter().skip(2));

    let replies = vec![
        tool_reply(
            "e1",
            "edit_file",
            json!({"path": "app.rs", "old_string": "v1", "new_string": "v2"}),
            194_000,
        ),
        handoff_reply("", 194_500),
        tool_reply("ok", "bash", json!({"command": "test -s app.rs"}), 26_000),
        text_reply("done", 26_000),
    ];
    let opts = RunOpts {
        init_git: true,
        ..Default::default()
    };
    let (reqs, events, transcript, _) = run_turn(
        opts,
        &[("app.rs", "fn main() { /* v1 */ }\n")],
        seeded,
        replies,
    )
    .await;
    assert_eq!(reqs.len(), 4);
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert!(
        ms[0].contains("app.rs"),
        "git status/diff includes modified file: {}",
        ms[0]
    );
    assert!(
        ms[0].contains("Active diff:\n+++ b/app.rs") && ms[0].contains("@@ ") && ms[0].contains("+fn main() { /* v2 */ }"),
        "compact active diff preview included in milestone: {}",
        ms[0]
    );
    assert!(
        ms[0].contains("parser bug localized to line 42"),
        "natural assistant summary harvested without cue injection: {}",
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
    let mut seeded = seed_exchanges(18, 36_000);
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
    seeded.extend(seed_exchanges(5, 20_000).into_iter().skip(2));

    let replies = vec![
        edit_reply("e1", "other.txt", "ok\n", 194_000),
        handoff_reply("Changed: notes.txt, other.txt.", 194_500),
        text_reply("done", 26_000),
    ];
    let (reqs, events, transcript, _) = run_turn(
        RunOpts {
            init_git: false,
            ..Default::default()
        },
        &[],
        seeded,
        replies,
    )
    .await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    let ms = milestones(&transcript);
    assert!(
        ms[0].contains("Workspace (modified): notes.txt"),
        "non-git fallback lists edited paths: {}",
        ms[0]
    );
    assert!(
        !ms[0].contains("Active diff:"),
        "non-git fallback must omit git diff section: {}",
        ms[0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_cache_clears_after_epoch_fold_so_reread_returns_fresh_contents() {
    let seeded = seed_exchanges(24, 30_000);
    let replies = vec![
        tool_reply("r1", "read_file", json!({"path": "memo.txt"}), 182_000),
        // Pre-edit EOQ fold fires right after r1 (request 2 semantic handoff) and archives ReadCache!
        handoff_reply("Read: memo.txt. Open: reread memo.txt.", 182_500),
        tool_reply("r2", "read_file", json!({"path": "memo.txt"}), 65_000),
        text_reply("done", 65_500),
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
async fn epoch_fold_archives_dropped_exchanges_losslessly_and_names_recall_archive() {
    let seeded = seed_exchanges(24, 30_000);
    let replies = vec![
        edit_reply("e1", "work.txt", "ok\n", 182_000),
        handoff_reply("Changed: work.txt.", 182_500),
        text_reply("done", 65_000),
    ];
    let (reqs, events, transcript, archive) =
        run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lean_eoq_curve_folds_both_r5_and_r10_cleanly_at_170k_past_cooldown() {
    // Large-context (>=512k) safe floor is 180k: ~170k stays quiet (0 folds), while ~192k folds cleanly for both r=5 and r=10!
    let below_180k = seed_exchanges(24, 28_000);
    let (_, ev0, tr0, _) = run_turn(
        RunOpts::default(),
        &[],
        below_180k,
        vec![
            edit_reply("e0", "work.txt", "ok\n", 172_000),
            text_reply("done", 172_500),
        ],
    )
    .await;
    assert_eq!(compacted_count(&ev0), 0, "1M window below 180k safe floor must take 0 folds");
    assert!(milestones(&tr0).is_empty());

    let seeded = seed_exchanges(24, 32_000);
    for (prices, label) in [
        (json!({"input": 1.0, "cached_input": 0.2, "output": 3.0}), "r=5"),
        (json!({"input": 2.5, "cached_input": 0.25, "output": 10.0}), "r=10"),
    ] {
        let (reqs, ev, tr, _) = run_turn(
            RunOpts {
                prices: Some(prices),
                ..Default::default()
            },
            &[],
            seeded.clone(),
            vec![
                edit_reply("e1", "work.txt", "ok\n", 192_000),
                handoff_reply("Changed: work.txt.", 192_500),
                text_reply("done", 55_000),
            ],
        )
        .await;
        assert_eq!(reqs.len(), 3, "{label}");
        assert_eq!(compacted_count(&ev), 1, "{label} folds cleanly at ~192k");
        assert_eq!(milestones(&tr).len(), 1, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_verify_clean_state_suppresses_late_eoq_fold_until_1_5x_threshold() {
    // ~208k tok is above 180k floor, so dirty edit folds; after a clean verification pass, 1.5x (270k) suppresses the fold!
    let seeded = seed_exchanges(26, 32_000);
    let (reqs, ev, tr, _) = run_turn(
        RunOpts::default(),
        &[],
        seeded,
        vec![
            edit_reply("e1", "work.txt", "ok\n", 160_000),
            tool_reply("v1", "bash", json!({"command": "test -s work.txt"}), 208_000),
            text_reply("done", 208_500),
        ],
    )
    .await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&ev), 0, "verified_clean suppresses late fold at ~208k (< 270k = 1.5x)");
    assert!(milestones(&tr).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_floored_tail_retains_working_context_past_five_tiny_edit_exchanges() {
    // 18 heavy exchanges (~180k) + 8 tiny edit exchanges (~1.25k each = ~10k) + 1 live edit -> ~192k tok, 27 turns.
    // Folding must extend backward past the 5 tiny edit exchanges until >= 10k tokens are retained!
    let mut seeded = seed_exchanges(18, 40_000);
    for i in 0..8 {
        let id = format!("tiny_{i}");
        seeded.push(ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: id.clone(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "edit_file".into(),
                    arguments: r#"{"path":"work.txt","old_string":"a","new_string":"b"}"#.into(),
                },
                extra_content: None,
            }]),
        ));
        seeded.push(ChatMessage::tool(id, format!("edit-ack-{i}: {}", "e".repeat(5_000))));
    }
    let replies = vec![
        edit_reply("live_e1", "work.txt", "ok\n", 192_000),
        handoff_reply("Changed: work.txt.", 192_500),
        text_reply("done", 14_000),
    ];
    let (reqs, events, transcript, _) = run_turn(RunOpts::default(), &[], seeded, replies).await;
    assert_eq!(reqs.len(), 3);
    assert_eq!(compacted_count(&events), 1);
    assert_eq!(milestones(&transcript).len(), 1);
    let post_fold_assistants: Vec<&Value> = reqs[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert!(
        post_fold_assistants.len() > 5,
        "token floor must retain >5 exchanges when recent edits are small: kept={}",
        post_fold_assistants.len()
    );
}
