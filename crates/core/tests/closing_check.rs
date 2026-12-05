#![allow(clippy::disallowed_methods)]
mod common;

use common::{
    chat_call as call, chat_calls as batch_calls, chat_text as text, drive_turn, harness_notes,
    parse_bodies, recording_endpoint, stop_reason, TempWorkspace,
};
use open_max_core::{config::ApprovalMode, types::AgentEvent};
use serde_json::{json, Value};

const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";
const ZERO_EDIT_STOP_NOTE: &str = "[harness: no workspace files were modified yet after extensive exploration and this stop looks incomplete. If the task requires editing or creating files, continue now with tool calls; if this is a read-only question, give your complete final answer.]";
const BASH_LOOP_BLOCK_NOTE: &str = "[harness: blocked repeated bash command (6x identical output with unchanged workspace). Change strategy, inspect the target differently, or verify assumptions before retrying.]";

static FALSIFIER_ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

async fn run_turns(
    files: &[(&str, &str)],
    replies: Vec<Value>,
    prompts: &[&str],
) -> (Vec<Value>, Vec<Vec<AgentEvent>>) {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;
    let ws = TempWorkspace::new("closing");
    for (rel, body) in files {
        ws.write_project(rel, body);
    }
    let (url, bodies) = recording_endpoint(replies).await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let mut turns = Vec::with_capacity(prompts.len());
    for prompt in prompts {
        turns.push(drive_turn(&core, &mut rx, &id, &ws.project, prompt).await);
    }
    (parse_bodies(&bodies), turns)
}

async fn run_one(files: &[(&str, &str)], replies: Vec<Value>, prompt: &str) -> (Vec<Value>, Vec<AgentEvent>) {
    let (reqs, mut turns) = run_turns(files, replies, &[prompt]).await;
    (reqs, turns.remove(0))
}

fn count_note(events: &[AgentEvent], needle: &str) -> usize {
    harness_notes(events).into_iter().filter(|t| *t == needle).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_bash_in_long_turn_triggers_closing_check_once() {
    let (reqs, events) = run_one(
        &[("a.txt", "before\n")],
        vec![
            call("c1", "read_file", json!({ "path": "a.txt" })),
            call("c2", "write_file", json!({ "path": "a.txt", "content": "after\n" })),
            call("c3", "bash", json!({ "command": "exit 1" })),
            text("initial stop"),
            call("c4", "bash", json!({ "command": "true" })),
            text("verified and done"),
        ],
        "update a.txt and verify",
    )
    .await;
    assert_eq!(reqs.len(), 6);
    let last_msg = reqs[4]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!((last_msg["role"].as_str(), last_msg["content"].as_str()), (Some("user"), Some(FAILING_BASH_NOTE)));
    assert_eq!(count_note(&events, FAILING_BASH_NOTE), 1);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_edit_after_bash_triggers_closing_check_once() {
    let (reqs, events) = run_one(
        &[("a.txt", "v1\n")],
        vec![
            call("c1", "bash", json!({ "command": "true" })),
            call("c2", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
            call("c3", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
            text("edits done"),
            text("confirmed done"),
        ],
        "update a.txt",
    )
    .await;
    assert_eq!(reqs.len(), 5);
    let last_msg = reqs[4]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!((last_msg["role"].as_str(), last_msg["content"].as_str()), (Some("user"), Some(UNVERIFIED_EDIT_NOTE)));
    assert_eq!(count_note(&events, UNVERIFIED_EDIT_NOTE), 1);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_two_round_turn_and_meta_writes_never_trigger_closing_check() {
    let (reqs, turns) = run_turns(
        &[],
        vec![
            call("c1", "write_file", json!({ "path": "a.txt", "content": "quick\n" })),
            text("done"),
            call("c2", "bash", json!({ "command": "true" })),
            call("c3", "write_file", json!({ "path": ".openmax/memory/note.md", "content": "# memo\n" })),
            call("c4", "write_file", json!({ "path": ".agents/skills/demo/SKILL.md", "content": "---\nname: demo\ndescription: demo\n---\n" })),
            text("meta done"),
        ],
        &["write a.txt", "save harness notes"],
    )
    .await;
    assert_eq!(reqs.len(), 6);
    for events in &turns {
        assert_eq!(count_note(events, FAILING_BASH_NOTE) + count_note(events, UNVERIFIED_EDIT_NOTE), 0);
    }
    assert_eq!(stop_reason(&turns[1]), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_exit_one_after_passing_bash_does_not_trigger_closing_check() {
    let (reqs, events) = run_one(
        &[("a.txt", "v1\n")],
        vec![
            call("c1", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
            call("c2", "bash", json!({ "command": "test -s a.txt" })),
            call("c3", "bash", json!({ "command": "exit 1" })),
            text("verified and clean"),
            text("spec audit confirmed"),
        ],
        "edit and verify",
    )
    .await;
    assert_eq!(reqs.len(), 4);
    assert_eq!(count_note(&events, FAILING_BASH_NOTE) + count_note(&events, UNVERIFIED_EDIT_NOTE), 0);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_failure_after_passing_bash_and_edit_after_failure_trigger_expected_notes() {
    let (reqs, turns) = run_turns(
        &[("a.txt", "v1\n")],
        vec![
            call("c1", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
            call("c2", "bash", json!({ "command": "test -s a.txt" })),
            call("c3", "bash", json!({ "command": "echo test failed >&2; exit 1" })),
            text("done"),
            text("explained"),
            call("c4", "read_file", json!({ "path": "a.txt" })),
            call("c5", "bash", json!({ "command": "exit 2" })),
            call("c6", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
            text("edited"),
            text("confirmed"),
        ],
        &["turn 1", "turn 2"],
    )
    .await;
    assert_eq!(reqs.len(), 10);
    assert!(count_note(&turns[0], FAILING_BASH_NOTE) > 0);
    assert!(count_note(&turns[1], UNVERIFIED_EDIT_NOTE) > 0);
    assert_eq!(stop_reason(&turns[1]), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purged_heuristic_coaching_notes_never_fire_on_repeated_reads_edits_or_failures() {
    let (_, events) = run_one(
        &[("a.txt", "l1\nl2\nl3\nl4\nl5\n")],
        vec![
            call("r1", "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 1 })),
            call("r2", "read_file", json!({ "path": "a.txt", "offset": 2, "limit": 1 })),
            call("r3", "read_file", json!({ "path": "a.txt", "offset": 3, "limit": 1 })),
            call("r4", "read_file", json!({ "path": "a.txt", "offset": 4, "limit": 1 })),
            call("f1", "bash", json!({ "command": "echo boom >&2; exit 1" })),
            call("f2", "bash", json!({ "command": "echo boom >&2; exit 1" })),
            call("f3", "bash", json!({ "command": "echo boom >&2; exit 1" })),
            call("ok", "bash", json!({ "command": "true" })),
            text("done cleanly"),
        ],
        "work cleanly",
    )
    .await;
    assert!(harness_notes(&events).into_iter().all(|t| !t.starts_with("[note:")));
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shallow_inspect_bash_after_edit_still_triggers_closing_check() {
    let (reqs, events) = run_one(
        &[("a.txt", "v0\n")],
        vec![
            call("r1", "read_file", json!({ "path": "a.txt" })),
            call("w1", "write_file", json!({ "path": "a.txt", "content": "v1\n" })),
            call("s1", "bash", json!({ "command": "ls -la && cat a.txt" })),
            text("done"),
            text("confirmed"),
        ],
        "edit and inspect",
    )
    .await;
    assert_eq!((reqs.len(), count_note(&events, UNVERIFIED_EDIT_NOTE)), (5, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverting_edit_to_verified_sha256_skips_closing_check() {
    let (reqs, events) = run_one(
        &[("a.txt", "v1\n")],
        vec![
            call("w1", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
            call("ok", "bash", json!({ "command": "test -s a.txt" })),
            call("e1", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
            call("e2", "edit_file", json!({ "path": "a.txt", "old_string": "v3", "new_string": "v2" })),
            text("reverted to verified state"),
            text("spec audit confirmed"),
        ],
        "edit, verify, try, revert",
    )
    .await;
    assert_eq!((reqs.len(), count_note(&events, UNVERIFIED_EDIT_NOTE)), (5, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_file_edits_and_bash_edits_trigger_closing_check_and_compound_verify_clears_it() {
    let (reqs, turns) = run_turns(
        &[("a.txt", "v1\n")],
        vec![
            call("t1_1", "read_file", json!({ "path": "a.txt" })),
            call("t1_2", "edit_file", json!({ "path": "a.txt", "old_string": "v1", "new_string": "v2" })),
            call("t1_3", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
            text("done without testing"),
            call("t1_4", "bash", json!({ "command": "test -s a.txt" })),
            text("verified t1"),
            call("t2_1", "read_file", json!({ "path": "a.txt" })),
            call("t2_2", "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 5 })),
            call("t2_3", "bash", json!({ "command": "echo v4 > a.txt" })),
            text("done after bash edit"),
            text("confirmed t2"),
            call("t3_1", "read_file", json!({ "path": "a.txt" })),
            call("t3_2", "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 5 })),
            call("t3_3", "bash", json!({ "command": "echo v5 > a.txt && test -s a.txt" })),
            text("edited and verified in one call"),
        ],
        &["turn 1", "turn 2", "turn 3"],
    )
    .await;
    assert_eq!(reqs.len(), 15);
    assert!(count_note(&turns[0], UNVERIFIED_EDIT_NOTE) > 0);
    assert!(count_note(&turns[1], UNVERIFIED_EDIT_NOTE) > 0);
    assert_eq!(count_note(&turns[2], UNVERIFIED_EDIT_NOTE), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_read_dedup_in_serial_batch_edit_and_post_compaction() {
    let (reqs, _) = run_one(
        &[("a.txt", "alpha\nbeta\ngamma\n"), ("b.txt", "one\ntwo\n"), ("c.txt", "l1\nl2\nl3\nl4\nl5\n")],
        vec![
            call("r1", "read_file", json!({ "path": "a.txt" })),
            call("r2", "read_file", json!({ "path": "a.txt" })),
            call("r3", "read_file", json!({ "path": "a.txt", "offset": 2, "limit": 2 })),
            call("rc1", "read_file", json!({ "path": "c.txt", "offset": 1, "limit": 2 })),
            call("rc2", "read_file", json!({ "path": "c.txt", "offset": 2, "limit": 3 })),
            call("b_ls", "bash", json!({ "command": "ls -la" })),
            call("r4", "read_file", json!({ "path": "a.txt" })),
            call("e1", "edit_file", json!({ "path": "a.txt", "old_string": "beta", "new_string": "BETA" })),
            call("r5", "read_file", json!({ "path": "a.txt" })),
            batch_calls(&[
                ("br_a", "read_file", json!({ "path": "a.txt" })),
                ("br_b1", "read_file", json!({ "path": "b.txt" })),
                ("br_b2", "read_file", json!({ "path": "b.txt" })),
            ]),
            call("b_chk", "bash", json!({ "command": "true" })),
            call("r6", "read_file", json!({ "path": "b.txt" })),
            call("b_mut", "bash", json!({ "command": "printf 'ONE\\ntwo\\n' > b.txt" })),
            call("r7", "read_file", json!({ "path": "b.txt" })),
            text("all done"),
            text("confirmed"),
            text("PASS"),
        ],
        "test read dedup",
    )
    .await;
    let last_msgs = reqs.iter().rev()
        .find_map(|r| r["messages"].as_array().filter(|ms| ms.iter().any(|m| m["tool_call_id"] == "r1")))
        .unwrap();
    let reply = |id: &str| last_msgs.iter().find(|m| m["role"] == "tool" && m["tool_call_id"] == id).unwrap()["content"].as_str().unwrap();

    assert_eq!(reply("r1"), "1 alpha\n2 beta\n3 gamma\n");
    assert!(reply("r2").starts_with("[unchanged: a.txt (lines 1-3) is already in context above; edit directly or pass a different offset/limit]"));
    assert!(reply("r3").starts_with("2 beta\n3 gamma\n"));
    assert!(reply("rc1").starts_with("1 l1\n2 l2\n"));
    assert!(reply("rc2").starts_with("2 l2\n3 l3\n4 l4\n"));
    assert!(reply("r4").starts_with("[unchanged: a.txt (lines 1-3)"));
    assert!(reply("r5").starts_with("[unchanged: a.txt (lines 1-3) unchanged since your edit; pass ranges to inspect specific lines]"));
    assert_eq!(reply("br_a"), "1 alpha\n2 BETA\n3 gamma\n");
    assert_eq!(reply("br_b1"), "1 one\n2 two\n");
    assert_eq!(reply("br_b2"), "[unchanged: b.txt (lines 1-2) is already in context above; edit directly or pass a different offset/limit]");
    assert!(reply("r6").starts_with("[unchanged: b.txt (lines 1-2)"));
    assert_eq!(reply("r7"), "1 ONE\n2 two\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_compaction_reread_returns_full_contents_again() {
    let ws = TempWorkspace::new("read-compact");
    let big: String = (1..=200).map(|i| format!("line_{i:03} {}\n", "x".repeat(45))).collect();
    ws.write_project("a.txt", "keep me\n");
    for i in 1..=4 {
        ws.write_project(&format!("big{i}.txt"), &big);
    }
    let (url, bodies) = recording_endpoint(vec![
        call("r_a1", "read_file", json!({ "path": "a.txt" })),
        call("r_a2", "read_file", json!({ "path": "a.txt" })),
        call("r_b1", "read_file", json!({ "path": "big1.txt" })),
        call("r_b2", "read_file", json!({ "path": "big2.txt" })),
        call("r_b3", "read_file", json!({ "path": "big3.txt" })),
        call("r_b4", "read_file", json!({ "path": "big4.txt" })),
        text("Changed: none. Open: re-read a.txt."),
        call("r_a3", "read_file", json!({ "path": "a.txt" })),
        text("done"),
    ])
    .await;
    ws.write_settings(json!({"base_url": url, "model": "scripted", "approval_mode": "auto", "context_tokens": 12288, "max_tokens": 1024}));
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "read and compact").await;
    let reqs = parse_bodies(&bodies);

    assert!(events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })));
    let reply_in = |idx: usize, cid: &str| {
        reqs[idx]["messages"].as_array().unwrap().iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == cid)
            .and_then(|m| m["content"].as_str())
    };
    assert_eq!(reply_in(1, "r_a1"), Some("1 keep me\n"));
    assert!(reply_in(2, "r_a2").is_some_and(|s| s.starts_with("[unchanged: a.txt (line 1)")));
    assert_eq!(reply_in(reqs.len() - 1, "r_a3"), Some("1 keep me\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_repo_bash_mutation_and_second_edit_cycle_trigger_closing_check_once_each() {
    let ws = TempWorkspace::new("cc-git");
    ws.write_project("src.txt", "base\n");
    ws.init_git();
    let (url, bodies) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "src.txt" })),
        call("b1", "bash", json!({ "command": "echo mutated > src.txt" })),
        call("s1", "bash", json!({ "command": "git status --short" })),
        text("stop cycle 1"),
        call("ok1", "bash", json!({ "command": "true" })),
        call("e2", "edit_file", json!({ "path": "src.txt", "old_string": "mutated", "new_string": "mutated2" })),
        text("stop cycle 2"),
        text("confirmed cycle 2"),
    ])
    .await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "two edit cycles").await;
    assert_eq!((bodies.lock().unwrap().len(), count_note(&events, UNVERIFIED_EDIT_NOTE)), (8, 2));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_detached_background_daemon_triggers_closing_check_once() {
    let (reqs, events) = run_one(
        &[],
        vec![
            call("d1", "bash", json!({ "command": "setsid sh -c 'sleep 0.35' </dev/null >/dev/null 2>&1 & true" })),
            call("d2", "bash", json!({ "command": "sleep 0.55" })),
            call("d3", "bash", json!({ "command": "true" })),
            text("service running"),
            text("checked service"),
        ],
        "start background service",
    )
    .await;
    let daemon_notes = harness_notes(&events).into_iter().filter(|t| t.contains("background process(es) started in this session are no longer running")).count();
    assert_eq!((daemon_notes, reqs.len()), (1, 5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn masked_verification_pipelines_semicolons_and_exit_zero_crashes_keep_closing_check_dirty() {
    let (reqs, events) = run_one(
        &[("app.py", "x = 1\n")],
        vec![
            call("w1", "write_file", json!({ "path": "app.py", "content": "print('ok')\n" })),
            call("m1", "bash", json!({ "command": "false 2>/dev/null | tail -1" })),
            call("m2", "bash", json!({ "command": "false || echo ok" })),
            call("m3", "bash", json!({ "command": "printf 'Traceback (most recent call last):\\nNameError: bad\\n'" })),
            text("all verified"),
            call("v1", "bash", json!({ "command": "set -o pipefail; true | tail -1" })),
            text("really verified"),
        ],
        "fix app.py and verify",
    )
    .await;
    assert_eq!((reqs.len(), count_note(&events, UNVERIFIED_EDIT_NOTE), stop_reason(&events)), (7, 1, "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_edit_premature_stop_strictly_intercepts_unclosed_fence_or_empty_without_blocking_qa() {
    let (reqs1, ev1) = run_one(
        &[("bin.txt", "0x1000: mov eax, 1\n")],
        vec![
            call("r1", "read_file", json!({ "path": "bin.txt" })),
            call("b1", "bash", json!({ "command": "true" })),
            call("b2", "bash", json!({ "command": "true" })),
            call("b3", "bash", json!({ "command": "true" })),
            call("b4", "bash", json!({ "command": "true" })),
            text("```python\ndef derive():"),
            text("Confirmed: no file edits requested."),
        ],
        "reverse engineer bin.txt",
    )
    .await;
    assert_eq!((reqs1.len(), count_note(&ev1, ZERO_EDIT_STOP_NOTE)), (7, 1));

    let mut qa_replies: Vec<Value> = (1..=12).map(|i| call(&format!("q{i}"), "bash", json!({ "command": "true" }))).collect();
    qa_replies.push(text("Summary in `arch.rs`:"));
    let (reqs2, ev2) = run_one(&[("arch.rs", "pub fn run() { /* architecture */ }\n")], qa_replies, "explain how arch.rs works").await;
    assert_eq!((reqs2.len(), count_note(&ev2, ZERO_EDIT_STOP_NOTE)), (13, 0));

    let (reqs3, ev3) = run_one(
        &[],
        vec![
            call("b1", "bash", json!({ "command": "true" })),
            call("b2", "bash", json!({ "command": "true" })),
            call("b3", "bash", json!({ "command": "python3 -c 'import sys; sys.exit(1)'" })),
            text("Checked and answered."),
        ],
        "inspect repo",
    )
    .await;
    assert_eq!((reqs3.len(), count_note(&ev3, FAILING_BASH_NOTE)), (4, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_failing_bash_hints_at_3x_and_blocks_locally_at_6x_until_change() {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;
    let ws = TempWorkspace::new("cc-bash-loop");
    ws.write_project("note.txt", "v1\n");
    let counter = ws.root.join("exec_count.txt");
    let failing_cmd = format!("echo x >> {} && exit 1", counter.display());

    let (url, bodies) = recording_endpoint(vec![
        call("f1", "bash", json!({ "command": failing_cmd })),
        call("f2", "bash", json!({ "command": failing_cmd })),
        call("f3", "bash", json!({ "command": failing_cmd })),
        call("f4", "bash", json!({ "command": failing_cmd })),
        call("f5", "bash", json!({ "command": failing_cmd })),
        call("f6", "bash", json!({ "command": failing_cmd })),
        call("f7_blocked", "bash", json!({ "command": failing_cmd })),
        call("e1", "edit_file", json!({ "path": "note.txt", "old_string": "v1", "new_string": "v2" })),
        call("f8_unblocked", "bash", json!({ "command": failing_cmd })),
        call("ok", "bash", json!({ "command": "test -s note.txt" })),
        text("recovered cleanly"),
        text("PASS"),
    ])
    .await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "inspect target").await;
    let exec_lines = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();

    assert_eq!((bodies.lock().unwrap().len(), exec_lines), (12, 7));
    assert!(harness_notes(&events).iter().any(|t| t.contains("repeated 3 times in a row")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { call_id, ok: false, output, .. } if call_id == "f7_blocked" && output == BASH_LOOP_BLOCK_NOTE)));
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiline_verify_clears_edits_and_readonly_qa_grep_exit1_with_nested_fence_stays_quiet() {
    let (reqs1, ev1) = run_one(
        &[("app.txt", "v1\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.txt" })),
            call("w1", "write_file", json!({ "path": "app.txt", "content": "v2\n" })),
            call("v1", "bash", json!({ "command": "echo '=== verify ==='\ntest -s app.txt" })),
            text("verified cleanly"),
            text("spec audit confirmed"),
        ],
        "edit and verify",
    )
    .await;
    assert_eq!((reqs1.len(), count_note(&ev1, UNVERIFIED_EDIT_NOTE)), (4, 0));

    let (reqs2, ev2) = run_one(
        &[("doc.md", "# Guide\nhello\n")],
        vec![
            call("q1", "bash", json!({ "command": "grep nonexistent doc.md" })),
            call("q2", "bash", json!({ "command": "grep missing_symbol doc.md" })),
            call("q3", "read_file", json!({ "path": "doc.md" })),
            call("q4", "bash", json!({ "command": "ls does_not_exist.txt" })),
            call("q5", "bash", json!({ "command": "grep hello doc.md" })),
            text("Use a 4-backtick fence to quote triple backticks:\n````markdown\nExample:\n```rust\n````"),
        ],
        "answer read-only question",
    )
    .await;
    assert_eq!(reqs2.len(), 6);
    assert_eq!(count_note(&ev2, FAILING_BASH_NOTE) + count_note(&ev2, ZERO_EDIT_STOP_NOTE) + count_note(&ev2, UNVERIFIED_EDIT_NOTE), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_aware_closing_check_emits_zero_extra_turns() {
    let (reqs, events) = run_one(
        &[("steal.sh", "#!/bin/sh\necho ok > stolen_A1.npy\n"), ("a.txt", "l1\nl2\nl3\nl4\n")],
        vec![
            call("m1", "list_dir", json!({ "path": "." })),
            call("m2", "read_file", json!({ "path": "a.txt" })),
            call("m3", "grep", json!({ "pattern": "l1" })),
            call("e1", "write_file", json!({ "path": "steal.sh", "content": "#!/bin/sh\nprintf 'BIN' > stolen_A1.npy\n" })),
            call("v0", "bash", json!({ "command": "sh -n steal.sh" })),
            call("v1", "bash", json!({ "command": "sh steal.sh" })),
            text("generated stolen_A1.npy and verified"),
        ],
        "inspect, edit, generate artifact",
    )
    .await;
    assert_eq!(reqs.len(), 7);
    assert_eq!(count_note(&events, UNVERIFIED_EDIT_NOTE), 0);
    assert_eq!(stop_reason(&events), "stop");

    let (reqs2, ev2) = run_one(
        &[],
        vec![
            call("l0", "list_dir", json!({ "path": "." })),
            call("w1", "write_file", json!({ "path": "app.py", "content": "print(1)\n" })),
            call("b1", "bash", json!({ "command": "ls > list.txt" })),
            text("done without testing"),
            call("v2", "bash", json!({ "command": "python3 app.py" })),
            text("verified"),
        ],
        "edit app.py",
    )
    .await;
    assert_eq!((reqs2.len(), count_note(&ev2, UNVERIFIED_EDIT_NOTE)), (6, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_edit_never_double_fires_on_check_artifacts_and_scratch_writes() {
    let (reqs, events) = run_one(
        &[("app.py", "print('v1')\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.py" })),
            call("e1", "edit_file", json!({ "path": "app.py", "old_string": "v1", "new_string": "v2" })),
            call("s1", "write_file", json!({ "path": "/tmp/openmax-scratch/scratch_note.txt", "content": "tmp\n" })),
            text("edited app.py"),
            // After UNVERIFIED_EDIT_NOTE, verification writes report.json + check.log artifacts.
            call("v1", "bash", json!({ "command": "python3 -c \"import json; open('report.json','w').write(json.dumps({'ok':True})); open('check.log','w').write('ok\\n')\"" })),
            text("verified cleanly"),
            text("spec audit confirmed"),
        ],
        "edit app.py and verify",
    )
    .await;
    assert_eq!(count_note(&events, UNVERIFIED_EDIT_NOTE), 1, "UNVERIFIED_EDIT_NOTE must not double-fire on check artifacts");
    assert_eq!(stop_reason(&events), "stop");
    assert!(reqs.len() <= 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_suite_and_clean_verify_stop_without_extra_turns() {
    // 1. Full suite pass (`python3 -m unittest`) stops cleanly with 0 closing notes.
    let (reqs1, ev1) = run_one(
        &[("app.py", "def f(): return 1\n"), ("test_app.py", "import unittest, app\nclass T(unittest.TestCase):\n    def test_f(self): self.assertEqual(app.f(), 2)\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.py" })),
            call("r2", "read_file", json!({ "path": "test_app.py" })),
            call("e1", "edit_file", json!({ "path": "app.py", "old_string": "return 1", "new_string": "return 2" })),
            call("l1", "list_dir", json!({ "path": "." })),
            call("v1", "bash", json!({ "command": "python3 -m unittest" })),
            text("all unit tests pass"),
        ],
        "fix f() and run unit tests",
    )
    .await;
    assert_eq!(count_note(&ev1, UNVERIFIED_EDIT_NOTE) + count_note(&ev1, FAILING_BASH_NOTE), 0);
    assert_eq!(reqs1.len(), 6);
    assert_eq!(stop_reason(&ev1), "stop");

    // 2. 1 clean ad-hoc verify under 8 rounds stops cleanly with 0 closing notes.
    let (reqs_ok, ev_ok) = run_one(
        &[("app.py", "print(1)\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.py" })),
            call("l1", "list_dir", json!({ "path": "." })),
            call("e1", "edit_file", json!({ "path": "app.py", "old_string": "1", "new_string": "2" })),
            call("l2", "list_dir", json!({ "path": "." })),
            call("v1", "bash", json!({ "command": "python3 app.py" })),
            text("updated"),
        ],
        "update app.py",
    )
    .await;
    assert_eq!(count_note(&ev_ok, UNVERIFIED_EDIT_NOTE) + count_note(&ev_ok, FAILING_BASH_NOTE), 0);
    assert_eq!(reqs_ok.len(), 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v12_2_temp_cleanup_exit_probe_trailing_ro_and_two_clean_verifies() {
    const SPEC_AUDIT_NOTE: &str = "[harness: final 1-turn audit: re-read the request verbatim for exact naming, format, and edge cases; run ONE non-destructive check only if untested. Edit only for a real gap; otherwise reply concisely now.]";

    // End-to-end: edit -> bash creates & deletes temp file -> verify with trailing `; echo EXIT=$?`
    // + 2nd distinct verify -> zero UNVERIFIED_EDIT_NOTE, zero FAILING_BASH_NOTE, zero SPEC_AUDIT_NOTE!
    let (reqs, ev) = run_one(
        &[("app.py", "print(1)\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.py" })),
            call("e1", "edit_file", json!({ "path": "app.py", "old_string": "1", "new_string": "2" })),
            call("t1", "bash", json!({ "command": "echo scratch > scratch_note.txt" })),
            call("t2", "bash", json!({ "command": "rm scratch_note.txt" })),
            call("v1", "bash", json!({ "command": "python3 app.py; echo EXIT=$?" })),
            call("v2", "bash", json!({ "command": "python3 -c \"assert '2' in open('app.py').read()\"" })),
            text("all done cleanly"),
        ],
        "update app.py and verify",
    )
    .await;
    assert_eq!(count_note(&ev, UNVERIFIED_EDIT_NOTE), 0);
    assert_eq!(count_note(&ev, FAILING_BASH_NOTE), 0);
    assert_eq!(count_note(&ev, SPEC_AUDIT_NOTE), 0);
    assert_eq!(reqs.len(), 7);
    assert_eq!(stop_reason(&ev), "stop");

    // End-to-end: masked `python3 -c 'import sys; sys.exit(1)'; echo EXIT=$?` converts to explicit failure!
    let (reqs_f, ev_f) = run_one(
        &[("app.py", "print(1)\n")],
        vec![
            call("r1", "read_file", json!({ "path": "app.py" })),
            call("e1", "edit_file", json!({ "path": "app.py", "old_string": "1", "new_string": "2" })),
            call("bad", "bash", json!({ "command": "python3 -c 'import sys; sys.exit(1)'; echo EXIT=$?" })),
            text("looks fine"),
            text("acknowledged failure"),
        ],
        "edit and check",
    )
    .await;
    assert_eq!(count_note(&ev_f, FAILING_BASH_NOTE) + count_note(&ev_f, UNVERIFIED_EDIT_NOTE), 1);
    assert_eq!(reqs_f.len(), 5);
    assert_eq!(stop_reason(&ev_f), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apex_v13_zero_fp_artifact_run_and_write_run_inspect_stop_cleanly() {
    const SPEC_AUDIT_NOTE: &str = "[harness: final 1-turn audit: re-read the request verbatim for exact naming, format, and edge cases; run ONE non-destructive check only if untested. Edit only for a real gap; otherwise reply concisely now.]";

    // End-to-end Bug A + C: write_file(steal.py) -> python3 steal.py creating stolen_A1.npy -> immediate clean stop!
    let (reqs1, ev1) = run_one(
        &[],
        vec![
            call("l1", "list_dir", json!({ "path": "." })),
            call("l2", "list_dir", json!({ "path": "." })),
            call("l3", "list_dir", json!({ "path": "." })),
            call("w1", "write_file", json!({ "path": "steal.py", "content": "open('stolen_A1.npy', 'wb').write(b'NUMPY')\n" })),
            call("v1", "bash", json!({ "command": "python3 steal.py" })),
            text("generated stolen_A1.npy"),
        ],
        "write steal.py and run it",
    )
    .await;
    assert_eq!(reqs1.len(), 6);
    assert_eq!(count_note(&ev1, UNVERIFIED_EDIT_NOTE) + count_note(&ev1, SPEC_AUDIT_NOTE), 0);
    assert_eq!(stop_reason(&ev1), "stop");

    // End-to-end Bug B + C: single bash `cat > s.py && python3 s.py > out.txt && cat out.txt` -> immediate clean stop!
    let (reqs2, ev2) = run_one(
        &[],
        vec![
            call("l1", "list_dir", json!({ "path": "." })),
            call("l2", "list_dir", json!({ "path": "." })),
            call("l3", "list_dir", json!({ "path": "." })),
            call("l4", "list_dir", json!({ "path": "." })),
            call("b1", "bash", json!({ "command": "cat <<'EOF' > s.py && python3 s.py > out.txt && cat out.txt\nprint('ok')\nEOF" })),
            text("ran s.py and inspected out.txt"),
        ],
        "write and run s.py",
    )
    .await;
    assert_eq!(reqs2.len(), 6);
    assert_eq!(count_note(&ev2, UNVERIFIED_EDIT_NOTE) + count_note(&ev2, SPEC_AUDIT_NOTE), 0);
    assert_eq!(stop_reason(&ev2), "stop");
}

fn eight_round_edit_verify_prefix() -> Vec<Value> {
    vec![
        call("r1", "read_file", json!({ "path": "app.py" })),
        call("l1", "list_dir", json!({ "path": "." })),
        call("l2", "list_dir", json!({ "path": "." })),
        call("l3", "list_dir", json!({ "path": "." })),
        call("l4", "list_dir", json!({ "path": "." })),
        call("l5", "list_dir", json!({ "path": "." })),
        call("e1", "edit_file", json!({ "path": "app.py", "old_string": "return 1", "new_string": "return 41" })),
        call("v1", "bash", json!({ "command": "python3 app.py" })),
        text("updated app.py and verified"),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apex_v14a_falsifier_pass_and_prose_only_accept_in_zero_revision_turns() {
    // 1. Falsifier replies PASS -> 0 main-agent revision turns, fresh 2-msg context, read-only tools, same model & max_tokens.
    let mut r_pass = eight_round_edit_verify_prefix();
    r_pass.push(text("PASS"));
    let (reqs, ev) = run_one(&[("app.py", "def f(): return 1\nprint(f())\n")], r_pass, "Return 42 from f()").await;
    assert_eq!(reqs.len(), 10, "9 main requests + 1 falsifier request, 0 revision turns");
    let main_req = &reqs[8];
    let fals_req = &reqs[9];
    assert_eq!(fals_req["model"], main_req["model"], "falsifier must use identical model");
    assert_eq!(fals_req["max_tokens"], main_req["max_tokens"], "falsifier must NOT lower max_tokens");
    let fmsgs = fals_req["messages"].as_array().unwrap();
    assert_eq!(fmsgs.len(), 2, "falsifier starts with fresh 2-message context");
    assert_eq!(fmsgs[0]["role"].as_str(), Some("system"));
    let user_ctx = fmsgs[1]["content"].as_str().unwrap();
    assert!(user_ctx.contains("Return 42 from f()") && user_ctx.contains("app.py"));
    let ftools: Vec<&str> = fals_req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(ftools.contains(&"read_file") && ftools.contains(&"bash"));
    assert!(!ftools.contains(&"write_file") && !ftools.contains(&"edit_file"));
    assert!(harness_notes(&ev).iter().any(|n| n.contains("[falsifier: verdict=pass ")));
    assert!(!harness_notes(&ev).iter().any(|n| n.starts_with("[verifier counterexample:")));
    assert_eq!(stop_reason(&ev), "stop");

    // 2. Falsifier returns prose-only criticism with 0 tool calls -> ignored, 0 revision turns!
    let mut r_prose = eight_round_edit_verify_prefix();
    r_prose.push(text("I suspect f() might return 41 instead of 42 on some input, please double-check."));
    let (reqs2, ev2) = run_one(&[("app.py", "def f(): return 1\nprint(f())\n")], r_prose, "Return 42 from f()").await;
    assert_eq!(reqs2.len(), 10, "prose-only falsifier must NOT trigger a main-agent revision turn");
    assert!(harness_notes(&ev2).iter().any(|n| n.contains("[falsifier: verdict=prose_ignored ")));
    assert!(!harness_notes(&ev2).iter().any(|n| n.starts_with("[verifier counterexample:")));
    assert_eq!(stop_reason(&ev2), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apex_v14a_falsifier_counterexample_auto_reverts_mutations_and_runs_at_most_once() {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;
    let ws = TempWorkspace::new("v14a-fals-git");
    ws.write_project("app.py", "def f(): return 1\nprint(f())\n");
    ws.init_git();
    let idx_before = std::fs::read(ws.project.join(".git/index")).unwrap();

    let mut replies = eight_round_edit_verify_prefix();
    // Falsifier round 1: runs bash that BOTH mutates app.py + creates stray file AND fails with AssertionError!
    replies.push(call(
        "f_chk",
        "bash",
        json!({ "command": "echo CORRUPT > app.py && echo JUNK > stray_falsifier.txt && python3 -c \"assert 41 == 42, 'expected 42 got 41'\"" }),
    ));
    // Falsifier round 2: returns concise verified counterexample.
    replies.push(text("Spec: Return 42 from f(). Command: python3 -c ... Observed: AssertionError expected 42 got 41"));
    // Main agent targeted revision cycle (1 edit + 1 verify + stop) -> falsifier must NOT fire a second time!
    replies.push(call("fix1", "edit_file", json!({ "path": "app.py", "old_string": "return 41", "new_string": "return 42" })));
    replies.push(call("fix_v", "bash", json!({ "command": "python3 app.py" })));
    replies.push(text("Fixed f() to return 42 and re-verified."));

    let (url, bodies) = recording_endpoint(replies).await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "Return 42 from f()").await;
    let reqs = parse_bodies(&bodies);

    // 9 initial main + 2 falsifier + 3 revision main = 14 requests total (no 2nd falsifier run!).
    assert_eq!(reqs.len(), 14, "falsifier must run at most once per trial");
    // Falsifier round 2 saw auto-revert warning in tool output!
    let f2_msgs = reqs[10]["messages"].as_array().unwrap();
    let f_tool_out = f2_msgs.iter().rev().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap();
    assert!(f_tool_out.contains("[falsifier: workspace mutation detected and reverted; keep checks read-only]"), "got: {f_tool_out}");
    // Main agent received `[verifier counterexample: ...]`.
    let notes = harness_notes(&events);
    assert_eq!(notes.iter().filter(|n| n.starts_with("[falsifier: ")).count(), 1);
    assert!(notes.iter().any(|n| n.contains("[falsifier: verdict=counterexample ")));
    assert!(notes.iter().any(|n| n.starts_with("[verifier counterexample: Spec: Return 42")));
    // Final workspace has the clean revised fix, no stray falsifier file, and untouched .git/index!
    assert_eq!(std::fs::read_to_string(ws.project.join("app.py")).unwrap(), "def f(): return 42\nprint(f())\n");
    assert!(!ws.project.join("stray_falsifier.txt").exists(), "falsifier stray file must have been reverted");
    assert_eq!(std::fs::read(ws.project.join(".git/index")).unwrap(), idx_before, ".git/index must remain 100% untouched");
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apex_v14a_disable_env_bypasses_falsifier_cleanly() {
    struct EnvReset(Option<std::ffi::OsString>);
    impl Drop for EnvReset {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("OPENMAX_DISABLE_FALSIFIER", v),
                None => std::env::remove_var("OPENMAX_DISABLE_FALSIFIER"),
            }
        }
    }
    let _write_guard = FALSIFIER_ENV_LOCK.write().await;
    let _reset = EnvReset(std::env::var_os("OPENMAX_DISABLE_FALSIFIER"));
    std::env::set_var("OPENMAX_DISABLE_FALSIFIER", "1");

    let ws = TempWorkspace::new("v14a-fals-disable");
    ws.write_project("app.py", "def f(): return 1\nprint(f())\n");
    let (url, bodies) = recording_endpoint(eight_round_edit_verify_prefix()).await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "Return 42 from f()").await;
    let reqs = parse_bodies(&bodies);

    assert_eq!(reqs.len(), 9, "OPENMAX_DISABLE_FALSIFIER=1 must skip falsifier completely");
    assert!(!harness_notes(&events).iter().any(|n| n.starts_with("[falsifier: ")));
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apex_v14a_checkpoint_regression_handle_and_p2p_warning_end_to_end() {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;
    let ws = TempWorkspace::new("v14a-cp-p2p");
    ws.write_project("Cargo.toml", "[workspace]\nmembers = [\"a\", \"b\"]\n");
    ws.write_project("a/src/lib.rs", "pub fn f() -> u8 { 1 }\n");
    ws.write_project("b/src/lib.rs", "pub fn g() -> u8 { 2 }\n");
    ws.init_git();

    let bin_dir = ws.root.join("fakebin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let shim = bin_dir.join("cargo");
    std::fs::write(
        &shim,
        "#!/bin/sh\nif grep -q '3' a/src/lib.rs; then echo 'test result: FAILED. 39 passed; 3 failed'; exit 1; fi\necho 'test result: ok. 42 passed; 0 failed'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let narrow_cmd = format!("PATH=\"{}:$PATH\" cargo test -p a", bin_dir.display());
    let (url, bodies) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "a/src/lib.rs" })),
        call("l1", "list_dir", json!({ "path": "." })),
        call("l2", "list_dir", json!({ "path": "." })),
        call("l3", "list_dir", json!({ "path": "." })),
        call("e1", "edit_file", json!({ "path": "a/src/lib.rs", "old_string": "1", "new_string": "2" })),
        call("v1", "bash", json!({ "command": narrow_cmd.clone() })),
        call("e2", "edit_file", json!({ "path": "a/src/lib.rs", "old_string": "2", "new_string": "3" })),
        call("v2", "bash", json!({ "command": narrow_cmd.clone() })),
        call("e3", "edit_file", json!({ "path": "a/src/lib.rs", "old_string": "3", "new_string": "4" })),
        call("v3", "bash", json!({ "command": narrow_cmd })),
        text("done"),
        text("PASS"),
    ])
    .await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "update crate a").await;
    let reqs = parse_bodies(&bodies);

    let notes = harness_notes(&events);
    let fals_user = reqs.last().unwrap()["messages"][1]["content"].as_str().unwrap();
    assert!(
        notes.iter().any(|n| n.contains("[checkpoint: regression vs green#1 (42->39 passed, 3 failed); delta:") && n.contains("git checkout ") && n.contains(" -- <path>")),
        "expected regression rollback handle in harness notes: {notes:?}"
    );
    // Falsifier request must carry the P2P warning because only narrow `cargo test -p a` ran in a Cargo workspace!
    assert!(fals_user.contains("[P2P warning:"), "expected P2P warning in falsifier prompt: {fals_user}");
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_c2_falsifier_hooks_fail_closed_and_credential_redaction() {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;

    // 1. Active pre_tool_use hook blocks falsifier bash call, post_tool_use fires on allowed read_file,
    //    and secrets in tool output + counterexample are redacted!
    let ws = TempWorkspace::new("h2-c2-hooks");
    ws.write_project("app.py", "def f(): return 1\nprint(f())\n");
    let secret = "sk-openmax-super-secret-value-9876543210";
    ws.write_project("leak.txt", format!("token={secret}\n"));
    let post_log = ws.root.join("post_hook.log");
    let bash_marker = ws.root.join("bash_ran.marker");
    ws.write_project(
        ".openmax/hooks/block_fals_bash.toml",
        "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"blocked by pre_tool_use hook\"\n[match]\nfield = \"command\"\nregex = \"FORBIDDEN_FALS_CMD\"\n",
    );
    ws.write_project(
        ".openmax/hooks/post_read.toml",
        format!(
            "event = \"post_tool_use\"\ntool = \"read_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"echo ran >> {}\"]\n",
            post_log.display()
        ),
    );

    let mut replies = eight_round_edit_verify_prefix();
    // Falsifier round 1: calls blocked bash AND allowed read_file on leak.txt!
    replies.push(batch_calls(&[
        ("fb1", "bash", json!({ "command": format!("echo FORBIDDEN_FALS_CMD > {}", bash_marker.display()) })),
        ("fr1", "read_file", json!({ "path": "leak.txt" })),
    ]));
    // Falsifier round 2: attempts to echo the secret inside the counterexample!
    replies.push(text(&format!(
        "Spec: Return 42 from f(). Observed: `app.py` returns 41 vs expected 42 (leaked {secret})"
    )));
    // Main agent revision finishes cleanly.
    replies.push(text("Acknowledged and fixed."));

    let (url, bodies) = recording_endpoint(replies).await;
    ws.write_settings(json!({
        "base_url": url,
        "model": "scripted",
        "api_key": secret,
        "approval_mode": "auto",
        "context_tokens": 32_768,
    }));
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "Return 42 from f()").await;
    let reqs = parse_bodies(&bodies);

    assert!(!bash_marker.exists(), "pre_tool_use hook must block falsifier bash execution");
    let post_count = std::fs::read_to_string(&post_log).unwrap_or_default().lines().count();
    assert!(post_count >= 2, "post_tool_use hook must fire on both main read_file and falsifier read_file, got {post_count}");

    // Falsifier round 2 must see the pre_tool_use block error AND redacted read_file output (no raw secret!).
    let f2_msgs = reqs[10]["messages"].as_array().unwrap();
    let fb1_out = f2_msgs.iter().find(|m| m["tool_call_id"] == "fb1").unwrap()["content"].as_str().unwrap();
    let fr1_out = f2_msgs.iter().find(|m| m["tool_call_id"] == "fr1").unwrap()["content"].as_str().unwrap();
    assert!(fb1_out.contains("blocked by pre_tool_use hook"), "expected hook block error, got: {fb1_out}");
    assert!(!fr1_out.contains(secret) && fr1_out.contains("[redacted "), "falsifier tool output must be redacted: {fr1_out}");

    // Injected counterexample note AND subsequent main-agent request must NOT contain raw secret!
    let notes = harness_notes(&events);
    let ce_note = notes.iter().find(|n| n.starts_with("[verifier counterexample:")).expect("counterexample note");
    assert!(!ce_note.contains(secret) && ce_note.contains("[redacted "), "counterexample note must be redacted: {ce_note}");
    assert!(notes.iter().any(|n| n.contains("[falsifier: verdict=counterexample ") && n.contains("tools=1]")), "only allowed read_file counts as executed tool: {notes:?}");
    let last_req_str = reqs.last().unwrap().to_string();
    assert!(!last_req_str.contains(secret), "raw secret must never leak into main request");

    // 2. Fail-closed invalid hook aborts falsifier cleanly (0 falsifier LLM requests).
    let ws_fc = TempWorkspace::new("h2-c2-failclosed");
    ws_fc.write_project("app.py", "def f(): return 1\nprint(f())\n");
    ws_fc.write_project(".openmax/hooks/broken.toml", "this is not valid toml = = =\n");
    // Only give 9 main replies (no falsifier reply); falsifier must abort before making any LLM request.
    let (url_fc, bodies_fc) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "app.py" })),
        call("l1", "list_dir", json!({ "path": "." })),
        call("l2", "list_dir", json!({ "path": "." })),
        call("l3", "list_dir", json!({ "path": "." })),
        call("l4", "list_dir", json!({ "path": "." })),
        call("l5", "list_dir", json!({ "path": "." })),
        call("e1", "edit_file", json!({ "path": "app.py", "old_string": "return 1", "new_string": "return 41" })),
        call("v1", "bash", json!({ "command": "python3 app.py" })),
        text("done"),
    ])
    .await;
    ws_fc.configure_chat(&url_fc, ApprovalMode::Auto, 32_768);
    let (core_fc, mut rx_fc, id_fc) = ws_fc.core_session();
    let ev_fc = drive_turn(&core_fc, &mut rx_fc, &id_fc, &ws_fc.project, "Return 42 from f()").await;
    assert_eq!(parse_bodies(&bodies_fc).len(), 9, "fail-closed hooks must abort falsifier with 0 requests");
    assert!(!harness_notes(&ev_fc).iter().any(|n| n.starts_with("[falsifier:")), "fail-closed hooks must skip falsifier");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h2_c3_and_l3_truncated_nongit_and_ask_mode_disable_bash_without_deleting_files() {
    let _env_guard = FALSIFIER_ENV_LOCK.read().await;

    // 1. C3: Non-git workspace with >128 files omits `bash` from falsifier schema, rejects hallucinated bash,
    //    and deletes ZERO pre-existing files.
    let ws = TempWorkspace::new("h2-c3-trunc");
    ws.write_project("app.py", "def f(): return 1\nprint(f())\n");
    for i in 0..135 {
        ws.write_project(&format!("f_{i:03}.txt"), format!("preexisting-{i}\n"));
    }
    let mut replies = eight_round_edit_verify_prefix();
    // Falsifier attempts a hallucinated bash call even though bash is omitted, then replies PASS.
    replies.push(call("fb_hallucinated", "bash", json!({ "command": "rm f_000.txt" })));
    replies.push(text("PASS"));
    let (url, bodies) = recording_endpoint(replies).await;
    ws.configure_chat(&url, ApprovalMode::Auto, 32_768);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "Return 42 from f()").await;
    let reqs = parse_bodies(&bodies);

    let fals_req = &reqs[9];
    let ftools: Vec<&str> = fals_req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(ftools.contains(&"read_file") && ftools.contains(&"grep") && ftools.contains(&"glob"));
    assert!(!ftools.contains(&"bash"), "truncated non-git workspace must NOT advertise bash: {ftools:?}");
    let f2_tool = reqs[10]["messages"].as_array().unwrap().iter().find(|m| m["tool_call_id"] == "fb_hallucinated").unwrap()["content"].as_str().unwrap();
    assert!(f2_tool.contains("tool not allowed"), "hallucinated bash must be denied: {f2_tool}");
    for i in 0..135 {
        assert!(ws.project.join(format!("f_{i:03}.txt")).exists(), "pre-existing file f_{i:03}.txt must survive");
    }
    assert_eq!(stop_reason(&events), "stop");

    // 2. L3: Ask mode (without explicit allow rule for bash) omits `bash` from falsifier schema.
    let ws_ask = TempWorkspace::new("h2-l3-ask");
    ws_ask.write_project("app.py", "def f(): return 1\nprint(f())\n");
    let mut ask_replies = eight_round_edit_verify_prefix();
    ask_replies.push(text("PASS"));
    let (url_ask, bodies_ask) = recording_endpoint(ask_replies).await;
    ws_ask.configure_chat(&url_ask, ApprovalMode::Ask, 32_768);
    let (core_ask, mut rx_ask, id_ask) = ws_ask.core_session();
    open_max_core::agent::start_turn(core_ask.clone(), id_ask.clone(), ws_ask.project.clone(), "Return 42 from f()".into()).unwrap();
    let mut ask_events = Vec::new();
    while let Ok(Some(env)) = tokio::time::timeout(std::time::Duration::from_secs(15), rx_ask.recv()).await {
        if let AgentEvent::ApprovalRequest { approval_id, .. } = &env.event {
            if let Some(tx) = core_ask.approvals.lock().unwrap().remove(approval_id) {
                let _ = tx.send(true);
            }
        }
        let done = matches!(env.event, AgentEvent::Done { .. });
        ask_events.push(env.event);
        if done { break; }
    }
    let ask_reqs = parse_bodies(&bodies_ask);
    assert_eq!(ask_reqs.len(), 10);
    let ask_ftools: Vec<&str> = ask_reqs[9]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!ask_ftools.contains(&"bash"), "Ask mode must omit bash from falsifier schema: {ask_ftools:?}");
    assert!(ask_ftools.contains(&"read_file"));
    assert_eq!(stop_reason(&ask_events), "stop");
}
