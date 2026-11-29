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
