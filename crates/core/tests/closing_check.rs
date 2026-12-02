#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;

use common::{drive_turn, recording_endpoint};
use open_max_core::{sessions, state::Core, types::AgentEvent};
use serde_json::{json, Value};

const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

fn text(reply: &str) -> Value {
    json!({
        "choices": [{
            "message": { "role": "assistant", "content": reply },
            "finish_reason": "stop"
        }]
    })
}

fn configure(data: &Path, project: &Path, url: &str) {
    std::fs::create_dir_all(data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        json!({
            "base_url": url,
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 32768
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failing_bash_in_long_turn_triggers_closing_check_once() {
    let dir = std::env::temp_dir().join(format!("omx-closing-bash-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "before\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("c1", "read_file", json!({ "path": "a.txt" })),
        call("c2", "write_file", json!({ "path": "a.txt", "content": "after\n" })),
        call("c3", "bash", json!({ "command": "exit 1" })),
        text("initial stop"),
        call("c4", "bash", json!({ "command": "true" })),
        text("verified and done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "update a.txt and verify").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 6, "3 tool rounds, 1 intercepted stop, 1 fix round, 1 clean stop");
    let fifth: Value = serde_json::from_str(&bodies[4]).unwrap();
    let last_msg = fifth["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["role"], "user");
    assert_eq!(last_msg["content"], FAILING_BASH_NOTE);

    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == FAILING_BASH_NOTE => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(closing_notes.len(), 1, "closing check emits once: {closing_notes:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unverified_edit_after_bash_triggers_closing_check_once() {
    let dir = std::env::temp_dir().join(format!("omx-closing-edit-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("c1", "bash", json!({ "command": "true" })),
        call("c2", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
        call("c3", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
        text("edits done"),
        text("confirmed done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "update a.txt").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 5, "3 tool rounds, 1 intercepted stop, 1 final stop");
    let fifth: Value = serde_json::from_str(&bodies[4]).unwrap();
    let last_msg = fifth["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["role"], "user");
    assert_eq!(last_msg["content"], UNVERIFIED_EDIT_NOTE);

    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(closing_notes.len(), 1, "closing check emits once: {closing_notes:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_two_round_turn_and_meta_writes_never_trigger_closing_check() {
    let dir = std::env::temp_dir().join(format!("omx-closing-short-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("c1", "write_file", json!({ "path": "a.txt", "content": "quick\n" })),
        text("done"),
        call("c2", "bash", json!({ "command": "true" })),
        call("c3", "write_file", json!({ "path": ".openmax/memory/note.md", "content": "# memo\n" })),
        call("c4", "write_file", json!({ "path": ".agents/skills/demo/SKILL.md", "content": "---\nname: demo\ndescription: demo\n---\n" })),
        text("meta done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let mut events = drive_turn(&core, &mut rx, &id, &project, "write a.txt").await;
    events.extend(drive_turn(&core, &mut rx, &id, &project, "save harness notes").await);

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 6, "short turn and meta-only writes finish without closing check");
    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. }
                if text == FAILING_BASH_NOTE || text == UNVERIFIED_EDIT_NOTE =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(closing_notes.is_empty(), "emits no closing check: {closing_notes:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_exit_one_after_passing_bash_does_not_trigger_closing_check() {
    let dir = std::env::temp_dir().join(format!("omx-closing-probe-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("c1", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
        call("c2", "bash", json!({ "command": "true" })),
        call("c3", "bash", json!({ "command": "exit 1" })),
        text("verified and clean"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "edit and verify").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 4, "post-pass empty exit-1 probe should not trigger an extra turn");
    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. }
                if text == FAILING_BASH_NOTE || text == UNVERIFIED_EDIT_NOTE =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(closing_notes.is_empty(), "emits no closing check: {closing_notes:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_failure_after_passing_bash_and_edit_after_failure_trigger_expected_notes() {
    let dir = std::env::temp_dir().join(format!("omx-closing-real-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("c1", "write_file", json!({ "path": "a.txt", "content": "v2\n" })),
        call("c2", "bash", json!({ "command": "true" })),
        call("c3", "bash", json!({ "command": "echo test failed >&2; exit 1" })),
        text("done"),
        text("explained"),
        call("c4", "read_file", json!({ "path": "a.txt" })),
        call("c5", "bash", json!({ "command": "exit 2" })),
        call("c6", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
        text("edited"),
        text("confirmed"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let first = drive_turn(&core, &mut rx, &id, &project, "turn 1").await;
    let second = drive_turn(&core, &mut rx, &id, &project, "turn 2").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 10);
    assert!(first.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == FAILING_BASH_NOTE)));
    assert!(second.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)));
    assert!(matches!(second.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn three_identical_executed_failures_emit_pivot_note_once_and_ignore_refusals() {
    const PIVOT_NOTE: &str = "[note: this exact failure repeated 3 times; step back, verify your assumptions, and try a different approach.]";
    let dir = std::env::temp_dir().join(format!("omx-pivot-streak-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    // Four identical failures fire pivot once on strike 3 (not 1, 2, or 4);
    // a succeeding call resets the streak so 3 more identical failures fire once again.
    let fail = |id: &str| call(id, "bash", json!({ "command": "echo boom >&2; exit 1" }));
    let (url, bodies) = recording_endpoint(vec![
        fail("f1"),
        fail("f2"),
        fail("f3"),
        fail("f4"),
        call("ok1", "bash", json!({ "command": "true" })),
        fail("f5"),
        fail("f6"),
        fail("f7"),
        text("done"),
        text("acknowledged"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data.clone()).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "run failing loop").await;

    let pivot_events: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == PIVOT_NOTE => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(pivot_events.len(), 2, "fires once per 3-failure streak: {pivot_events:?}");

    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let tool_msg = |req_idx: usize, call_id: &str| -> String {
        reqs[req_idx]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(!tool_msg(1, "f1").contains(PIVOT_NOTE));
    assert!(!tool_msg(2, "f2").contains(PIVOT_NOTE));
    assert!(tool_msg(3, "f3").contains(PIVOT_NOTE), "strike 3 appends pivot note");
    assert!(!tool_msg(4, "f4").contains(PIVOT_NOTE), "strike 4 must not repeat pivot note");
    assert!(tool_msg(8, "f7").contains(PIVOT_NOTE), "second streak after success fires at strike 3");

    // Refused (unexecuted) mutating calls in readonly mode never trigger the pivot note.
    let (ro_url, _) = recording_endpoint(vec![fail("r1"), fail("r2"), fail("r3"), text("done")]).await;
    let ro_data = dir.join("ro_data");
    configure(&ro_data, &project, &ro_url);
    std::fs::write(
        ro_data.join("settings.json"),
        json!({
            "base_url": ro_url,
            "model": "scripted",
            "approval_mode": "readonly",
            "context_tokens": 32768
        })
        .to_string(),
    )
    .unwrap();
    let (ro_core, mut ro_rx) = Core::new(ro_data).unwrap();
    let ro_id = sessions::create(&ro_core, project.display().to_string()).unwrap().id;
    let ro_events = drive_turn(&ro_core, &mut ro_rx, &ro_id, &project, "try bash in readonly").await;
    let _ = std::fs::remove_dir_all(dir);
    assert!(
        !ro_events.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == PIVOT_NOTE)),
        "refused calls must never count as identical tool failures"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_batch_failures_track_pivot_streak_and_reset_prior_serial_streak() {
    const PIVOT_NOTE: &str = "[note: this exact failure repeated 3 times; step back, verify your assumptions, and try a different approach.]";
    let batch_calls = |items: &[(&str, &str, Value)]| -> Value {
        let calls: Vec<Value> = items
            .iter()
            .map(|(id, name, args)| {
                json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                })
            })
            .collect();
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "", "tool_calls": calls },
                "finish_reason": "tool_calls"
            }]
        })
    };

    // Three identical failing read_file calls in a single concurrent batch fire the pivot tip once.
    let dir = std::env::temp_dir().join(format!("omx-batch-pivot-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        batch_calls(&[
            ("b1", "read_file", json!({ "path": "missing.txt" })),
            ("b2", "read_file", json!({ "path": "missing.txt" })),
            ("b3", "read_file", json!({ "path": "missing.txt" })),
        ]),
        text("done"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "batch identical failures").await;

    let pivots: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == PIVOT_NOTE => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(pivots.len(), 1, "3 identical failing calls in one batch fire pivot once: {pivots:?}");
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let b3_msg = reqs[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "b3")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(b3_msg.contains(PIVOT_NOTE), "pivot note appended on 3rd failing batch item: {b3_msg}");

    // A different failure inside a concurrent batch resets an earlier serial failure streak.
    let fail_bash = |id: &str| call(id, "bash", json!({ "command": "echo boom >&2; exit 1" }));
    let (url2, _) = recording_endpoint(vec![
        fail_bash("s1"),
        fail_bash("s2"),
        batch_calls(&[
            ("d1", "read_file", json!({ "path": "missing_a.txt" })),
            ("d2", "read_file", json!({ "path": "missing_b.txt" })),
        ]),
        fail_bash("s3"),
        text("done"),
        text("explained"),
    ])
    .await;
    let data2 = dir.join("data2");
    configure(&data2, &project, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, project.display().to_string()).unwrap().id;
    let events2 = drive_turn(&core2, &mut rx2, &id2, &project, "batch resets serial streak").await;
    let _ = std::fs::remove_dir_all(dir);

    assert!(
        !events2.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == PIVOT_NOTE)),
        "different batch failures must reset an earlier serial failure streak"
    );
    assert!(matches!(events2.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_plane_salient_tips_and_shallow_validation_in_turn_loop() {
    const DIAG_NOTE: &str = "[note: the same error repeated across steps; stop patching around it, inspect the underlying contract or environment once, and change approach.]";
    const NON_FAILFAST: &str = "[note: non-fail-fast shell checks separated by ';' followed by echo/printf can mask earlier failures with exit 0; use 'set -e', '&&', or '|| exit 1' so mismatches fail loudly.]";
    let dir = std::env::temp_dir().join(format!("omx-control-plane-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v0\n").unwrap();
    std::fs::write(project.join("b.txt"), "v0\n").unwrap();
    let project = project.canonicalize().unwrap();

    let mut script = vec![
        call("c1", "bash", json!({ "command": "true" })),
        call("c2", "bash", json!({ "command": "sh -c \"echo 'AssertionError: bad value 1'\"" })),
        call("c3", "bash", json!({ "command": "sh -c \"echo 'AssertionError: bad value 2'\"" })),
        call("c4", "bash", json!({ "command": "sh -c \"echo 'AssertionError: bad value 3'\"" })),
        call("c5", "bash", json!({ "command": "diff a.txt b.txt; echo checked" })),
        call("c6", "bash", json!({ "command": "diff a.txt b.txt; printf done" })),
    ];
    for i in 1..=9 {
        let path = if i == 1 { "./a.txt" } else { "a.txt" };
        script.push(call(&format!("e{i}"), "write_file", json!({ "path": path, "content": format!("v{i}\n") })));
    }
    script.push(call("s1", "bash", json!({ "command": "ls -la && cat a.txt" })));
    script.push(text("all done"));
    script.push(text("verified"));

    let (url, bodies) = recording_endpoint(script).await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "exercise control plane").await;
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs.len(), 18, "shallow inspect after edits must still trigger closing check");
    let tool_msg = |req_idx: usize, call_id: &str| -> String {
        reqs[req_idx]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(tool_msg(3, "c3").contains(DIAG_NOTE), "2-strike ok=true diagnostic emits once");
    assert!(!tool_msg(4, "c4").contains(DIAG_NOTE), "3rd strike must not re-emit diagnostic note");
    assert!(tool_msg(5, "c5").contains(NON_FAILFAST), "non-fail-fast shell check emits once");
    assert!(!tool_msg(6, "c6").contains(NON_FAILFAST), "non-fail-fast note emits at most once");
    assert!(tool_msg(14, "e8").contains("a.txt has been edited 8 times"), "8th edit emits thrash note");
    assert!(!tool_msg(15, "e9").contains("a.txt has been edited 8 times"), "9th edit must not re-emit");

    let count_note = |pred: &dyn Fn(&str) -> bool| -> usize {
        events.iter().filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if pred(text))).count()
    };
    assert_eq!(count_note(&|t| t == DIAG_NOTE), 1);
    assert_eq!(count_note(&|t| t == NON_FAILFAST), 1);
    assert_eq!(count_note(&|t| t.contains("a.txt has been edited 8 times")), 1);
    assert_eq!(count_note(&|t| t == UNVERIFIED_EDIT_NOTE), 1);
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_file_edits_and_bash_edits_trigger_closing_check_and_compound_verify_clears_it() {
    let dir = std::env::temp_dir().join(format!("omx-closing-m11-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    // Turn 1 (Bug B): 3 rounds of file edits with zero bash calls -> triggers UNVERIFIED_EDIT_NOTE.
    // Turn 2 (Bug A): bash edit (`sed -i` / `echo >`) without subsequent test -> triggers UNVERIFIED_EDIT_NOTE.
    // Turn 3 (Compound): `echo > a.txt && true` verifies in same bash call -> stays silent.
    let (url, bodies) = recording_endpoint(vec![
        // Turn 1
        call("t1_1", "read_file", json!({ "path": "a.txt" })),
        call("t1_2", "edit_file", json!({ "path": "a.txt", "old_string": "v1", "new_string": "v2" })),
        call("t1_3", "edit_file", json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" })),
        text("done without testing"),
        call("t1_4", "bash", json!({ "command": "true" })),
        text("verified t1"),
        // Turn 2
        call("t2_1", "read_file", json!({ "path": "a.txt" })),
        call("t2_2", "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 5 })),
        call("t2_3", "bash", json!({ "command": "echo v4 > a.txt" })),
        text("done after bash edit"),
        text("confirmed t2"),
        // Turn 3
        call("t3_1", "read_file", json!({ "path": "a.txt" })),
        call("t3_2", "read_file", json!({ "path": "a.txt", "offset": 1, "limit": 5 })),
        call("t3_3", "bash", json!({ "command": "echo v5 > a.txt && true" })),
        text("edited and verified in one call"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let e1 = drive_turn(&core, &mut rx, &id, &project, "turn 1").await;
    let e2 = drive_turn(&core, &mut rx, &id, &project, "turn 2").await;
    let e3 = drive_turn(&core, &mut rx, &id, &project, "turn 3").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    let has_edit_note = |ev: &[AgentEvent]| {
        ev.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE))
    };
    assert_eq!(reqs, 15, "turn 1 (6) + turn 2 (5) + turn 3 (4) = 15 requests");
    assert!(has_edit_note(&e1), "silent edit turn with no bash must emit closing check");
    assert!(has_edit_note(&e2), "pure bash edit without verification must emit closing check");
    assert!(!has_edit_note(&e3), "compound bash edit && check must stay silent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unchanged_read_dedup_in_serial_batch_edit_and_post_compaction() {
    let dir = std::env::temp_dir().join(format!("omx-read-dedup-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "alpha\nbeta\ngamma\n").unwrap();
    std::fs::write(project.join("b.txt"), "one\ntwo\n").unwrap();
    std::fs::write(project.join("c.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
    let project = project.canonicalize().unwrap();

    let batch_calls = |items: &[(&str, &str, Value)]| -> Value {
        let calls: Vec<Value> = items
            .iter()
            .map(|(id, name, args)| {
                json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                })
            })
            .collect();
        json!({
            "choices": [{
                "message": { "role": "assistant", "content": "", "tool_calls": calls },
                "finish_reason": "tool_calls"
            }]
        })
    };

    let (url, bodies) = recording_endpoint(vec![
        // 1. Initial read of a.txt -> full text.
        call("r1", "read_file", json!({ "path": "a.txt" })),
        // 2. Repeated unchanged read of a.txt -> compact stub.
        call("r2", "read_file", json!({ "path": "a.txt" })),
        // 3. Subrange of already-covered a.txt -> compact stub.
        call("r3", "read_file", json!({ "path": "a.txt", "offset": 2, "limit": 2 })),
        // 3b. Partial read of c.txt followed by extending window -> full text for extension.
        call("rc1", "read_file", json!({ "path": "c.txt", "offset": 1, "limit": 2 })),
        call("rc2", "read_file", json!({ "path": "c.txt", "offset": 2, "limit": 3 })),
        // 4. Inspect bash does NOT invalidate ReadCache.
        call("b_ls", "bash", json!({ "command": "ls -la" })),
        call("r4", "read_file", json!({ "path": "a.txt" })),
        // 5. Edit a.txt invalidates a.txt -> next read returns fresh content.
        call("e1", "edit_file", json!({ "path": "a.txt", "old_string": "beta", "new_string": "BETA" })),
        call("r5", "read_file", json!({ "path": "a.txt" })),
        // 6. Batch containing already-cached a.txt AND two duplicate reads of b.txt.
        batch_calls(&[
            ("br_a", "read_file", json!({ "path": "a.txt" })),
            ("br_b1", "read_file", json!({ "path": "b.txt" })),
            ("br_b2", "read_file", json!({ "path": "b.txt" })),
        ]),
        // 7. Non-inspect bash that does not touch b.txt keeps ReadCache warm;
        //    bash that modifies b.txt invalidates it via on-disk SHA-256 verification.
        call("b_chk", "bash", json!({ "command": "true" })),
        call("r6", "read_file", json!({ "path": "b.txt" })),
        call("b_mut", "bash", json!({ "command": "printf 'ONE\\ntwo\\n' > b.txt" })),
        call("r7", "read_file", json!({ "path": "b.txt" })),
        text("all done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let _ = drive_turn(&core, &mut rx, &id, &project, "test read dedup").await;
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);

    let last_msgs = reqs.last().unwrap()["messages"].as_array().unwrap();
    let reply = |call_id: &str| -> &str {
        last_msgs
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };

    fn strip_rev(s: &str) -> &str {
        if s.starts_with("[rev:") {
            s.split_once('\n').map(|(_, rest)| rest).unwrap_or(s)
        } else {
            s
        }
    }
    assert!(reply("r1").starts_with("[rev:") && strip_rev(reply("r1")) == "1 alpha\n2 beta\n3 gamma\n", "{}", reply("r1"));
    assert_eq!(
        reply("r2"),
        "[unchanged: a.txt (lines 1-3) is already in context above; edit directly or pass a different offset/limit]"
    );
    assert!(
        strip_rev(reply("r3")).starts_with("2 beta\n3 gamma\n"),
        "narrow targeted read (<= 60 lines) must return exact requested lines verbatim: {}",
        reply("r3")
    );
    assert!(strip_rev(reply("rc1")).starts_with("1 l1\n2 l2\n"), "partial read returns lines 1-2: {}", reply("rc1"));
    assert!(strip_rev(reply("rc2")).starts_with("2 l2\n3 l3\n4 l4\n"), "extending window past cached end must return full text: {}", reply("rc2"));
    assert!(reply("r4").starts_with("[unchanged: a.txt (lines 1-3)"), "inspect bash must keep cache: {}", reply("r4"));
    assert_eq!(strip_rev(reply("r5")), "1 alpha\n2 BETA\n3 gamma\n", "edit must invalidate cache");
    assert!(reply("br_a").starts_with("[unchanged: a.txt (lines 1-3)"), "batch hit on cached a.txt: {}", reply("br_a"));
    assert_eq!(strip_rev(reply("br_b1")), "1 one\n2 two\n", "first batch read of b.txt returns full text");
    assert_eq!(
        reply("br_b2"),
        "[unchanged: b.txt (lines 1-2) is already in context above; edit directly or pass a different offset/limit]",
        "duplicate read in same batch returns stub"
    );
    assert!(
        reply("r6").starts_with("[unchanged: b.txt (lines 1-2)"),
        "non-modifying bash must keep ReadCache warm: {}",
        reply("r6")
    );
    assert_eq!(strip_rev(reply("r7")), "1 ONE\n2 two\n", "bash file modification must invalidate via SHA-256");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_compaction_reread_returns_full_contents_again() {
    let dir = std::env::temp_dir().join(format!("omx-read-compact-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let big: String = (1..=200).map(|i| format!("line_{i:03} {}\n", "x".repeat(45))).collect();
    std::fs::write(project.join("a.txt"), "keep me\n").unwrap();
    for i in 1..=4 {
        std::fs::write(project.join(format!("big{i}.txt")), &big).unwrap();
    }
    let project = project.canonicalize().unwrap();

    // Small context window (12288) triggers one clean compaction after reading big1..big4
    // (protected tail big3+big4 stays well under budget), clearing ReadCache so reading
    // a.txt again after the cut returns full contents.
    let (url, bodies) = recording_endpoint(vec![
        call("r_a1", "read_file", json!({ "path": "a.txt" })),
        call("r_a2", "read_file", json!({ "path": "a.txt" })),
        call("r_b1", "read_file", json!({ "path": "big1.txt" })),
        call("r_b2", "read_file", json!({ "path": "big2.txt" })),
        call("r_b3", "read_file", json!({ "path": "big3.txt" })),
        call("r_b4", "read_file", json!({ "path": "big4.txt" })),
        // Compaction notes reply (plain text)
        text("Changed: none. Open: re-read a.txt."),
        call("r_a3", "read_file", json!({ "path": "a.txt" })),
        text("done"),
    ])
    .await;
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        json!({
            "base_url": url,
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 12288,
            "max_tokens": 1024
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "read and compact").await;
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })),
        "turn must have compacted to test post-compaction cache clear"
    );
    let reply_in = |req_idx: usize, call_id: &str| -> Option<String> {
        reqs[req_idx]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .and_then(|m| m["content"].as_str())
            .map(str::to_string)
    };
    assert!(
        reply_in(1, "r_a1").as_deref().is_some_and(|s| s.starts_with("[rev:") && s.ends_with("]\n1 keep me\n")),
        "{:?}",
        reply_in(1, "r_a1")
    );
    assert!(
        reply_in(2, "r_a2").as_deref().is_some_and(|s| s.starts_with("[unchanged: a.txt (line 1)")),
        "pre-compaction repeat must dedup: {:?}",
        reply_in(2, "r_a2")
    );
    let last_idx = reqs.len() - 1;
    let r_a3 = reply_in(last_idx, "r_a3");
    assert!(
        r_a3.as_deref().is_some_and(|s| s.starts_with("[rev:") && s.ends_with("]\n1 keep me\n") && !s.contains("[unchanged:")),
        "post-compaction read must return full contents again: {r_a3:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m18_control_plane_micro_caps_spin_breaker_bash_thrash_api_diag_and_sleep_guard() {
    const MICRO_NOTE: &str = "[note: consecutive single-call inspections; batch independent reads/queries into parallel tool calls or one combined command, and read whole relevant sections instead of small line slices.]";
    const MICRO_EDIT: &str = "[note: consecutive single-file edits; combine related hunks in one edit_file call and emit independent file edits together in one response before running checks.]";
    const MICRO_BASH: &str = "[note: consecutive single bash commands; combine related checks or setup steps into one chained bash command or short script instead of spending one turn per command.]";
    const SPIN_NOTE: &str = "[note: repeated small inspections on the same file without editing; inspect the full relevant function or section in one command, or synthesize and test your implementation now.]";
    const API_NOTE: &str = "[note: the same API/import error repeated across steps; stop guessing signatures or imports and inspect the installed library's actual source or signature directly once before editing.]";
    const SLEEP_NOTE: &str = "[note: avoid long fixed sleep polls (sleep >= 30s) that waste wall time and evict KV cache; wait on the process/command directly (e.g. wait, timeout, or parallel -j$(nproc)) instead.]";
    let dir = std::env::temp_dir().join(format!("omx-m18-ctrl-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    for i in 1..=7 {
        std::fs::write(project.join(format!("f{i}.txt")), format!("line {i}\n")).unwrap();
    }
    let big: String = (1..=30).map(|i| format!("row {i}\n")).collect();
    std::fs::write(project.join("spin.txt"), &big).unwrap();
    let project = project.canonicalize().unwrap();

    // 1. Short clean turn emits zero risk notes.
    let (short_url, _) = recording_endpoint(vec![
        call("s1", "read_file", json!({ "path": "f1.txt" })),
        call("s2", "edit_file", json!({ "path": "f1.txt", "old_string": "line 1", "new_string": "line 1 ok" })),
        call("s3", "bash", json!({ "command": "true" })),
        text("clean short turn"),
    ])
    .await;
    let short_data = dir.join("short_data");
    configure(&short_data, &project, &short_url);
    let (short_core, mut short_rx) = Core::new(short_data).unwrap();
    let short_id = sessions::create(&short_core, project.display().to_string()).unwrap().id;
    let short_events = drive_turn(&short_core, &mut short_rx, &short_id, &project, "short clean edit").await;
    assert!(
        !short_events.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text.starts_with("[note:"))),
        "short clean turn must emit zero risk notes: {short_events:?}"
    );

    // 2. End-to-end M18/M21 control-plane check:
    //    - 10 single-call slice reads of spin.txt -> MICRO_STEP_NOTE once at sp5 (max 1 fire), SPIN_NOTE at sp10
    //    - 5 single-call edits -> MICRO_EDIT_NOTE once at me5 (not me1..me4)
    //    - 2 TypeError bash calls -> API_DIAG_REPEAT_NOTE at api2
    //    - 2 long-sleep bash calls -> LONG_SLEEP_NOTE one-shot on slp1
    //    - 8 bash edits -> MICRO_BASH_NOTE once at b6 (10th consecutive bash, max 1 fire), bash edit-thrash at b8
    let mut script = Vec::new();
    for i in 1..=10 {
        script.push(call(&format!("sp{i}"), "read_file", json!({ "path": "spin.txt", "offset": i, "limit": 1 })));
    }
    script.extend([
        call("me1", "edit_file", json!({ "path": "f2.txt", "old_string": "line 2", "new_string": "line 2a" })),
        call("me2", "edit_file", json!({ "path": "f3.txt", "old_string": "line 3", "new_string": "line 3a" })),
        call("me3", "edit_file", json!({ "path": "f4.txt", "old_string": "line 4", "new_string": "line 4a" })),
        call("me4", "edit_file", json!({ "path": "f6.txt", "old_string": "line 6", "new_string": "line 6a" })),
        call("me5", "edit_file", json!({ "path": "f7.txt", "old_string": "line 7", "new_string": "line 7a" })),
        call("api1", "bash", json!({ "command": "sh -c \"echo 'TypeError: bad kwarg foo' >&2; exit 1\"" })),
        call("api2", "bash", json!({ "command": "sh -c \"echo 'TypeError: bad kwarg foo' >&2; exit 1\"" })),
        call("slp1", "bash", json!({ "command": "true || sleep 30" })),
        call("slp2", "bash", json!({ "command": "true || sleep 60" })),
    ]);
    for i in 1..=8 {
        script.push(call(&format!("b{i}"), "bash", json!({ "command": format!("echo v{i} > f5.txt && true") })));
    }
    script.push(text("done"));

    let (url, bodies) = recording_endpoint(script).await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "exercise m18 control plane").await;
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);

    let tool_msg = |call_id: &str| -> String {
        reqs.last()
            .unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(!tool_msg("sp3").contains(MICRO_NOTE));
    assert!(tool_msg("sp4").contains(MICRO_NOTE), "4th single-call inspect emits micro-step note once");
    assert!(!tool_msg("sp8").contains(MICRO_NOTE), "micro-step note capped at 1 fire per turn");
    assert!(tool_msg("sp10").contains(SPIN_NOTE), "10th single-call slice on same file emits spin breaker");
    assert!(!tool_msg("me3").contains(MICRO_EDIT));
    assert!(tool_msg("me4").contains(MICRO_EDIT), "4th single-call edit emits micro-edit note");
    assert!(tool_msg("api2").contains(API_NOTE), "2nd TypeError emits API source-inspect note");
    assert!(tool_msg("slp1").contains(SLEEP_NOTE), "first sleep >= 30 emits long-sleep guard");
    assert!(!tool_msg("slp2").contains(SLEEP_NOTE), "long-sleep guard is one-shot");
    assert!(!tool_msg("slp2").contains(MICRO_BASH));
    assert!(tool_msg("b1").contains(MICRO_BASH), "5th consecutive single-call bash emits micro-bash note once");
    assert!(!tool_msg("b8").contains(MICRO_BASH), "micro-bash note capped at 1 fire per turn");
    assert!(tool_msg("b8").contains("8 workspace edits have been made via bash") && tool_msg("b8").contains("prefer edit_file"));
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_bash_pingpong_breaker_fires_on_third_pair_and_caps_at_two() {
    const PINGPONG_NOTE: &str = "[note: repeated edit-then-bash ping-pong; batch independent file edits via edit_file.files or parallel calls, and use edit_file's verify parameter or run one check after the batch.]";
    let dir = std::env::temp_dir().join(format!("omx-pingpong-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    for i in 1..=7 {
        std::fs::write(project.join(format!("p{i}.txt")), format!("v{i}\n")).unwrap();
    }
    let project = project.canonicalize().unwrap();
    let mut script = Vec::new();
    for i in 1..=7 {
        script.push(call(&format!("e{i}"), "edit_file", json!({ "path": format!("p{i}.txt"), "old_string": format!("v{i}"), "new_string": format!("w{i}") })));
        script.push(call(&format!("c{i}"), "bash", json!({ "command": "true" })));
    }
    script.push(text("done"));
    let (url, bodies) = recording_endpoint(script).await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "ping pong test").await;
    let reqs: Vec<Value> = bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir);

    let tool_msg = |call_id: &str| -> String {
        reqs.last().unwrap()["messages"].as_array().unwrap().iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"].as_str().unwrap().to_string()
    };
    assert!(!tool_msg("c2").contains(PINGPONG_NOTE));
    assert!(tool_msg("c3").contains(PINGPONG_NOTE), "3rd edit->bash pair emits ping-pong note");
    assert!(!tool_msg("c5").contains(PINGPONG_NOTE));
    assert!(tool_msg("c6").contains(PINGPONG_NOTE), "6th edit->bash pair emits 2nd ping-pong note");
    assert!(!tool_msg("c7").contains(PINGPONG_NOTE));
    let fires = events.iter().filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == PINGPONG_NOTE)).count();
    assert_eq!(fires, 2, "ping-pong note capped at 2 fires per turn");
}
