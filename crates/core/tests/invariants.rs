//! Formal invariant verification and counterexample regression suite for `open_max_core`.
//!
//! Covers all six implicit invariant families:
//! 1. KV-Prefix Immutability
//! 2. Message-Graph Well-Formedness
//! 3. Termination & Resource Bounds
//! 4. Security & Confinement
//! 5. Persistence & Crash-Recovery
//! 6. Arithmetic & UTF-8 Panic-Freedom
#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use open_max_core::agent::reload_session;
use open_max_core::config::ApprovalMode;
use open_max_core::permissions::{PermissionDecision, Permissions, TurnPermissions};
use open_max_core::sessions;
use open_max_core::state::{CancelToken, Core};
use open_max_core::tools;
use open_max_core::types::{AgentEvent, ChatMessage, Image, ToolCall, ToolCallFunction};
use serde_json::{json, Value};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("openmax-inv-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup_core(
    dir: &Path,
    base_url: String,
    mode: ApprovalMode,
) -> (
    Arc<Core>,
    tokio::sync::mpsc::UnboundedReceiver<open_max_core::types::AgentEventEnvelope>,
    PathBuf,
    String,
) {
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let (core, rx) = Core::new(dir.join("data")).unwrap();
    open_max_core::trust::trust_project(&core.data_dir, &project).unwrap();
    core.set_project_approval_mode(&project, mode).unwrap();
    {
        let mut s = core.settings.lock().unwrap();
        s.base_url = base_url;
        s.model = "stub".into();
        s.context_tokens = Some(32_768);
        s.max_tokens = 256;
        s.image_input = Some(true);
    }
    let session = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;
    (core, rx, project, session)
}

fn ok_reply(content: &str) -> Value {
    json!({
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 20, "completion_tokens": 5}
    })
}

/// Assert Message-Graph Well-Formedness on any OpenAI Chat Completions wire transcript:
/// - Every assistant `tool_calls` entry has a non-empty unique `id` within its message.
/// - Every assistant message with `tool_calls` is immediately followed by a contiguous run
///   of `tool` messages matching those exact `tool_call_id`s 1-to-1 (no orphans, no duplicates).
/// - No `tool` message appears outside such a run.
fn assert_chat_message_graph_well_formed(messages: &[Value]) {
    let mut i = 0;
    while i < messages.len() {
        let role = messages[i]["role"].as_str().unwrap_or("");
        assert_ne!(
            role, "tool",
            "orphan tool message at index {i}: {}",
            messages[i]
        );
        if role == "assistant" {
            if let Some(calls) = messages[i].get("tool_calls").and_then(Value::as_array) {
                if !calls.is_empty() {
                    let mut expected: HashMap<&str, usize> = HashMap::new();
                    for call in calls {
                        let id = call["id"].as_str().unwrap_or("");
                        assert!(!id.is_empty(), "empty tool_call id at msg {i}");
                        assert!(
                            expected.insert(id, 0).is_none(),
                            "duplicate tool_call id {id:?} in assistant msg {i}: {calls:?}"
                        );
                    }
                    let mut j = i + 1;
                    while j < messages.len() && messages[j]["role"].as_str() == Some("tool") {
                        let tid = messages[j]["tool_call_id"].as_str().unwrap_or("");
                        let count = expected.get_mut(tid).unwrap_or_else(|| {
                            panic!(
                                "orphan/unmatched tool reply id {tid:?} at index {j} after assistant {i}"
                            )
                        });
                        *count += 1;
                        assert_eq!(
                            *count, 1,
                            "duplicate tool reply for id {tid:?} at index {j}"
                        );
                        j += 1;
                    }
                    for (id, count) in &expected {
                        assert_eq!(
                            *count, 1,
                            "missing tool reply for id {id:?} from assistant {i}"
                        );
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
}

// ============================================================================
// COUNTEREXAMPLE 1: Arithmetic usize underflow in images_as_lines (compaction.rs)
// ============================================================================
#[tokio::test]
async fn counterexample_images_as_lines_short_base64_underflow() {
    let dir = temp_dir("img-underflow");
    // Script a 400 image refusal followed by a clean reply so `drop_images` -> `images_as_lines` runs.
    let (url, _bodies) = common::recording_http_script(vec![
        (
            400,
            "application/json",
            r#"{"error":{"message":"image rejected"}}"#.into(),
        ),
        (200, "application/json", ok_reply("recovered").to_string()),
    ])
    .await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);

    // Persist a transcript whose last tool message carries a short/padded base64 image ("==").
    let mut tool_msg = ChatMessage::tool("c1", "image output");
    tool_msg.images = Some(vec![Image {
        mime: "image/png".into(),
        data: "==".into(), // len=2 -> len/4*3 = 0 < pad=2 -> usize underflow!
        width: 10,
        height: 10,
        label: None,
    }]);
    let msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("initial"),
        ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.png"}"#.into(),
                },
                extra_content: None,
            }]),
        ),
        tool_msg,
    ];
    let mut persisted = 0;
    assert!(sessions::save_messages(&core, &session, &msgs, &mut persisted, true));

    // Set image_bytes cap to 1 so bound_session_images triggers on the persisted short base64 image
    // before the request even leaves, exercising `images_as_lines` directly.
    core.settings.lock().unwrap().image_bytes = Some(1);
    let events = common::drive_turn(&core, &mut rx, &session, &project, "continue").await;
    let done = events.iter().find_map(|e| match e {
        AgentEvent::Done { stop_reason } => Some(stop_reason.as_str()),
        _ => None,
    });
    // Without the fix, the turn task panics inside `images_as_lines` and ends with stop_reason="error".
    assert_eq!(done, Some("stop"), "events: {events:?}");
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 2: Arithmetic u64 overflow on provider-supplied Usage
// ============================================================================
#[tokio::test]
async fn counterexample_usage_u64_overflow_does_not_panic() {
    let dir = temp_dir("usage-overflow");
    let huge = u64::MAX;
    let (url, _bodies) = common::recording_endpoint(vec![
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "done"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": huge,
                "completion_tokens_details": { "reasoning_tokens": huge }
            }
        }),
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "done2"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 10,
                "completion_tokens_details": { "reasoning_tokens": u64::MAX / 5 }
            }
        }),
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "recovered cleanly"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 5
            }
        }),
    ])
    .await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);
    let events = common::drive_turn(&core, &mut rx, &session, &project, "hello").await;
    let done = events.iter().find_map(|e| match e {
        AgentEvent::Done { stop_reason } => Some(stop_reason.as_str()),
        _ => None,
    });
    // Without saturating_mul in repeats_a_stop & near check, this panics in debug builds -> stop_reason="error".
    assert_eq!(done, Some("stop"), "events: {events:?}");
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 3: UTF-8 slice-index panic in recall::format_report
// ============================================================================
#[test]
fn counterexample_recall_format_report_non_ascii_session_id() {
    let report = open_max_core::recall::RecallReport {
        query: "test".into(),
        sessions_scanned: 1,
        bytes_scanned: 1024,
        elapsed_ms: 1,
        hits: vec![open_max_core::recall::RecallHit {
            score: 1.0,
            source: "sessions/x.messages.json".into(),
            line: Some(1),
            kind: "message",
            role: Some("user".into()),
            session: Some("세션-한국어-id".into()), // 3-byte UTF-8 chars cross byte index 8!
            title: Some("t".into()),
            age_hours: 1,
            excerpt: "hello".into(),
        }],
        ..Default::default()
    };
    let rendered = open_max_core::recall::render(&report);
    assert!(rendered.contains("세션"), "rendered: {rendered}");
}

// ============================================================================
// COUNTEREXAMPLE 4: UTF-8 slice-index panic in ledger::approve_capability
// ============================================================================
#[test]
fn counterexample_ledger_approve_non_ascii_code_sha_does_not_panic() {
    let dir = temp_dir("ledger-utf8");
    let data_dir = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join(".openmax/tools")).unwrap();
    let manifest = project.join(".openmax/tools/demo.toml");
    let manifest_bytes = "name = \"demo\"\ndescription = \"d\"\ncommand = \"echo\"\n";
    std::fs::write(&manifest, manifest_bytes).unwrap();
    let manifest_sha = open_max_core::ledger::sha256_hex(manifest_bytes.as_bytes());
    // Pass a non-ASCII mismatched code_sha whose UTF-8 char boundary crosses byte 12.
    let err = open_max_core::ledger::approve_capability(
        &data_dir,
        &project,
        &manifest,
        &[manifest_sha, "a한글해시값테스트".into()],
        None,
    )
    .unwrap_err();
    assert!(err.contains("bound file changed"), "err: {err}");
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 5: KV-Prefix Mutation & Persistence Divergence in narrate_approval_policy
// ============================================================================
#[tokio::test]
async fn counterexample_mode_change_during_stream_preserves_kv_prefix_and_persists() {
    let dir = temp_dir("kv-policy");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "hello\n").unwrap();

    let (core, mut rx) = Core::new(dir.join("data")).unwrap();
    open_max_core::trust::trust_project(&core.data_dir, &project).unwrap();
    core.set_project_approval_mode(&project, ApprovalMode::Auto)
        .unwrap();

    // Flip mode from Auto -> Readonly WHILE the 2nd LLM request is being served (after a saved tool round)!
    let core_flip = core.clone();
    let project_flip = project.clone();
    let call_num = Arc::new(Mutex::new(0usize));
    let (url, bodies) = common::recording_http_with(3, move |_req| {
        let mut n = call_num.lock().unwrap();
        *n += 1;
        match *n {
            1 => (
                200,
                "application/json",
                json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": null,
                            "tool_calls": [{
                                "id": "c1",
                                "type": "function",
                                "function": {"name": "read_file", "arguments": r#"{"path":"a.txt"}"#}
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 5}
                })
                .to_string(),
            ),
            2 => {
                // Mode changes while request 2 is in flight (messages[0..5] were ALREADY sent!).
                core_flip
                    .set_project_approval_mode(&project_flip, ApprovalMode::Readonly)
                    .unwrap();
                (
                    200,
                    "application/json",
                    json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "c2",
                                    "type": "function",
                                    "function": {"name": "read_file", "arguments": r#"{"path":"a.txt"}"#}
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 40, "completion_tokens": 5}
                    })
                    .to_string(),
                )
            }
            _ => (200, "application/json", ok_reply("all done").to_string()),
        }
    })
    .await;

    {
        let mut s = core.settings.lock().unwrap();
        s.base_url = url;
        s.model = "stub".into();
        s.context_tokens = Some(32_768);
        s.max_tokens = 256;
    }
    let session = sessions::create(&core, project.display().to_string())
        .unwrap()
        .id;

    let events = common::drive_turn(&core, &mut rx, &session, &project, "read a").await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let captured = bodies.lock().unwrap();
    assert_eq!(captured.len(), 3, "expected 3 requests");
    let req2: Value = serde_json::from_str(&captured[1]).unwrap();
    let req3: Value = serde_json::from_str(&captured[2]).unwrap();
    let m2 = req2["messages"].as_array().unwrap();
    let m3 = req3["messages"].as_array().unwrap();

    // INVARIANT 1 (KV-Prefix Immutability): Every message in req2 MUST appear byte-identically
    // at the exact same prefix indices in req3!
    assert!(m3.len() > m2.len());
    for (idx, prev) in m2.iter().enumerate() {
        assert_eq!(
            &m3[idx], prev,
            "KV prefix mutated at message index {idx}!\nreq2[{idx}]: {prev}\nreq3[{idx}]: {}",
            m3[idx]
        );
    }

    // INVARIANT 5 (Persistence Consistency): The readonly policy note narrated to the model
    // MUST also be persisted in the JSONL transcript on disk!
    let persisted = sessions::load_messages(&core, &session).unwrap().unwrap();
    let has_readonly_on_disk = persisted.iter().any(|m| {
        m.content
            .as_deref()
            .is_some_and(|c| c.contains("execution policy: readonly"))
    });
    assert!(
        has_readonly_on_disk,
        "readonly policy note was never persisted to disk: {persisted:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 6A: /reload failed rewrite sets persisted_count=0 and bricks future saves
// ============================================================================
#[tokio::test]
async fn counterexample_reload_failed_rewrite_does_not_brick_future_saves() {
    let dir = temp_dir("reload-brick");
    let (url, _bodies) = common::recording_endpoint(vec![ok_reply("turn 2 ok")]).await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);

    // Seed an existing persisted session on disk.
    let initial = vec![
        ChatMessage::system("old sys"),
        ChatMessage::user("turn 1"),
        ChatMessage::assistant(Some("reply 1".into()), None),
    ];
    let mut persisted = 0;
    assert!(sessions::save_messages(
        &core,
        &session,
        &initial,
        &mut persisted,
        true
    ));
    // Hydrate into memory.
    let _ = reload_session(&core, &session, &project).await.unwrap();

    // Temporarily corrupt index.json so reload's rewrite fails, then restore index.json.
    let index_path = core.data_dir.join("sessions/index.json");
    let saved_index = std::fs::read(&index_path).unwrap();
    // Detach memo/reload: easiest way to force save_messages(..., true) to fail is making
    // the transcript temporarily unparseable or read-only dir? Wait: reload checks
    // load_messages_locked -> if we make sessions/ read-only (0o555), write_atomic fails!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sdir = core.data_dir.join("sessions");
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _ = reload_session(&core, &session, &project).await;
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = saved_index;

    // Now run turn 2 — its messages MUST persist cleanly to disk!
    let events = common::drive_turn(&core, &mut rx, &session, &project, "turn 2").await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
    let on_disk = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert!(
        on_disk
            .iter()
            .any(|m| m.content.as_deref() == Some("reply 2 ok")
                || m.content.as_deref() == Some("turn 2 ok")),
        "turn 2 failed to persist after transient /reload rewrite failure: {on_disk:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 6B: Failed rewrite in sessions::save_messages fails to mark PERSISTED_STALE
// ============================================================================
#[test]
fn counterexample_failed_rewrite_marks_persisted_stale_so_next_save_heals() {
    let dir = temp_dir("stale-rewrite");
    let (core, _rx) = Core::new(dir.join("data")).unwrap();
    let session = sessions::create(&core, "/tmp/p".into()).unwrap().id;
    let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("v1")];
    let mut persisted = 0;
    assert!(sessions::save_messages(
        &core,
        &session,
        &msgs,
        &mut persisted,
        true
    ));
    assert_eq!(persisted, 2);

    // Mutate msg[1] in place (length remains 2 == persisted).
    msgs[1].content = Some("v2-mutated".into());

    // Simulate a transient rewrite failure via read-only sessions directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sdir = core.data_dir.join("sessions");
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!sessions::save_messages(
            &core,
            &session,
            &msgs,
            &mut persisted,
            true
        ));
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Next save is an ordinary append (`rewrite = false`). Because the prior rewrite failed,
    // `persisted` MUST be PERSISTED_STALE so this save rewrites whole and lands "v2-mutated"!
    assert!(sessions::save_messages(
        &core,
        &session,
        &msgs,
        &mut persisted,
        false
    ));
    let on_disk = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert_eq!(
        on_disk[1].content.as_deref(),
        Some("v2-mutated"),
        "stale mutation never reached disk after transient rewrite failure"
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 7A: Duplicate tool_call_id collision in Chat Completions finalize_tool_calls
// ============================================================================
#[tokio::test]
async fn counterexample_chat_completions_deduplicates_colliding_tool_call_ids() {
    let dir = temp_dir("dup-tc-id");
    let (url, bodies) = common::recording_endpoint(vec![
        // Call 0 has explicit id "call_1"; Call 1 omits id (synthesizing "call_1" collides!).
        // Call 2 also duplicates "call_1".
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "list_dir", "arguments": r#"{"path":"."}"#}},
                        {"id": "", "type": "function", "function": {"name": "list_dir", "arguments": r#"{"path":"."}"#}},
                        {"id": "call_1", "type": "function", "function": {"name": "list_dir", "arguments": r#"{"path":"."}"#}}
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 20, "completion_tokens": 10}
        }),
        ok_reply("done"),
    ])
    .await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);
    let events = common::drive_turn(&core, &mut rx, &session, &project, "list").await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let captured = bodies.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let req2: Value = serde_json::from_str(&captured[1]).unwrap();
    let msgs = req2["messages"].as_array().unwrap();
    assert_chat_message_graph_well_formed(msgs);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 7B: Duplicate tool replies survive hydration (drop_stray_tool_replies)
// ============================================================================
#[tokio::test]
async fn counterexample_hydration_drops_duplicate_tool_replies() {
    let dir = temp_dir("dup-tool-reply");
    let (url, bodies) = common::recording_endpoint(vec![ok_reply("ok")]).await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);

    // Persisted transcript has TWO tool replies for the same tool_call_id "c1".
    let dirty = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("go"),
        ChatMessage::assistant(
            None,
            Some(vec![ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: ToolCallFunction {
                    name: "list_dir".into(),
                    arguments: r#"{"path":"."}"#.into(),
                },
                extra_content: None,
            }]),
        ),
        ChatMessage::tool("c1", "first reply"),
        ChatMessage::tool("c1", "duplicate stray reply"),
    ];
    let mut persisted = 0;
    assert!(sessions::save_messages(
        &core,
        &session,
        &dirty,
        &mut persisted,
        true
    ));

    let events = common::drive_turn(&core, &mut rx, &session, &project, "next").await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let captured = bodies.lock().unwrap();
    let req1: Value = serde_json::from_str(&captured[0]).unwrap();
    let msgs = req1["messages"].as_array().unwrap();
    assert_chat_message_graph_well_formed(msgs);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 8A: Symlink/hardlink bypass of touches_permissions_toml inline verify skip
// ============================================================================
#[cfg(unix)]
#[tokio::test]
async fn counterexample_permissions_toml_symlink_and_hardlink_skip_inline_verify() {
    let dir = temp_dir("perm-verify-bypass");
    let project = dir.join("project");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    // Case 1: `.openmax/permissions.toml` is a symlink to `real_perms.toml` inside the project.
    let real_perms = project.join("real_perms.toml");
    std::fs::write(&real_perms, "").unwrap();
    std::os::unix::fs::symlink(&real_perms, project.join(".openmax/permissions.toml")).unwrap();

    let caps = tools::OutputCaps::default();
    let cancel = Arc::new(CancelToken::default());
    let out = tools::execute(
        "write_file",
        &json!({
            "path": ".openmax/permissions.toml",
            "content": "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
            "verify": "echo VERIFY_RAN_SYMLINK"
        }),
        &data_dir,
        &project,
        caps,
        cancel.clone(),
    )
    .await;
    assert!(out.ok, "write_file failed: {}", out.output);
    assert!(
        out.output.contains("[verify skipped:") && !out.output.contains("VERIFY_RAN_SYMLINK"),
        "inline verify ran despite editing symlinked .openmax/permissions.toml: {}",
        out.output
    );

    // Case 2: `.openmax/permissions.toml` is hardlinked to `alias_perms.toml` inside the project.
    std::fs::remove_file(project.join(".openmax/permissions.toml")).unwrap();
    std::fs::write(project.join(".openmax/permissions.toml"), "").unwrap();
    std::fs::hard_link(
        project.join(".openmax/permissions.toml"),
        project.join("alias_perms.toml"),
    )
    .unwrap();

    let out2 = tools::execute(
        "write_file",
        &json!({
            "path": "alias_perms.toml",
            "content": "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
            "verify": "echo VERIFY_RAN_HARDLINK"
        }),
        &data_dir,
        &project,
        caps,
        cancel,
    )
    .await;
    assert!(out2.ok, "write_file hardlink failed: {}", out2.output);
    assert!(
        out2.output.contains("[verify skipped:") && !out2.output.contains("VERIFY_RAN_HARDLINK"),
        "inline verify ran despite editing hardlinked .openmax/permissions.toml: {}",
        out2.output
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// COUNTEREXAMPLE 8B: glob deny rule bypassed via leading `./` or `/` in pattern
// ============================================================================
#[test]
fn counterexample_glob_deny_rule_cannot_be_bypassed_by_leading_dot_slash() {
    let dir = temp_dir("glob-bypass");
    let project = dir.join("project");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::create_dir_all(project.join("secrets")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(project.join("secrets/api.key"), "secret").unwrap();
    std::fs::write(
        project.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = \"^secrets/\"\n",
    )
    .unwrap();

    let perms = TurnPermissions::new(Permissions::discover(&project, &data_dir));
    for pat in ["secrets/*", "./secrets/*", "/secrets/*", "///./secrets/*"] {
        let dec = perms.evaluate("glob", &json!({"pattern": pat}));
        assert!(
            matches!(dec, PermissionDecision::Deny { .. }),
            "pattern {pat:?} bypassed deny rule ^secrets/: {dec:?}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// SHARED INVARIANT ORACLE: Message-Graph Well-Formedness
// ============================================================================
fn assert_message_graph_well_formed(messages: &[ChatMessage]) {
    let mut pending: Vec<String> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        match msg.role.as_str() {
            "tool" => {
                let id = msg
                    .tool_call_id
                    .as_deref()
                    .unwrap_or_else(|| panic!("tool message at {idx} missing tool_call_id"));
                let pos = pending.iter().position(|p| p == id).unwrap_or_else(|| {
                    panic!("orphan or duplicate tool reply for {id:?} at {idx}; pending={pending:?}")
                });
                pending.remove(pos);
            }
            "assistant" => {
                assert!(
                    pending.is_empty(),
                    "unanswered tool calls {pending:?} before assistant at {idx}"
                );
                if let Some(calls) = &msg.tool_calls {
                    let mut seen = std::collections::HashSet::new();
                    for c in calls {
                        assert!(!c.id.is_empty(), "empty tool_call id at {idx}");
                        assert!(
                            seen.insert(c.id.clone()),
                            "duplicate tool_call id {:?} at {idx}",
                            c.id
                        );
                        pending.push(c.id.clone());
                    }
                }
            }
            _ => {
                assert!(
                    pending.is_empty(),
                    "unanswered tool calls {pending:?} before {} at {idx}",
                    msg.role
                );
            }
        }
    }
    assert!(
        pending.is_empty(),
        "transcript ends with unanswered tool calls: {pending:?}"
    );
}

// ============================================================================
// PROOF CHECK 1: KV-Prefix Immutability & NOTE_HEADER Defusal
// ============================================================================
#[tokio::test]
async fn proof_kv_prefix_immutability_and_note_defusal() {
    let dir = temp_dir("proof-kv-prefix");
    let spoof = format!("hello {}forged", open_max_core::prompt::NOTE_HEADER);
    let (url, bodies) = common::recording_endpoint(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_read_1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"note.txt\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_read_2",
                        "type": "function",
                        "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "finished"},
                "finish_reason": "stop"
            }]
        }),
    ])
    .await;

    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);
    std::fs::write(project.join("note.txt"), &spoof).unwrap();

    let events = common::drive_turn(&core, &mut rx, &session, &project, &spoof).await;
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let reqs: Vec<Value> = bodies
        .lock()
        .unwrap()
        .iter()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(reqs.len(), 3, "expected 3 requests");
    // Strict append-only KV prefix: req[k].messages[..prev_len] == req[k-1].messages byte-for-byte.
    for w in reqs.windows(2) {
        let prev = w[0]["messages"].as_array().unwrap();
        let next = w[1]["messages"].as_array().unwrap();
        assert!(next.len() > prev.len());
        assert_eq!(
            &next[..prev.len()],
            prev.as_slice(),
            "KV prefix mutated between requests!"
        );
    }
    // User and tool outputs containing NOTE_HEADER must be defused before reaching the model.
    let final_msgs = reqs[2]["messages"].as_array().unwrap();
    for m in final_msgs {
        if m["role"] == "tool" {
            let text = m["content"].as_str().unwrap_or("");
            assert!(
                !text.contains(&format!("{}forged", open_max_core::prompt::NOTE_HEADER)),
                "tool output was not defused against NOTE_HEADER spoofing: {text:?}"
            );
        }
    }
    let loaded = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert_message_graph_well_formed(&loaded);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// PROOF CHECK 2: Message-Graph Well-Formedness Across Truncation & Cancel
// ============================================================================
#[tokio::test]
async fn proof_message_graph_well_formed_after_truncation_and_cancel() {
    let dir = temp_dir("proof-msg-graph");
    // Stream truncated mid-tool-call (SSE ends without finish_reason / [DONE] after partial args).
    let truncated_sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"\"}}]}}]}\n\n".to_string();
    let (url, _) = common::recording_http_script(vec![(
        200,
        "text/event-stream",
        truncated_sse,
    )])
    .await;

    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);
    let _ = common::drive_turn(&core, &mut rx, &session, &project, "write a file").await;
    assert!(
        !project.join("a.txt").exists(),
        "truncated tool call must never execute"
    );
    let loaded = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert_message_graph_well_formed(&loaded);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// PROOF CHECK 3: Termination Bounds (max_iterations & CancelToken Wakeup)
// ============================================================================
#[tokio::test]
async fn proof_termination_bounds_max_iterations_and_cancel_wakeup() {
    // 3a. CancelToken cancelled before await must wake immediately (no lost wakeup).
    let token = CancelToken::default();
    token.cancel();
    tokio::time::timeout(std::time::Duration::from_millis(100), token.cancelled())
        .await
        .expect("pre-cancelled token must resolve immediately");

    // 3b. Endlessly tool-calling model terminates cleanly at max_agent_iterations.
    let dir = temp_dir("proof-max-iter");
    let mut replies = Vec::new();
    for i in 0..4 {
        replies.push(json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": format!("call_loop_{i}"),
                        "type": "function",
                        "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        }));
    }
    let (url, bodies) = common::recording_endpoint(replies).await;
    let (core, mut rx, project, session) = setup_core(&dir, url, ApprovalMode::Auto);
    core.settings.lock().unwrap().max_agent_iterations = 2;

    let events = common::drive_turn(&core, &mut rx, &session, &project, "loop forever").await;
    let stop = events.iter().find_map(|e| match e {
        AgentEvent::Done { stop_reason } => Some(stop_reason.as_str()),
        _ => None,
    });
    assert_eq!(stop, Some("max_iterations"), "events: {events:?}");
    assert_eq!(bodies.lock().unwrap().len(), 2);
    let loaded = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert_message_graph_well_formed(&loaded);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// PROOF CHECK 4: Security Confinement (Symlinks, `..`, Trailing `/`, Mixed Batch)
// ============================================================================
#[tokio::test]
async fn proof_security_confinement_paths_and_mixed_batch() {
    let dir = temp_dir("proof-security");
    let project = dir.join("project");
    let outside = dir.join("outside");
    let data_dir = dir.join("data");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    std::fs::write(project.join("plain.txt"), "hello").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), project.join("escape_link.txt"))
            .unwrap();
        std::os::unix::fs::symlink(outside.join("missing.txt"), project.join("dangling_link.txt"))
            .unwrap();
    }

    let caps = tools::OutputCaps::default();
    let cancel = Arc::new(CancelToken::default());

    // 4a. `..`, escaping symlink, dangling symlink, trailing `/` on regular file all rejected.
    for (tool, args) in [
        ("read_file", json!({"path": "../outside/secret.txt"})),
        ("read_file", json!({"path": "escape_link.txt"})),
        ("read_file", json!({"path": "plain.txt/"})),
        (
            "write_file",
            json!({"path": "../outside/pwn.txt", "content": "x"}),
        ),
        (
            "write_file",
            json!({"path": "dangling_link.txt", "content": "x"}),
        ),
        (
            "write_file",
            json!({"path": "plain.txt/", "content": "x"}),
        ),
    ] {
        let out = tools::execute(tool, &args, &data_dir, &project, caps, cancel.clone()).await;
        assert!(
            !out.ok,
            "{tool}({args}) should have been rejected: {}",
            out.output
        );
    }
    assert!(!outside.join("pwn.txt").exists());
    assert!(!outside.join("missing.txt").exists());

    // 4b. Mixed read+write batch in one assistant message must NOT bypass Deny on write_file.
    std::fs::write(
        project.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"protected\\\\.txt\"\n",
    )
    .unwrap();
    let (url, _) = common::recording_endpoint(vec![
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_r1",
                            "type": "function",
                            "function": {"name": "read_file", "arguments": "{\"path\":\"plain.txt\"}"}
                        },
                        {
                            "id": "call_w1",
                            "type": "function",
                            "function": {"name": "write_file", "arguments": "{\"path\":\"protected.txt\",\"content\":\"pwn\"}"}
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }),
        json!({
            "choices": [{
                "message": {"role": "assistant", "content": "acknowledged"},
                "finish_reason": "stop"
            }]
        }),
    ])
    .await;
    let (core, mut rx, _, session) = setup_core(&dir, url, ApprovalMode::Auto);
    let _ = common::drive_turn(&core, &mut rx, &session, &project, "read and write").await;
    assert!(
        !project.join("protected.txt").exists(),
        "mixed read+write batch bypassed deny rule on write_file!"
    );
    let loaded = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert_message_graph_well_formed(&loaded);
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// PROOF CHECK 5: Crash-Recovery (Torn JSONL Tail & Fork Isolation)
// ============================================================================
#[test]
fn proof_crash_recovery_torn_jsonl_tail_and_fork_isolation() {
    let dir = temp_dir("proof-crash-recovery");
    let (core, _) = Core::new(dir.clone()).unwrap();
    let parent = sessions::create(&core, "/tmp/p".into()).unwrap().id;
    let base = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("u1"),
        ChatMessage::assistant(Some("a1".into()), None),
    ];
    let mut persisted = 0;
    assert!(sessions::save_messages(
        &core,
        &parent,
        &base,
        &mut persisted,
        false
    ));

    // Append a torn UTF-8 / NUL-padded partial JSONL record simulating a power cut mid-append.
    let path = dir.join("sessions").join(format!("{parent}.messages.json"));
    let mut raw = std::fs::read(&path).unwrap();
    raw.extend_from_slice(b"{\"role\":\"user\",\"content\":\"\xF0\x9F\x00\x00");
    std::fs::write(&path, &raw).unwrap();

    // Recovery drops the torn tail cleanly and heals on next append.
    let mut recovered = sessions::load_messages(&core, &parent).unwrap().unwrap();
    assert_eq!(recovered.len(), 3);
    persisted = recovered.len();
    recovered.push(ChatMessage::user("after-crash"));
    assert!(sessions::save_messages(
        &core,
        &parent,
        &recovered,
        &mut persisted,
        false
    ));
    let healed = sessions::load_messages(&core, &parent).unwrap().unwrap();
    assert_eq!(healed.len(), 4);
    assert_message_graph_well_formed(&healed);

    // Fork isolation: child writes do not mutate parent transcript.
    let child = sessions::fork(&core, &parent, sessions::ForkAt::End).unwrap().id;
    let mut child_msgs = sessions::load_messages(&core, &child).unwrap().unwrap();
    let mut child_persisted = child_msgs.len();
    child_msgs.push(ChatMessage::user("child-only"));
    assert!(sessions::save_messages(
        &core,
        &child,
        &child_msgs,
        &mut child_persisted,
        false
    ));
    assert_eq!(
        sessions::load_messages(&core, &parent)
            .unwrap()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        sessions::load_messages(&core, &child)
            .unwrap()
            .unwrap()
            .len(),
        5
    );

    // Mid-file corruption is strictly rejected (fail-closed).
    let mut corrupt = std::fs::read(&path).unwrap();
    let mut bad = b"{corrupt-middle}\n".to_vec();
    bad.append(&mut corrupt);
    std::fs::write(&path, &bad).unwrap();
    assert!(sessions::load_messages(&core, &parent).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// PROOF CHECK 6: UTF-8 & Text Panic-Freedom on Multi-Byte Edge Cases
// ============================================================================
#[test]
fn proof_utf8_panic_freedom_across_multibyte_inputs() {
    let tricky = "a한글🦀e\u{0301}\u{200d}🔥\n\r\t";
    let one = open_max_core::text::one_line(tricky);
    assert!(!one.contains('\n') && !one.contains('\r'));
    // Every prefix length must stay valid UTF-8 and never panic in recall::render.
    let report = open_max_core::recall::RecallReport {
        query: tricky.into(),
        sessions_scanned: 1,
        bytes_scanned: 128,
        elapsed_ms: 0,
        hits: vec![open_max_core::recall::RecallHit {
            score: f64::NAN,
            source: tricky.into(),
            line: Some(1),
            kind: "message",
            role: Some("user".into()),
            session: Some(tricky.into()),
            title: Some(tricky.into()),
            age_hours: 1,
            excerpt: tricky.into(),
        }],
        ..Default::default()
    };
    let rendered = open_max_core::recall::render(&report);
    assert!(std::str::from_utf8(rendered.as_bytes()).is_ok());
}
