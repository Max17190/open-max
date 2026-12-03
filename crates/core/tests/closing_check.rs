#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;

use common::{drive_turn, recording_endpoint};
use open_max_core::{sessions, state::Core, types::AgentEvent};
use serde_json::{json, Value};

const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";
const ZERO_EDIT_STOP_NOTE: &str = "[harness: no workspace files were modified yet after extensive exploration and this stop looks incomplete. If the task requires editing or creating files, continue now with tool calls; if this is a read-only question, give your complete final answer.]";
const BASH_LOOP_BLOCK_NOTE: &str = "[harness: blocked repeated bash command (6x identical output with unchanged workspace). Change strategy, inspect the target differently, or verify assumptions before retrying.]";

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
        call(
            "c2",
            "write_file",
            json!({ "path": "a.txt", "content": "after\n" }),
        ),
        call("c3", "bash", json!({ "command": "exit 1" })),
        text("initial stop"),
        call("c4", "bash", json!({ "command": "true" })),
        text("verified and done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "update a.txt and verify").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(
        bodies.len(),
        6,
        "3 tool rounds, 1 intercepted stop, 1 fix round, 1 clean stop"
    );
    let fifth: Value = serde_json::from_str(&bodies[4]).unwrap();
    let last_msg = fifth["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["role"], "user");
    assert_eq!(last_msg["content"], FAILING_BASH_NOTE);

    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == FAILING_BASH_NOTE => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        closing_notes.len(),
        1,
        "closing check emits once: {closing_notes:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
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
        call(
            "c2",
            "write_file",
            json!({ "path": "a.txt", "content": "v2\n" }),
        ),
        call(
            "c3",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" }),
        ),
        text("edits done"),
        text("confirmed done"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "update a.txt").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(
        bodies.len(),
        5,
        "3 tool rounds, 1 intercepted stop, 1 final stop"
    );
    let fifth: Value = serde_json::from_str(&bodies[4]).unwrap();
    let last_msg = fifth["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last_msg["role"], "user");
    assert_eq!(last_msg["content"], UNVERIFIED_EDIT_NOTE);

    let closing_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        closing_notes.len(),
        1,
        "closing check emits once: {closing_notes:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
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
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let mut events = drive_turn(&core, &mut rx, &id, &project, "write a.txt").await;
    events.extend(drive_turn(&core, &mut rx, &id, &project, "save harness notes").await);

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(
        bodies.len(),
        6,
        "short turn and meta-only writes finish without closing check"
    );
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
    assert!(
        closing_notes.is_empty(),
        "emits no closing check: {closing_notes:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_exit_one_after_passing_bash_does_not_trigger_closing_check() {
    let dir = std::env::temp_dir().join(format!("omx-closing-probe-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call(
            "c1",
            "write_file",
            json!({ "path": "a.txt", "content": "v2\n" }),
        ),
        call("c2", "bash", json!({ "command": "true" })),
        call("c3", "bash", json!({ "command": "exit 1" })),
        text("verified and clean"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "edit and verify").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(
        bodies.len(),
        4,
        "post-pass empty exit-1 probe should not trigger an extra turn"
    );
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
    assert!(
        closing_notes.is_empty(),
        "emits no closing check: {closing_notes:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_failure_after_passing_bash_and_edit_after_failure_trigger_expected_notes() {
    let dir = std::env::temp_dir().join(format!("omx-closing-real-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call(
            "c1",
            "write_file",
            json!({ "path": "a.txt", "content": "v2\n" }),
        ),
        call("c2", "bash", json!({ "command": "true" })),
        call(
            "c3",
            "bash",
            json!({ "command": "echo test failed >&2; exit 1" }),
        ),
        text("done"),
        text("explained"),
        call("c4", "read_file", json!({ "path": "a.txt" })),
        call("c5", "bash", json!({ "command": "exit 2" })),
        call(
            "c6",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" }),
        ),
        text("edited"),
        text("confirmed"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let first = drive_turn(&core, &mut rx, &id, &project, "turn 1").await;
    let second = drive_turn(&core, &mut rx, &id, &project, "turn 2").await;

    let bodies = bodies.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(bodies.len(), 10);
    assert!(first
        .iter()
        .any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == FAILING_BASH_NOTE)));
    assert!(second.iter().any(
        |e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)
    ));
    assert!(
        matches!(second.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purged_heuristic_coaching_notes_never_fire_on_repeated_reads_edits_or_failures() {
    let dir = std::env::temp_dir().join(format!("omx-no-coaching-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, _) = recording_endpoint(vec![
        call(
            "r1",
            "read_file",
            json!({ "path": "a.txt", "offset": 1, "limit": 1 }),
        ),
        call(
            "r2",
            "read_file",
            json!({ "path": "a.txt", "offset": 2, "limit": 1 }),
        ),
        call(
            "r3",
            "read_file",
            json!({ "path": "a.txt", "offset": 3, "limit": 1 }),
        ),
        call(
            "r4",
            "read_file",
            json!({ "path": "a.txt", "offset": 4, "limit": 1 }),
        ),
        call("f1", "bash", json!({ "command": "echo boom >&2; exit 1" })),
        call("f2", "bash", json!({ "command": "echo boom >&2; exit 1" })),
        call("f3", "bash", json!({ "command": "echo boom >&2; exit 1" })),
        call("ok", "bash", json!({ "command": "true" })),
        text("done cleanly"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "work cleanly").await;
    let _ = std::fs::remove_dir_all(dir);

    let coaching: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } if text.starts_with("[note:") => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        coaching.is_empty(),
        "heuristic coaching notes must be purged: {coaching:?}"
    );
    assert!(
        matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shallow_inspect_bash_after_edit_still_triggers_closing_check() {
    let dir = std::env::temp_dir().join(format!("omx-cc-shallow-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v0\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "a.txt" })),
        call(
            "w1",
            "write_file",
            json!({ "path": "a.txt", "content": "v1\n" }),
        ),
        call("s1", "bash", json!({ "command": "ls -la && cat a.txt" })),
        text("done"),
        text("confirmed"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "edit and inspect").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs, 5);
    assert_eq!(
        events.iter().filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)).count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverting_edit_to_verified_sha256_skips_closing_check() {
    let dir = std::env::temp_dir().join(format!("omx-cc-revert-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call(
            "w1",
            "write_file",
            json!({ "path": "a.txt", "content": "v2\n" }),
        ),
        call("ok", "bash", json!({ "command": "true" })),
        call(
            "e1",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" }),
        ),
        call(
            "e2",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v3", "new_string": "v2" }),
        ),
        text("reverted to verified state"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "edit, verify, try, revert").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(
        reqs, 5,
        "SHA-256 match with verified state skips closing check (4 rounds + stop)"
    );
    assert!(!events.iter().any(
        |e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)
    ));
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
        call(
            "t1_2",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v1", "new_string": "v2" }),
        ),
        call(
            "t1_3",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "v2", "new_string": "v3" }),
        ),
        text("done without testing"),
        call("t1_4", "bash", json!({ "command": "true" })),
        text("verified t1"),
        // Turn 2
        call("t2_1", "read_file", json!({ "path": "a.txt" })),
        call(
            "t2_2",
            "read_file",
            json!({ "path": "a.txt", "offset": 1, "limit": 5 }),
        ),
        call("t2_3", "bash", json!({ "command": "echo v4 > a.txt" })),
        text("done after bash edit"),
        text("confirmed t2"),
        // Turn 3
        call("t3_1", "read_file", json!({ "path": "a.txt" })),
        call(
            "t3_2",
            "read_file",
            json!({ "path": "a.txt", "offset": 1, "limit": 5 }),
        ),
        call(
            "t3_3",
            "bash",
            json!({ "command": "echo v5 > a.txt && true" }),
        ),
        text("edited and verified in one call"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let e1 = drive_turn(&core, &mut rx, &id, &project, "turn 1").await;
    let e2 = drive_turn(&core, &mut rx, &id, &project, "turn 2").await;
    let e3 = drive_turn(&core, &mut rx, &id, &project, "turn 3").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    let has_edit_note = |ev: &[AgentEvent]| {
        ev.iter().any(
            |e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE),
        )
    };
    assert_eq!(
        reqs, 15,
        "turn 1 (6) + turn 2 (5) + turn 3 (4) = 15 requests"
    );
    assert!(
        has_edit_note(&e1),
        "silent edit turn with no bash must emit closing check"
    );
    assert!(
        has_edit_note(&e2),
        "pure bash edit without verification must emit closing check"
    );
    assert!(
        !has_edit_note(&e3),
        "compound bash edit && check must stay silent"
    );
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
        call(
            "r3",
            "read_file",
            json!({ "path": "a.txt", "offset": 2, "limit": 2 }),
        ),
        // 3b. Partial read of c.txt followed by extending window -> full text for extension.
        call(
            "rc1",
            "read_file",
            json!({ "path": "c.txt", "offset": 1, "limit": 2 }),
        ),
        call(
            "rc2",
            "read_file",
            json!({ "path": "c.txt", "offset": 2, "limit": 3 }),
        ),
        // 4. Inspect bash does NOT invalidate ReadCache.
        call("b_ls", "bash", json!({ "command": "ls -la" })),
        call("r4", "read_file", json!({ "path": "a.txt" })),
        // 5. Edit a.txt invalidates a.txt -> next read returns fresh content.
        call(
            "e1",
            "edit_file",
            json!({ "path": "a.txt", "old_string": "beta", "new_string": "BETA" }),
        ),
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
        call(
            "b_mut",
            "bash",
            json!({ "command": "printf 'ONE\\ntwo\\n' > b.txt" }),
        ),
        call("r7", "read_file", json!({ "path": "b.txt" })),
        text("all done"),
        text("confirmed"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let _ = drive_turn(&core, &mut rx, &id, &project, "test read dedup").await;
    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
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
    assert!(
        strip_rev(reply("rc1")).starts_with("1 l1\n2 l2\n"),
        "partial read returns lines 1-2: {}",
        reply("rc1")
    );
    assert!(
        strip_rev(reply("rc2")).starts_with("2 l2\n3 l3\n4 l4\n"),
        "extending window past cached end must return full text: {}",
        reply("rc2")
    );
    assert!(
        reply("r4").starts_with("[unchanged: a.txt (lines 1-3)"),
        "inspect bash must keep cache: {}",
        reply("r4")
    );
    assert_eq!(
        strip_rev(reply("r5")),
        "1 alpha\n2 BETA\n3 gamma\n",
        "edit must invalidate cache"
    );
    assert!(
        reply("br_a").starts_with("[unchanged: a.txt (lines 1-3)"),
        "batch hit on cached a.txt: {}",
        reply("br_a")
    );
    assert_eq!(
        strip_rev(reply("br_b1")),
        "1 one\n2 two\n",
        "first batch read of b.txt returns full text"
    );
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
    assert_eq!(
        strip_rev(reply("r7")),
        "1 ONE\n2 two\n",
        "bash file modification must invalidate via SHA-256"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_compaction_reread_returns_full_contents_again() {
    let dir = std::env::temp_dir().join(format!("omx-read-compact-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let big: String = (1..=200)
        .map(|i| format!("line_{i:03} {}\n", "x".repeat(45)))
        .collect();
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
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "read and compact").await;
    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    let _ = std::fs::remove_dir_all(dir);

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Compacted { .. })),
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
        reply_in(2, "r_a2")
            .as_deref()
            .is_some_and(|s| s.starts_with("[unchanged: a.txt (line 1)")),
        "pre-compaction repeat must dedup: {:?}",
        reply_in(2, "r_a2")
    );
    let last_idx = reqs.len() - 1;
    let r_a3 = reply_in(last_idx, "r_a3");
    assert!(
        r_a3.as_deref()
            .is_some_and(|s| s.starts_with("[rev:") && s.ends_with("]\n1 keep me\n") && !s.contains("[unchanged:")),
        "post-compaction read must return full contents again: {r_a3:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_repo_bash_mutation_and_second_edit_cycle_trigger_closing_check_once_each() {
    let dir = std::env::temp_dir().join(format!("omx-cc-git-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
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
    std::fs::write(project.join("src.txt"), "base\n").unwrap();
    assert!(git(&["add", "."]).status.success());
    assert!(git(&["commit", "-q", "-m", "init"]).status.success());
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "src.txt" })),
        call("b1", "bash", json!({ "command": "echo mutated > src.txt" })),
        call("s1", "bash", json!({ "command": "git status --short" })),
        text("stop cycle 1"),
        call("ok1", "bash", json!({ "command": "true" })),
        call(
            "e2",
            "edit_file",
            json!({ "path": "src.txt", "old_string": "mutated", "new_string": "mutated2" }),
        ),
        text("stop cycle 2"),
        text("confirmed cycle 2"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "two edit cycles").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs, 8, "each edit cycle intercepts once and never loops");
    assert_eq!(
        events.iter().filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)).count(),
        2
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dead_detached_background_daemon_triggers_closing_check_once() {
    let dir = std::env::temp_dir().join(format!("omx-cc-daemon-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    // Start a detached background process that lives ~0.35s, then wait for it to die
    // on a later bash round before stopping.
    let (url, bodies) = recording_endpoint(vec![
        call(
            "d1",
            "bash",
            json!({ "command": "setsid sh -c 'sleep 0.35' </dev/null >/dev/null 2>&1 & true" }),
        ),
        call("d2", "bash", json!({ "command": "sleep 0.55" })),
        call("d3", "bash", json!({ "command": "true" })),
        text("service running"),
        text("checked service"),
    ])
    .await;
    configure(&data, &project, &url);
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    let events = drive_turn(&core, &mut rx, &id, &project, "start background service").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    let daemon_notes: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. }
                if text.contains(
                    "background process(es) started in this session are no longer running",
                ) =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        daemon_notes.len(),
        1,
        "dead daemon triggers factual note once: {daemon_notes:?}"
    );
    assert_eq!(reqs, 5, "intercepted once, then allowed clean stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn masked_verification_pipelines_semicolons_and_exit_zero_crashes_keep_closing_check_dirty() {
    let dir = std::env::temp_dir().join(format!("omx-cc-hygiene-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("app.py"), "x = 1\n").unwrap();
    let project = project.canonicalize().unwrap();

    // Turn 1: masked pipe (`false 2>/dev/null | tail -1`) + masked fallback (`false || echo ok`) + exit-0 crash marker
    // must ALL keep ClosingCheck dirty and trigger UNVERIFIED_EDIT_NOTE; then `set -o pipefail` verifies.
    let (url, bodies) = recording_endpoint(vec![
        call("w1", "write_file", json!({ "path": "app.py", "content": "print('ok')\n" })),
        call("m1", "bash", json!({ "command": "false 2>/dev/null | tail -1" })),
        call("m2", "bash", json!({ "command": "false || echo ok" })),
        call("m3", "bash", json!({ "command": "printf 'Traceback (most recent call last):\\nNameError: bad\\n'" })),
        text("all verified"),
        call("v1", "bash", json!({ "command": "set -o pipefail; true | tail -1" })),
        text("really verified"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "fix app.py and verify").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs, 7, "4 rounds + intercepted stop + clean pipefail verify + final stop");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE))
            .count(),
        1,
        "masked and crash-bearing exit-0 runs must not verify edits"
    );
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_edit_premature_stop_after_reply_cut_intercepts_once_without_false_positives_on_qa() {
    // Part 1: 5+ rounds with 0 edits followed by a 4096 reply cut and a scratch text stop -> intercepted ONCE.
    let dir1 = std::env::temp_dir().join(format!("omx-cc-zero-cut-{}", uuid::Uuid::new_v4()));
    let (data1, proj1) = (dir1.join("data"), dir1.join("project"));
    std::fs::create_dir_all(&proj1).unwrap();
    std::fs::write(proj1.join("bin.txt"), "0x1000: mov eax, 1\n").unwrap();
    let proj1 = proj1.canonicalize().unwrap();

    let cut = json!({
        "choices": [{
            "message": { "role": "assistant", "content": "", "reasoning_content": "long thought..." },
            "finish_reason": "length"
        }],
        "usage": { "prompt_tokens": 100, "completion_tokens": 4096, "completion_tokens_details": { "reasoning_tokens": 4095 } }
    });
    let (url1, bodies1) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "bin.txt" })),
        call("b1", "bash", json!({ "command": "true" })),
        call("b2", "bash", json!({ "command": "true" })),
        call("b3", "bash", json!({ "command": "true" })),
        call("b4", "bash", json!({ "command": "true" })),
        cut,
        text("Looking at the offset table, I should inspect the next branch to derive the formula."),
        text("Confirmed: no file edits requested."),
    ])
    .await;
    configure(&data1, &proj1, &url1);
    let (core1, mut rx1) = Core::new(data1).unwrap();
    let id1 = sessions::create(&core1, proj1.display().to_string()).unwrap().id;
    let ev1 = drive_turn(&core1, &mut rx1, &id1, &proj1, "reverse engineer bin.txt").await;
    let reqs1 = bodies1.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir1);

    assert_eq!(reqs1, 8, "5 rounds + cut + intercepted zero-edit stop + final stop");
    assert_eq!(
        ev1.iter()
            .filter(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == ZERO_EDIT_STOP_NOTE))
            .count(),
        1,
        "post-cut zero-edit stop must trigger ZERO_EDIT_STOP_NOTE once"
    );

    // Part 2: 12-round read-only Q&A exploration with 0 edits and complete final answer -> ZERO interceptions!
    let dir2 = std::env::temp_dir().join(format!("omx-cc-zero-qa-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    std::fs::write(proj2.join("arch.rs"), "pub fn run() { /* architecture */ }\n").unwrap();
    let proj2 = proj2.canonicalize().unwrap();

    let mut qa_replies: Vec<Value> = (1..=12)
        .map(|i| call(&format!("q{i}"), "bash", json!({ "command": "true" })))
        .collect();
    qa_replies.push(text(
        "The module architecture is centered around `run()` in `arch.rs`, which handles initialization and dispatches work cleanly.",
    ));
    let (url2, bodies2) = recording_endpoint(qa_replies).await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "explain how arch.rs works").await;
    let reqs2 = bodies2.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir2);

    assert_eq!(reqs2, 13, "12 rounds + clean Q&A stop with zero false-positive interception");
    assert!(
        !ev2.iter()
            .any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == ZERO_EDIT_STOP_NOTE)),
        "Q&A complete answer must never trigger ZERO_EDIT_STOP_NOTE"
    );

    // Part 3: CutKind::Text cut followed by clean final text OR CutKind::Thought cut followed by
    // thorough (>= 400 chars) complete Q&A answer must NEVER trigger ZERO_EDIT_STOP_NOTE!
    let dir3 = std::env::temp_dir().join(format!("omx-cc-zero-textcut-{}", uuid::Uuid::new_v4()));
    let (data3, proj3) = (dir3.join("data"), dir3.join("project"));
    std::fs::create_dir_all(&proj3).unwrap();
    let proj3 = proj3.canonicalize().unwrap();
    let text_cut = json!({
        "choices": [{
            "message": { "role": "assistant", "content": "Section 1: ".to_string() + &"architecture detail ".repeat(140) },
            "finish_reason": "length"
        }],
        "usage": { "prompt_tokens": 100, "completion_tokens": 4096 }
    });
    let (url3, bodies3) = recording_endpoint(vec![
        call("b1", "bash", json!({ "command": "true" })),
        call("b2", "bash", json!({ "command": "true" })),
        call("b3", "bash", json!({ "command": "true" })),
        call("b4", "bash", json!({ "command": "true" })),
        call("b5", "bash", json!({ "command": "true" })),
        text_cut,
        text("Section 2 concludes the report."),
    ])
    .await;
    configure(&data3, &proj3, &url3);
    let (core3, mut rx3) = Core::new(data3).unwrap();
    let id3 = sessions::create(&core3, proj3.display().to_string()).unwrap().id;
    let ev3 = drive_turn(&core3, &mut rx3, &id3, &proj3, "write a detailed architecture report").await;
    let reqs3 = bodies3.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir3);
    assert_eq!(reqs3, 7, "5 rounds + text cut + final continuation with zero ZERO_EDIT_STOP_NOTE");
    assert!(
        !ev3.iter()
            .any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == ZERO_EDIT_STOP_NOTE)),
        "CutKind::Text continuation must never trigger ZERO_EDIT_STOP_NOTE"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_failing_bash_hints_at_3x_and_blocks_locally_at_6x_until_change() {
    let dir = std::env::temp_dir().join(format!("omx-cc-bash-loop-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("note.txt"), "v1\n").unwrap();
    let project = project.canonicalize().unwrap();
    let counter = dir.join("exec_count.txt");
    // Command writes a line outside workspace (so workspace snapshot stays unchanged!) and exits 1 with no output.
    let failing_cmd = format!("echo x >> {} && exit 1", counter.display());

    let (url, bodies) = recording_endpoint(vec![
        call("f1", "bash", json!({ "command": failing_cmd })),
        call("f2", "bash", json!({ "command": failing_cmd })),
        call("f3", "bash", json!({ "command": failing_cmd })),
        call("f4", "bash", json!({ "command": failing_cmd })),
        call("f5", "bash", json!({ "command": failing_cmd })),
        call("f6", "bash", json!({ "command": failing_cmd })),
        // 7th identical call MUST be blocked locally before spawning subprocess!
        call("f7_blocked", "bash", json!({ "command": failing_cmd })),
        // Edit workspace file -> resets streak and unblocks!
        call("e1", "edit_file", json!({ "path": "note.txt", "old_string": "v1", "new_string": "v2" })),
        // 8th call runs again after workspace edit!
        call("f8_unblocked", "bash", json!({ "command": failing_cmd })),
        call("ok", "bash", json!({ "command": "true" })),
        text("recovered cleanly"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "inspect target").await;
    let exec_lines = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs, 11);
    assert_eq!(
        exec_lines, 7,
        "f1..f6 (6 spawns) + f7 blocked locally (0 spawns!) + f8 unblocked after edit (1 spawn) = 7"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::HarnessNote { text, .. } if text.contains("repeated 3 times in a row")
        )),
        "3x identical failing bash must emit loop hint"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolEnd { call_id, ok: false, output, .. }
                if call_id == "f7_blocked" && output == BASH_LOOP_BLOCK_NOTE
        )),
        "7th identical failing bash must be refused locally with BASH_LOOP_BLOCK_NOTE"
    );
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiline_verify_clears_edits_and_readonly_qa_grep_exit1_with_nested_fence_stays_quiet() {
    // Part 1: edit + multi-line `\n` verify script clears ClosingCheck cleanly (no spurious UNVERIFIED_EDIT_NOTE).
    let dir1 = std::env::temp_dir().join(format!("omx-cc-ml-verify-{}", uuid::Uuid::new_v4()));
    let (data1, proj1) = (dir1.join("data"), dir1.join("project"));
    std::fs::create_dir_all(&proj1).unwrap();
    std::fs::write(proj1.join("app.txt"), "v1\n").unwrap();
    let proj1 = proj1.canonicalize().unwrap();

    let (url1, bodies1) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "app.txt" })),
        call("w1", "write_file", json!({ "path": "app.txt", "content": "v2\n" })),
        call("v1", "bash", json!({ "command": "echo '=== verify ==='\ntrue" })),
        text("verified cleanly"),
    ])
    .await;
    configure(&data1, &proj1, &url1);
    let (core1, mut rx1) = Core::new(data1).unwrap();
    let id1 = sessions::create(&core1, proj1.display().to_string()).unwrap().id;
    let ev1 = drive_turn(&core1, &mut rx1, &id1, &proj1, "edit and verify").await;
    let reqs1 = bodies1.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir1);

    assert_eq!(reqs1, 4, "multi-line verify script must verify without extra wakeup");
    assert!(
        !ev1.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)),
        "no spurious UNVERIFIED_EDIT_NOTE after multi-line verify"
    );

    // Part 2: read-only Q&A with exit-1 grep no-match probes + 4-backtick nested markdown answer -> ZERO notes!
    let dir2 = std::env::temp_dir().join(format!("omx-cc-ro-qa-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    std::fs::write(proj2.join("doc.md"), "# Guide\nhello\n").unwrap();
    let proj2 = proj2.canonicalize().unwrap();

    let (url2, bodies2) = recording_endpoint(vec![
        call("q1", "bash", json!({ "command": "grep nonexistent doc.md" })),
        call("q2", "bash", json!({ "command": "grep missing_symbol doc.md" })),
        call("q3", "read_file", json!({ "path": "doc.md" })),
        call("q4", "bash", json!({ "command": "ls does_not_exist.txt" })),
        call("q5", "bash", json!({ "command": "grep hello doc.md" })),
        text("Use a 4-backtick fence to quote triple backticks:\n````markdown\nExample:\n```rust\n````"),
    ])
    .await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "answer read-only question").await;
    let reqs2 = bodies2.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir2);

    assert_eq!(reqs2, 6, "5 read-only probes + clean stop with zero false-positive notes");
    assert!(
        !ev2.iter().any(|e| matches!(
            e,
            AgentEvent::HarnessNote { text, .. }
                if text == FAILING_BASH_NOTE || text == ZERO_EDIT_STOP_NOTE || text == UNVERIFIED_EDIT_NOTE
        )),
        "read-only Q&A probes + 4-backtick nested fence must emit zero closing-check notes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_aware_closing_check_and_inline_pacing_nudges_emit_zero_extra_turns() {
    const MICRO_STEP_NOTE: &str = "[harness: 4+ single-call inspection turns in a row. Batch parallel reads/searches (or read_file files[]) and chain bash checks in one turn.]";
    const SLICE_SPIN_NOTE: &str = "[harness: repeated small slices on the same file. Read the full needed section in one read_file/ranges call or one bash command.]";
    const CLEAN_PASS_CONVERGE_NOTE: &str = "[harness: verification already passed with no new edits. If requirements are satisfied, stop tool calls and give a brief final summary.]";

    let dir = std::env::temp_dir().join(format!("omx-v5-pacing-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("steal.sh"), "#!/bin/sh\necho ok > stolen_A1.npy\n").unwrap();
    std::fs::write(project.join("a.txt"), "l1\nl2\nl3\nl4\n").unwrap();
    let project = project.canonicalize().unwrap();

    // 4 single-call RO turns -> MICRO_STEP_NOTE inline;
    // 3 same-file slices -> SLICE_SPIN_NOTE inline;
    // edit steal.sh + run `sh steal.sh` generating `stolen_A1.npy` -> verifies cleanly (no UNVERIFIED_EDIT_NOTE);
    // 3 post-verify RO turns -> CLEAN_PASS_CONVERGE_NOTE inline -> clean stop (0 extra wakeups!).
    let (url, bodies) = recording_endpoint(vec![
        call("m1", "list_dir", json!({ "path": "." })),
        call("m2", "read_file", json!({ "path": "a.txt" })),
        call("m3", "grep", json!({ "pattern": "l1" })),
        call("m4", "bash", json!({ "command": "ls" })),
        call("s1", "bash", json!({ "command": "sed -n '1,2p' a.txt" })),
        call("s2", "bash", json!({ "command": "head -n 2 a.txt" })),
        call("s3", "read_file", json!({ "path": "a.txt", "offset": 3, "limit": 2 })),
        call("e1", "write_file", json!({ "path": "steal.sh", "content": "#!/bin/sh\nprintf 'BIN' > stolen_A1.npy\n" })),
        call("v1", "bash", json!({ "command": "sh steal.sh" })),
        call("p1", "list_dir", json!({ "path": "." })),
        call("p2", "read_file", json!({ "files": [{"path": "steal.sh"}, {"path": "a.txt"}] })),
        call("p3", "grep", json!({ "pattern": "BIN" })),
        call("p4", "list_dir", json!({ "path": "." })),
        call("p5", "grep", json!({ "pattern": "steal" })),
        text("generated stolen_A1.npy and verified"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "inspect, edit, generate artifact").await;
    let reqs = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs, 15, "14 tool rounds + 1 clean stop (0 extra wakeup turns)");
    let notes: Vec<&str> = events.iter().filter_map(|e| match e {
        AgentEvent::HarnessNote { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(notes.iter().filter(|&&t| t == MICRO_STEP_NOTE).count(), 1, "{notes:?}");
    assert_eq!(notes.iter().filter(|&&t| t == SLICE_SPIN_NOTE).count(), 1, "{notes:?}");
    assert_eq!(notes.iter().filter(|&&t| t == CLEAN_PASS_CONVERGE_NOTE).count(), 1, "{notes:?}");
    assert!(!notes.contains(&UNVERIFIED_EDIT_NOTE), "artifact-only execution must not emit UNVERIFIED_EDIT_NOTE: {notes:?}");
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));

    // Redirected read-only/filter bash (`git diff > diff.txt`) after a source edit MUST NOT clear dirty state!
    let dir2 = std::env::temp_dir().join(format!("omx-v5-redir-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    let proj2 = proj2.canonicalize().unwrap();
    let (url2, bodies2) = recording_endpoint(vec![
        call("l0", "list_dir", json!({ "path": "." })),
        call("w1", "write_file", json!({ "path": "app.py", "content": "print(1)\n" })),
        call("b1", "bash", json!({ "command": "ls > list.txt" })),
        text("done without testing"),
        call("v2", "bash", json!({ "command": "python3 app.py" })),
        text("verified"),
    ])
    .await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "edit app.py").await;
    let reqs2 = bodies2.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir2);
    assert_eq!(reqs2, 6, "ls > list.txt must NOT bypass UNVERIFIED_EDIT_NOTE");
    assert!(ev2.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE)));
}
