#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;

use common::{drive_turn, recording_endpoint, recording_http_script};
use open_max_core::{sessions, state::Core, types::AgentEvent};
use serde_json::{json, Value};

const FAILING_BASH_NOTE: &str = "[harness: the last bash command failed. Check whether that failure matters to the task; fix it and re-verify if needed, or explain why it is expected before finishing.]";
const UNVERIFIED_EDIT_NOTE: &str = "[harness: files were edited after the last command check. Run a quick verification command to confirm the changes work before finishing.]";

static CRITIC_ENV_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

enum CriticLock {
    Read(#[allow(dead_code)] tokio::sync::RwLockReadGuard<'static, ()>),
    Write(#[allow(dead_code)] tokio::sync::RwLockWriteGuard<'static, ()>),
}

struct CriticEnvGuard {
    prev: Option<std::ffi::OsString>,
    mutated: bool,
    _lock: CriticLock,
}

impl CriticEnvGuard {
    async fn off() -> Self {
        let r = CRITIC_ENV_LOCK.read().await;
        if std::env::var_os("OPENMAX_CRITIC").is_none() {
            return Self {
                prev: None,
                mutated: false,
                _lock: CriticLock::Read(r),
            };
        }
        drop(r);
        let w = CRITIC_ENV_LOCK.write().await;
        let prev = std::env::var_os("OPENMAX_CRITIC");
        std::env::remove_var("OPENMAX_CRITIC");
        Self {
            prev,
            mutated: true,
            _lock: CriticLock::Write(w),
        }
    }

    async fn on() -> Self {
        let w = CRITIC_ENV_LOCK.write().await;
        let prev = std::env::var_os("OPENMAX_CRITIC");
        std::env::set_var("OPENMAX_CRITIC", "1");
        Self {
            prev,
            mutated: true,
            _lock: CriticLock::Write(w),
        }
    }
}

impl Drop for CriticEnvGuard {
    fn drop(&mut self) {
        if self.mutated {
            match &self.prev {
                Some(v) => std::env::set_var("OPENMAX_CRITIC", v),
                None => std::env::remove_var("OPENMAX_CRITIC"),
            }
        }
    }
}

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
    let _env = CriticEnvGuard::off().await;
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
        "3 tool rounds, 1 intercepted stop, 1 fix round, 1 clean stop (critic opt-in off by default)"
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
        "SHA-256 match with verified state skips closing check (4 rounds + stop, critic off by default)"
    );
    assert!(!events.iter().any(
        |e| matches!(e, AgentEvent::HarnessNote { text, .. } if text == UNVERIFIED_EDIT_NOTE || text.starts_with("[critic:"))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_file_edits_and_bash_edits_trigger_closing_check_and_compound_verify_clears_it() {
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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
    let _env = CriticEnvGuard::off().await;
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

fn eight_clean_rounds() -> Vec<Value> {
    vec![
        call("w1", "write_file", json!({ "path": "app.py", "content": "def val():\n    return 1\n" })),
        call("r1", "read_file", json!({ "path": "app.py" })),
        call("r2", "read_file", json!({ "path": "app.py", "offset": 1, "limit": 1 })),
        call("r3", "read_file", json!({ "path": "app.py", "offset": 2, "limit": 1 })),
        call("b1", "bash", json!({ "command": "true" })),
        call("b2", "bash", json!({ "command": "true" })),
        call("b3", "bash", json!({ "command": "true" })),
        call("b4", "bash", json!({ "command": "true" })),
        text("all done"),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_pass_runs_once_without_tools_and_zero_wakeups() {
    let _env = CriticEnvGuard::on().await;
    let dir = std::env::temp_dir().join(format!("omx-critic-pass-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let mut replies = eight_clean_rounds();
    replies.push(text("<think>looks fine</think>\nVERDICT: PASS"));
    let (url, bodies) = recording_endpoint(replies).await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "make app.py return 2").await;
    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs.len(), 10, "8 tool rounds + 1 stop + 1 critic pass call");
    let critic_req = &reqs[9];
    assert!(critic_req.get("tools").is_none(), "critic must omit tools on wire: {critic_req}");
    let critic_msgs = critic_req["messages"].as_array().unwrap();
    assert_eq!(critic_msgs.len(), 2);
    assert_eq!(critic_msgs[0]["role"], "system");
    let bundle = critic_msgs[1]["content"].as_str().unwrap();
    assert!(bundle.contains("make app.py return 2") && bundle.contains("app.py"));
    assert!(events.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=pass repro=none woke=false]"
    )));
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_exit_zero_false_alarm_drops_without_waking_author() {
    let _env = CriticEnvGuard::on().await;
    let dir = std::env::temp_dir().join(format!("omx-critic-fa-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let mut replies = eight_clean_rounds();
    replies.push(text("VERDICT: FAIL\nDEFECT: bogus alarm\nREPRO_CMD:\n```bash\ntrue\n```"));
    let (url, bodies) = recording_endpoint(replies).await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "make app.py").await;
    let req_count = bodies.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(req_count, 10, "exit-0 repro must drop with zero author wake-up");
    assert!(events.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=fail repro=exit_0 woke=false]"
    )));
    assert!(!events.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text.contains("reproduced a defect on disk")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_proven_bug_wakes_warm_author_once_and_never_reruns() {
    let _env = CriticEnvGuard::on().await;
    let dir = std::env::temp_dir().join(format!("omx-critic-wake-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let mut replies = eight_clean_rounds();
    replies.push(text(
        "<think>val returns 1 not 2</think>\nVERDICT: FAIL\nDEFECT: app.val() returns 1 instead of 2\nREPRO_CMD:\n```bash\ngrep -q 'return 2' app.py\n```",
    ));
    replies.push(call(
        "fix1",
        "edit_file",
        json!({ "path": "app.py", "old_string": "return 1", "new_string": "return 2" }),
    ));
    replies.push(call("fix2", "bash", json!({ "command": "grep -q 'return 2' app.py" })));
    replies.push(text("fixed and verified"));

    let (url, bodies) = recording_endpoint(replies).await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "make app.py return 2").await;
    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    let fixed_src = std::fs::read_to_string(project.join("app.py")).unwrap();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs.len(), 13, "8 rounds + stop + 1 critic + 2 fix rounds + final stop (no 2nd critic)");
    assert!(fixed_src.contains("return 2"));
    let wake_msgs = reqs[10]["messages"].as_array().unwrap();
    let wake_note = wake_msgs.last().unwrap()["content"].as_str().unwrap();
    assert!(wake_note.contains("independent verification reproduced a defect on disk"));
    assert!(wake_note.contains("app.val() returns 1 instead of 2"));
    assert!(wake_note.contains("Command (exit 1):"));
    assert!(
        !wake_msgs.iter().any(|m| m["content"].as_str().is_some_and(|s| s.contains("VERDICT: FAIL"))),
        "critic CoT/prompt must never pollute warm author transcript"
    );
    assert!(events.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=fail repro=exit_1 woke=true]"
    )));
    assert!(matches!(events.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_drops_length_cut_and_respects_permission_deny() {
    let _env = CriticEnvGuard::on().await;
    // Part 1: critic hits max_tokens (`finish_reason: "length"`) -> immediate drop, 0 retries.
    let dir1 = std::env::temp_dir().join(format!("omx-critic-cut-{}", uuid::Uuid::new_v4()));
    let (data1, proj1) = (dir1.join("data"), dir1.join("project"));
    std::fs::create_dir_all(&proj1).unwrap();
    let proj1 = proj1.canonicalize().unwrap();
    let mut r1 = eight_clean_rounds();
    r1.push(json!({
        "choices": [{
            "message": { "role": "assistant", "content": "VERDICT: FAIL\nDEFECT: partial" },
            "finish_reason": "length"
        }]
    }));
    let (url1, bodies1) = recording_endpoint(r1).await;
    configure(&data1, &proj1, &url1);
    let (core1, mut rx1) = Core::new(data1).unwrap();
    let id1 = sessions::create(&core1, proj1.display().to_string()).unwrap().id;
    let ev1 = drive_turn(&core1, &mut rx1, &id1, &proj1, "make app.py").await;
    assert_eq!(bodies1.lock().unwrap().len(), 10, "length-cut critic must not retry or wake author");
    assert!(ev1.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=cut repro=none woke=false]"
    )));
    let _ = std::fs::remove_dir_all(dir1);

    // Part 2: permissions.toml denies the repro command -> dropped before execution.
    let dir2 = std::env::temp_dir().join(format!("omx-critic-perm-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(proj2.join(".openmax")).unwrap();
    std::fs::write(
        proj2.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"forbidden_probe\"\n",
    )
    .unwrap();
    let proj2 = proj2.canonicalize().unwrap();
    let mut r2 = eight_clean_rounds();
    r2.push(text("VERDICT: FAIL\nDEFECT: blocked\nREPRO_CMD:\n```bash\ntouch marker.txt && forbidden_probe && exit 1\n```"));
    let (url2, bodies2) = recording_endpoint(r2).await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "make app.py").await;
    assert_eq!(bodies2.lock().unwrap().len(), 10, "permission-denied repro must drop cleanly");
    assert!(!proj2.join("marker.txt").exists(), "blocked repro command must never execute");
    assert!(ev2.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=fail repro=blocked woke=false]"
    )));
    let _ = std::fs::remove_dir_all(dir2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_preserves_newlines_in_wakeup_and_keeps_clean_stop_on_budget_exhaustion() {
    let _env = CriticEnvGuard::on().await;
    // Part 1: multi-line heredoc repro command and output keep `\n` while sanitizing other controls.
    let dir1 = std::env::temp_dir().join(format!("omx-critic-nl-{}", uuid::Uuid::new_v4()));
    let (data1, proj1) = (dir1.join("data"), dir1.join("project"));
    std::fs::create_dir_all(&proj1).unwrap();
    let proj1 = proj1.canonicalize().unwrap();
    let mut r1 = eight_clean_rounds();
    r1.push(text("VERDICT: FAIL\nDEFECT: multi\nREPRO_CMD:\n```bash\nsh -c '\nprintf \"line1\\n\\033[31mline2\\n\"\nexit 1\n'\n```"));
    r1.push(text("acknowledged"));
    let (url1, bodies1) = recording_endpoint(r1).await;
    configure(&data1, &proj1, &url1);
    let (core1, mut rx1) = Core::new(data1).unwrap();
    let id1 = sessions::create(&core1, proj1.display().to_string()).unwrap().id;
    let _ = drive_turn(&core1, &mut rx1, &id1, &proj1, "fix app.py").await;
    let reqs1: Vec<Value> = bodies1.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let wake = reqs1[10]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    assert!(wake.contains("\nDefect: multi\nCommand (exit 1): `sh -c '\n"), "newlines preserved: {wake:?}");
    assert!(wake.contains("line1\n [31mline2"), "output newline kept and ESC sanitized: {wake:?}");
    assert!(!wake.contains('\u{1b}'));
    let _ = std::fs::remove_dir_all(dir1);

    // Part 2: critic exhausting output budget must preserve clean "stop" (never "budget_exhausted").
    let dir2 = std::env::temp_dir().join(format!("omx-critic-bgt-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    let proj2 = proj2.canonicalize().unwrap();
    let mut r2 = eight_clean_rounds();
    r2.push(json!({
        "choices": [{
            "message": { "role": "assistant", "content": "VERDICT: FAIL\nDEFECT: bug\nREPRO_CMD:\n```bash\nexit 1\n```" },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 50, "completion_tokens": 500 }
    }));
    let (url2, bodies2) = recording_endpoint(r2).await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let spent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    core2.settings.lock().unwrap().max_agent_output_tokens = Some((400, spent));
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "fix app.py").await;
    assert_eq!(bodies2.lock().unwrap().len(), 10, "must not wake author once output budget is exhausted");
    assert!(ev2.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=skipped repro=budget woke=false]"
    )));
    assert!(matches!(ev2.last(), Some(AgentEvent::Done { stop_reason }) if stop_reason == "stop"), "{ev2:?}");
    let _ = std::fs::remove_dir_all(dir2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_v3_triggers_at_4_rounds_uses_16k_cap_packs_nongit_subdir_claim_and_stays_silent_readonly() {
    let _env = CriticEnvGuard::on().await;
    // Part 1: 4-round non-git turn with >64 input files, bash subdir deliverable, 16,384 cap, markdown verdict.
    let dir = std::env::temp_dir().join(format!("omx-critic-v3-{}", uuid::Uuid::new_v4()));
    let (data, project) = (dir.join("data"), dir.join("project"));
    std::fs::create_dir_all(project.join("inputs")).unwrap();
    for i in 0..70 {
        std::fs::write(project.join(format!("inputs/inv_{i:02}.txt")), format!("amt={i}\n")).unwrap();
    }
    std::fs::write(project.join("spec.md"), "Write total=42 into out/result.csv\n").unwrap();
    let project = project.canonicalize().unwrap();

    let (url, bodies) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "spec.md" })),
        call("b1", "bash", json!({ "command": "mkdir -p out && printf 'total=42\\n' > out/result.csv" })),
        call("b2", "bash", json!({ "command": "cat out/result.csv" })),
        call("b3", "bash", json!({ "command": "grep -q 'total=42' out/result.csv" })),
        text("<think>private</think>Wrote total=42 to out/result.csv."),
        text("**VERDICT: PASS** — matches spec.md"),
    ])
    .await;
    configure(&data, &project, &url);

    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &id, &project, "follow spec.md").await;
    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    let _ = std::fs::remove_dir_all(dir);

    assert_eq!(reqs.len(), 6, "4 tool rounds + 1 stop + 1 critic call");
    let critic_req = &reqs[5];
    assert_eq!(critic_req["max_tokens"], 16_384, "critic reply cap must be 16_384: {critic_req}");
    let bundle = critic_req["messages"][1]["content"].as_str().unwrap();
    assert!(bundle.contains("## Agent Final Claim\nWrote total=42 to out/result.csv."), "{bundle}");
    assert!(!bundle.contains("private"), "think block stripped from claim: {bundle}");
    assert!(bundle.contains("### out/result.csv\ntotal=42"), "subdir bash deliverable packed: {bundle}");
    assert!(bundle.contains("### Existing Workspace Context\n") && bundle.contains("#### spec.md"), "{bundle}");
    assert!(events.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=pass repro=none woke=false]"
    )));

    // Part 2: 4-round read-only non-git turn triggers ZERO critic calls.
    let dir2 = std::env::temp_dir().join(format!("omx-critic-ro-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    std::fs::write(proj2.join("spec.md"), "answer=42\n").unwrap();
    let proj2 = proj2.canonicalize().unwrap();
    let (url2, bodies2) = recording_endpoint(vec![
        call("r1", "read_file", json!({ "path": "spec.md" })),
        call("b1", "bash", json!({ "command": "ls" })),
        call("b2", "bash", json!({ "command": "true" })),
        call("b3", "bash", json!({ "command": "true" })),
        text("The answer is 42."),
    ])
    .await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "what is the answer?").await;
    let reqs2 = bodies2.lock().unwrap().len();
    let _ = std::fs::remove_dir_all(dir2);
    assert_eq!(reqs2, 5, "read-only 4-round turn must skip critic");
    assert!(!ev2.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text.starts_with("[critic:")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repro_critic_retries_http_400_at_reply_reserve_and_remembers_author_refusal_clamp() {
    let _env = CriticEnvGuard::on().await;
    let ok = |v: Value| (200u16, "application/json", v.to_string());
    let err400 = || (400u16, "application/json", r#"{"error":{"message":"max_tokens exceeds 8192"}}"#.to_string());

    // Part A: critic asks 16,384, gets HTTP 400, retries ONCE at reply_reserve (4,096) and passes.
    let dir1 = std::env::temp_dir().join(format!("omx-critic-400-{}", uuid::Uuid::new_v4()));
    let (data1, proj1) = (dir1.join("data"), dir1.join("project"));
    std::fs::create_dir_all(&proj1).unwrap();
    let proj1 = proj1.canonicalize().unwrap();
    let (url1, bodies1) = recording_http_script(vec![
        ok(call("w1", "write_file", json!({ "path": "app.py", "content": "x = 1\n" }))),
        ok(call("b1", "bash", json!({ "command": "true" }))),
        ok(call("b2", "bash", json!({ "command": "true" }))),
        ok(call("b3", "bash", json!({ "command": "true" }))),
        ok(text("done")),
        err400(),
        ok(text("VERDICT: PASS")),
    ])
    .await;
    configure(&data1, &proj1, &url1);
    let (core1, mut rx1) = Core::new(data1).unwrap();
    let id1 = sessions::create(&core1, proj1.display().to_string()).unwrap().id;
    let ev1 = drive_turn(&core1, &mut rx1, &id1, &proj1, "create app.py").await;
    let reqs1: Vec<Value> = bodies1.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir1);

    assert_eq!(reqs1.len(), 7, "4 tool rounds + stop + 400 critic + retry critic: {reqs1:?}");
    assert_eq!(reqs1[5]["max_tokens"], 16_384, "attempt 1 asks 16,384");
    assert!(
        reqs1[6]["max_tokens"].as_u64().is_some_and(|n| (64..16_384).contains(&n)),
        "attempt 2 retries at reply_reserve: {}",
        reqs1[6]
    );
    assert!(ev1.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=pass repro=none woke=false]"
    )));

    // Part B: author turn hits length-cut -> raises max_tokens -> HTTP 400 -> clamps client.reply_bounds.0
    // so critic directly asks <= accepted (never sends 16,384!).
    let dir2 = std::env::temp_dir().join(format!("omx-critic-clamp-{}", uuid::Uuid::new_v4()));
    let (data2, proj2) = (dir2.join("data"), dir2.join("project"));
    std::fs::create_dir_all(&proj2).unwrap();
    let proj2 = proj2.canonicalize().unwrap();
    let cut_reply = json!({
        "choices": [{
            "message": { "role": "assistant", "content": "x".repeat(4_000) },
            "finish_reason": "length"
        }]
    });
    let (url2, bodies2) = recording_http_script(vec![
        ok(call("w1", "write_file", json!({ "path": "app.py", "content": "x = 1\n" }))),
        ok(cut_reply),
        err400(),
        ok(call("b1", "bash", json!({ "command": "true" }))),
        ok(call("b2", "bash", json!({ "command": "true" }))),
        ok(call("b3", "bash", json!({ "command": "true" }))),
        ok(text("done")),
        ok(text("VERDICT: PASS")),
    ])
    .await;
    configure(&data2, &proj2, &url2);
    let (core2, mut rx2) = Core::new(data2).unwrap();
    let id2 = sessions::create(&core2, proj2.display().to_string()).unwrap().id;
    let ev2 = drive_turn(&core2, &mut rx2, &id2, &proj2, "create app.py").await;
    let reqs2: Vec<Value> = bodies2.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let _ = std::fs::remove_dir_all(dir2);

    assert_eq!(reqs2.len(), 8, "1st round + cut + 400 retry + 3 bash + stop + 1 clamped critic");
    let accepted = reqs2[0]["max_tokens"].as_u64().unwrap();
    let raised = reqs2[2]["max_tokens"].as_u64().unwrap();
    assert!(raised > accepted, "cut must raise limit before 400: accepted={accepted} raised={raised}");
    let critic_lim = reqs2[7]["max_tokens"].as_u64().unwrap();
    assert!(
        critic_lim <= accepted,
        "critic must inherit clamped reply_bounds.0 <= {accepted}, got {critic_lim}"
    );
    assert!(ev2.iter().any(|e| matches!(
        e, AgentEvent::HarnessNote { text, .. } if text == "[critic: ran=true verdict=pass repro=none woke=false]"
    )));
}
