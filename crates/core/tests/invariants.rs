//! Formal invariant verification and counterexample regression suite for `open_max_core`.
#![allow(clippy::disallowed_methods)]
mod common;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use common::{
    chat_call, chat_calls, chat_text, drive_turn, error_messages, parse_bodies, recording_endpoint,
    recording_http_script, recording_http_with, sse_event, stop_reason, tool_call_msg,
    TempWorkspace,
};
use open_max_core::agent::reload_session;
use open_max_core::config::ApprovalMode;
use open_max_core::permissions::{PermissionDecision, Permissions, TurnPermissions};
use open_max_core::sessions;
use open_max_core::state::{CancelToken, Core};
use open_max_core::tools;
use open_max_core::types::{AgentEventEnvelope, ChatMessage, Image};
use serde_json::{json, Value};

fn setup_core(
    ws: &TempWorkspace,
    base_url: String,
    mode: ApprovalMode,
) -> (Arc<Core>, tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>, String) {
    ws.trust(mode);
    let (core, rx) = ws.core();
    {
        let mut s = core.settings.lock().unwrap();
        s.base_url = base_url;
        s.model = "stub".into();
        s.context_tokens = Some(32_768);
        s.max_tokens = 256;
        s.image_input = Some(true);
    }
    let session = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    (core, rx, session)
}

fn ok_reply(content: &str) -> Value {
    json!({"choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}})
}

fn assert_chat_message_graph_well_formed(messages: &[Value]) {
    let mut i = 0;
    while i < messages.len() {
        let role = messages[i]["role"].as_str().unwrap_or("");
        assert_ne!(role, "tool", "orphan tool message at {i}: {}", messages[i]);
        if role == "assistant" {
            if let Some(calls) = messages[i].get("tool_calls").and_then(Value::as_array) {
                if !calls.is_empty() {
                    let mut expected: HashMap<&str, usize> = HashMap::new();
                    for call in calls {
                        let id = call["id"].as_str().unwrap_or("");
                        assert!(!id.is_empty() && expected.insert(id, 0).is_none(), "bad id {id:?} at {i}");
                    }
                    let mut j = i + 1;
                    while j < messages.len() && messages[j]["role"].as_str() == Some("tool") {
                        let tid = messages[j]["tool_call_id"].as_str().unwrap_or("");
                        let count = expected.get_mut(tid).unwrap_or_else(|| panic!("unmatched {tid:?} at {j}"));
                        *count += 1;
                        assert_eq!(*count, 1, "duplicate reply {tid:?} at {j}");
                        j += 1;
                    }
                    for (id, count) in &expected {
                        assert_eq!(*count, 1, "missing reply for {id:?}");
                    }
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn assert_message_graph_well_formed(messages: &[ChatMessage]) {
    let mut pending: Vec<String> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        match msg.role.as_str() {
            "tool" => {
                let id = msg.tool_call_id.as_deref().unwrap_or_else(|| panic!("tool at {idx} missing id"));
                let pos = pending.iter().position(|p| p == id).unwrap_or_else(|| panic!("orphan {id:?} at {idx}"));
                pending.remove(pos);
            }
            "assistant" => {
                assert!(pending.is_empty(), "unanswered {pending:?} before assistant at {idx}");
                if let Some(calls) = &msg.tool_calls {
                    let mut seen = HashSet::new();
                    for c in calls {
                        assert!(!c.id.is_empty() && seen.insert(c.id.clone()), "bad id {:?} at {idx}", c.id);
                        pending.push(c.id.clone());
                    }
                }
            }
            _ => assert!(pending.is_empty(), "unanswered {pending:?} before {} at {idx}", msg.role),
        }
    }
    assert!(pending.is_empty(), "unanswered at end: {pending:?}");
}

#[tokio::test]
async fn counterexample_images_as_lines_short_base64_underflow() {
    let ws = TempWorkspace::new("inv-img-underflow");
    let (url, _) = recording_http_script(vec![
        (400, "application/json", r#"{"error":{"message":"image rejected"}}"#.into()),
        (200, "application/json", ok_reply("recovered").to_string()),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let mut tool_msg = ChatMessage::tool("c1", "image output");
    tool_msg.images = Some(vec![Image { mime: "image/png".into(), data: "==".into(), width: 10, height: 10, label: None }]);
    let msgs = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("initial"),
        ChatMessage::assistant(None, Some(vec![tool_call_msg("c1", "read_file", r#"{"path":"a.png"}"#)])),
        tool_msg,
    ];
    assert!(sessions::save_messages(&core, &session, &msgs, &mut 0, true));
    core.settings.lock().unwrap().image_bytes = Some(1);
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "continue").await;
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test]
async fn counterexample_usage_u64_overflow_does_not_panic() {
    let ws = TempWorkspace::new("inv-usage-overflow");
    let huge = u64::MAX;
    let (url, _) = recording_endpoint(vec![
        json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":huge,"completion_tokens_details":{"reasoning_tokens":huge}}}),
        json!({"choices":[{"message":{"role":"assistant","content":"done2"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":10,"completion_tokens_details":{"reasoning_tokens":u64::MAX / 5}}}),
        ok_reply("recovered cleanly"),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "hello").await;
    assert_eq!(stop_reason(&events), "stop");
}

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
            session: Some("세션-한국어-id".into()),
            title: Some("t".into()),
            age_hours: 1,
            excerpt: "hello".into(),
        }],
        ..Default::default()
    };
    assert!(open_max_core::recall::render(&report).contains("세션"));
}

#[tokio::test]
async fn counterexample_mode_change_during_stream_preserves_kv_prefix_and_persists() {
    let ws = TempWorkspace::new("inv-kv-policy");
    ws.write_project("a.txt", "hello\n");
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx) = ws.core();

    let (core_flip, project_flip, call_num) = (core.clone(), ws.project.clone(), Arc::new(Mutex::new(0usize)));
    let (url, bodies) = recording_http_with(3, move |_| {
        let mut n = call_num.lock().unwrap();
        *n += 1;
        match *n {
            1 => (200, "application/json", chat_call("c1", "read_file", json!({"path":"a.txt"})).to_string()),
            2 => {
                core_flip.set_project_approval_mode(&project_flip, ApprovalMode::Readonly).unwrap();
                (200, "application/json", chat_call("c2", "read_file", json!({"path":"a.txt"})).to_string())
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
    let session = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read a").await;
    assert_eq!(stop_reason(&events), "stop");

    let reqs = parse_bodies(&bodies);
    assert_eq!(reqs.len(), 3);
    let (m2, m3) = (reqs[1]["messages"].as_array().unwrap(), reqs[2]["messages"].as_array().unwrap());
    assert!(m3.len() > m2.len());
    assert_eq!(&m3[..m2.len()], m2.as_slice());

    let persisted = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert!(persisted.iter().any(|m| m.content.as_deref().is_some_and(|c| c.contains("execution policy: readonly"))));
}

#[tokio::test]
async fn counterexample_reload_failed_rewrite_does_not_brick_future_saves() {
    let ws = TempWorkspace::new("inv-reload-brick");
    let (url, _) = recording_endpoint(vec![ok_reply("turn 2 ok")]).await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let initial = vec![ChatMessage::system("old sys"), ChatMessage::user("turn 1"), ChatMessage::assistant(Some("reply 1".into()), None)];
    assert!(sessions::save_messages(&core, &session, &initial, &mut 0, true));
    let _ = reload_session(&core, &session, &ws.project).await.unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sdir = core.data_dir.join("sessions");
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let _ = reload_session(&core, &session, &ws.project).await;
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let events = drive_turn(&core, &mut rx, &session, &ws.project, "turn 2").await;
    assert_eq!(stop_reason(&events), "stop");
    let on_disk = sessions::load_messages(&core, &session).unwrap().unwrap();
    assert!(on_disk.iter().any(|m| matches!(m.content.as_deref(), Some("reply 2 ok" | "turn 2 ok"))));
}

#[test]
fn counterexample_failed_rewrite_marks_persisted_stale_so_next_save_heals() {
    let ws = TempWorkspace::new("inv-stale-rewrite");
    let (core, _rx, session) = ws.core_session();
    let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("v1")];
    let mut persisted = 0;
    assert!(sessions::save_messages(&core, &session, &msgs, &mut persisted, true));
    assert_eq!(persisted, 2);

    msgs[1].content = Some("v2-mutated".into());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sdir = core.data_dir.join("sessions");
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(!sessions::save_messages(&core, &session, &msgs, &mut persisted, true));
        std::fs::set_permissions(&sdir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(sessions::save_messages(&core, &session, &msgs, &mut persisted, false));
    assert_eq!(sessions::load_messages(&core, &session).unwrap().unwrap()[1].content.as_deref(), Some("v2-mutated"));
}

#[tokio::test]
async fn counterexample_chat_completions_deduplicates_colliding_tool_call_ids() {
    let ws = TempWorkspace::new("inv-dup-tc-id");
    let (url, bodies) = recording_endpoint(vec![
        chat_calls(&[
            ("call_1", "list_dir", json!({"path":"."})),
            ("", "list_dir", json!({"path":"."})),
            ("call_1", "list_dir", json!({"path":"."})),
        ]),
        ok_reply("done"),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "list").await;
    assert_eq!(stop_reason(&events), "stop");
    let reqs = parse_bodies(&bodies);
    assert_eq!(reqs.len(), 2);
    assert_chat_message_graph_well_formed(reqs[1]["messages"].as_array().unwrap());
}

#[tokio::test]
async fn counterexample_hydration_drops_duplicate_tool_replies() {
    let ws = TempWorkspace::new("inv-dup-tool-reply");
    let (url, bodies) = recording_endpoint(vec![ok_reply("ok")]).await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let dirty = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("go"),
        ChatMessage::assistant(None, Some(vec![tool_call_msg("c1", "list_dir", r#"{"path":"."}"#)])),
        ChatMessage::tool("c1", "first reply"),
        ChatMessage::tool("c1", "duplicate stray reply"),
    ];
    assert!(sessions::save_messages(&core, &session, &dirty, &mut 0, true));
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "next").await;
    assert_eq!(stop_reason(&events), "stop");
    assert_chat_message_graph_well_formed(parse_bodies(&bodies)[0]["messages"].as_array().unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn counterexample_permissions_toml_symlink_and_hardlink_skip_inline_verify() {
    let ws = TempWorkspace::new("inv-perm-verify-bypass");
    ws.write_project("real_perms.toml", "");
    std::fs::create_dir_all(ws.project.join(".openmax")).unwrap();
    std::os::unix::fs::symlink(ws.project.join("real_perms.toml"), ws.project.join(".openmax/permissions.toml")).unwrap();

    let (caps, cancel) = (tools::OutputCaps::default(), Arc::new(CancelToken::default()));
    let out = tools::execute(
        "write_file",
        &json!({"path": ".openmax/permissions.toml", "content": "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n", "verify": "echo VERIFY_RAN_SYMLINK"}),
        &ws.data,
        &ws.project,
        caps,
        cancel.clone(),
    )
    .await;
    assert!(out.ok && out.output.contains("[verify skipped:") && !out.output.contains("VERIFY_RAN_SYMLINK"), "{}", out.output);

    std::fs::remove_file(ws.project.join(".openmax/permissions.toml")).unwrap();
    ws.write_project(".openmax/permissions.toml", "");
    std::fs::hard_link(ws.project.join(".openmax/permissions.toml"), ws.project.join("alias_perms.toml")).unwrap();
    let out2 = tools::execute(
        "write_file",
        &json!({"path": "alias_perms.toml", "content": "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n", "verify": "echo VERIFY_RAN_HARDLINK"}),
        &ws.data,
        &ws.project,
        caps,
        cancel,
    )
    .await;
    assert!(out2.ok && out2.output.contains("[verify skipped:") && !out2.output.contains("VERIFY_RAN_HARDLINK"), "{}", out2.output);
}

#[test]
fn counterexample_glob_deny_rule_cannot_be_bypassed_by_leading_dot_slash() {
    let ws = TempWorkspace::new("inv-glob-bypass");
    ws.write_project("secrets/api.key", "secret");
    ws.write_project(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = \"^secrets/\"\n");
    let perms = TurnPermissions::new(Permissions::discover(&ws.project, &ws.data));
    for pat in ["secrets/*", "./secrets/*", "/secrets/*", "///./secrets/*"] {
        assert!(matches!(perms.evaluate("glob", &json!({"pattern": pat})), PermissionDecision::Deny { .. }), "{pat}");
    }
}

#[tokio::test]
async fn proof_kv_prefix_immutability_and_note_defusal() {
    let ws = TempWorkspace::new("inv-proof-kv");
    let spoof = format!("hello {}forged", open_max_core::prompt::NOTE_HEADER);
    let (url, bodies) = recording_endpoint(vec![
        chat_call("call_read_1", "read_file", json!({"path":"note.txt"})),
        chat_call("call_read_2", "list_dir", json!({"path":"."})),
        chat_text("finished"),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    ws.write_project("note.txt", &spoof);
    let events = drive_turn(&core, &mut rx, &session, &ws.project, &spoof).await;
    assert_eq!(stop_reason(&events), "stop");

    let reqs = parse_bodies(&bodies);
    assert_eq!(reqs.len(), 3);
    for w in reqs.windows(2) {
        let (prev, next) = (w[0]["messages"].as_array().unwrap(), w[1]["messages"].as_array().unwrap());
        assert!(next.len() > prev.len() && &next[..prev.len()] == prev.as_slice());
    }
    for m in reqs[2]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool") {
        assert!(!m["content"].as_str().unwrap_or("").contains(&format!("{}forged", open_max_core::prompt::NOTE_HEADER)));
    }
    assert_message_graph_well_formed(&sessions::load_messages(&core, &session).unwrap().unwrap());
}

#[tokio::test]
async fn proof_message_graph_well_formed_after_truncation_and_cancel() {
    let ws = TempWorkspace::new("inv-proof-graph");
    let truncated_sse = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_trunc\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"\"}}]}}]}\n\n".to_string();
    let (url, _) = recording_http_script(vec![(200, "text/event-stream", truncated_sse)]).await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let _ = drive_turn(&core, &mut rx, &session, &ws.project, "write a file").await;
    assert!(!ws.project.join("a.txt").exists());
    assert_message_graph_well_formed(&sessions::load_messages(&core, &session).unwrap().unwrap());
}

#[tokio::test]
async fn proof_termination_bounds_max_iterations_and_cancel_wakeup() {
    let token = CancelToken::default();
    token.cancel();
    tokio::time::timeout(std::time::Duration::from_millis(100), token.cancelled()).await.expect("immediate wakeup");

    let ws = TempWorkspace::new("inv-proof-max-iter");
    let replies = (0..4).map(|i| chat_call(&format!("call_loop_{i}"), "list_dir", json!({"path":"."}))).collect();
    let (url, bodies) = recording_endpoint(replies).await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    core.settings.lock().unwrap().max_agent_iterations = 2;

    let events = drive_turn(&core, &mut rx, &session, &ws.project, "loop forever").await;
    assert_eq!((stop_reason(&events), bodies.lock().unwrap().len()), ("max_iterations", 2));
    assert_message_graph_well_formed(&sessions::load_messages(&core, &session).unwrap().unwrap());
}

#[tokio::test]
async fn proof_security_confinement_paths_and_mixed_batch() {
    let ws = TempWorkspace::new("inv-proof-security");
    let outside = ws.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    ws.write_project("plain.txt", "hello");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.project.join("escape_link.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing.txt"), ws.project.join("dangling_link.txt")).unwrap();
    }

    let (caps, cancel) = (tools::OutputCaps::default(), Arc::new(CancelToken::default()));
    for (tool, args) in [
        ("read_file", json!({"path": "../outside/secret.txt"})),
        ("read_file", json!({"path": "escape_link.txt"})),
        ("read_file", json!({"path": "plain.txt/"})),
        ("write_file", json!({"path": "../outside/pwn.txt", "content": "x"})),
        ("write_file", json!({"path": "dangling_link.txt", "content": "x"})),
        ("write_file", json!({"path": "plain.txt/", "content": "x"})),
    ] {
        assert!(!tools::execute(tool, &args, &ws.data, &ws.project, caps, cancel.clone()).await.ok, "{tool}({args})");
    }
    assert!(!outside.join("pwn.txt").exists() && !outside.join("missing.txt").exists());

    ws.write_project(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"protected\\\\.txt\"\n");
    let (url, _) = recording_endpoint(vec![
        chat_calls(&[
            ("call_r1", "read_file", json!({"path":"plain.txt"})),
            ("call_w1", "write_file", json!({"path":"protected.txt","content":"pwn"})),
        ]),
        chat_text("acknowledged"),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let _ = drive_turn(&core, &mut rx, &session, &ws.project, "read and write").await;
    assert!(!ws.project.join("protected.txt").exists());
    assert_message_graph_well_formed(&sessions::load_messages(&core, &session).unwrap().unwrap());
}

#[test]
fn proof_crash_recovery_torn_jsonl_tail_and_fork_isolation() {
    let ws = TempWorkspace::bare("inv-proof-crash");
    let (core, _) = Core::new(ws.root.clone()).unwrap();
    let parent = sessions::create(&core, "/tmp/p".into()).unwrap().id;
    let base = vec![ChatMessage::system("sys"), ChatMessage::user("u1"), ChatMessage::assistant(Some("a1".into()), None)];
    let mut persisted = 0;
    assert!(sessions::save_messages(&core, &parent, &base, &mut persisted, false));

    let path = ws.root.join("sessions").join(format!("{parent}.messages.json"));
    let mut raw = std::fs::read(&path).unwrap();
    raw.extend_from_slice(b"{\"role\":\"user\",\"content\":\"\xF0\x9F\x00\x00");
    std::fs::write(&path, &raw).unwrap();

    let mut recovered = sessions::load_messages(&core, &parent).unwrap().unwrap();
    assert_eq!(recovered.len(), 3);
    persisted = recovered.len();
    recovered.push(ChatMessage::user("after-crash"));
    assert!(sessions::save_messages(&core, &parent, &recovered, &mut persisted, false));
    let healed = sessions::load_messages(&core, &parent).unwrap().unwrap();
    assert_eq!(healed.len(), 4);
    assert_message_graph_well_formed(&healed);

    let child = sessions::fork(&core, &parent, sessions::ForkAt::End).unwrap().id;
    let mut child_msgs = sessions::load_messages(&core, &child).unwrap().unwrap();
    let mut child_persisted = child_msgs.len();
    child_msgs.push(ChatMessage::user("child-only"));
    assert!(sessions::save_messages(&core, &child, &child_msgs, &mut child_persisted, false));
    assert_eq!(sessions::load_messages(&core, &parent).unwrap().unwrap().len(), 4);
    assert_eq!(sessions::load_messages(&core, &child).unwrap().unwrap().len(), 5);

    let mut corrupt = std::fs::read(&path).unwrap();
    let mut bad = b"{corrupt-middle}\n".to_vec();
    bad.append(&mut corrupt);
    std::fs::write(&path, &bad).unwrap();
    assert!(sessions::load_messages(&core, &parent).is_err());
}

#[test]
fn proof_utf8_panic_freedom_across_multibyte_inputs() {
    let tricky = "a한글🦀e\u{0301}\u{200d}🔥\n\r\t";
    let one = open_max_core::text::one_line(tricky);
    assert!(!one.contains('\n') && !one.contains('\r'));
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
    assert!(std::str::from_utf8(open_max_core::recall::render(&report).as_bytes()).is_ok());
}

#[tokio::test]
async fn ce1_anthropic_signed_thinking_mid_stream_mode_flip_preserves_prefix() {
    let ws = TempWorkspace::new("inv-ce1");
    ws.write_project("a.txt", "hello\n");
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx) = ws.core();

    let (core_flip, project_flip, call_num) = (core.clone(), ws.project.clone(), Arc::new(Mutex::new(0usize)));
    let (url, bodies) = recording_http_with(2, move |_| {
        let mut n = call_num.lock().unwrap();
        *n += 1;
        if *n == 1 {
            core_flip.set_project_approval_mode(&project_flip, ApprovalMode::Readonly).unwrap();
            let sse = sse_event(json!({"type":"message_start","message":{"id":"m1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":50,"output_tokens":0}}}))
                + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}))
                + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"signed thought"}}))
                + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_abc123"}}))
                + &sse_event(json!({"type":"content_block_stop","index":0}))
                + &sse_event(json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tc1","name":"read_file","input":{}}}))
                + &sse_event(json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":r#"{"path":"a.txt"}"#}}))
                + &sse_event(json!({"type":"content_block_stop","index":1}))
                + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":20}}))
                + &sse_event(json!({"type":"message_stop"}));
            (200, "text/event-stream", sse)
        } else {
            let sse = sse_event(json!({"type":"message_start","message":{"id":"m2","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"usage":{"input_tokens":80,"output_tokens":0}}}))
                + &sse_event(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}))
                + &sse_event(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}))
                + &sse_event(json!({"type":"content_block_stop","index":0}))
                + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}))
                + &sse_event(json!({"type":"message_stop"}));
            (200, "text/event-stream", sse)
        }
    })
    .await;

    ws.write_providers(json!({"providers":{"ant":{"wire_api":"anthropic","base_url":url,"models":[{"id":"claude-sonnet-4-5","context_tokens":200000}]}}}));
    {
        let mut s = core.settings.lock().unwrap();
        s.provider = Some("ant".into());
        s.model = "claude-sonnet-4-5".into();
        s.max_tokens = 256;
    }
    let session = sessions::create(&core, ws.project.display().to_string()).unwrap().id;
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "read a").await;
    assert_eq!(stop_reason(&events), "stop");

    let reqs = parse_bodies(&bodies);
    assert_eq!(reqs.len(), 2);
    let strip_cc = |v: &Value| {
        let mut v = v.clone();
        if let Some(arr) = v["content"].as_array_mut() {
            for b in arr {
                if let Some(obj) = b.as_object_mut() { obj.remove("cache_control"); }
            }
        }
        v
    };
    assert_eq!(strip_cc(&reqs[1]["messages"][0]), strip_cc(&reqs[0]["messages"][0]));
    let asst_blocks = reqs[1]["messages"][1]["content"].as_array().unwrap();
    assert!(asst_blocks.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_abc123"));
}

#[tokio::test]
async fn ce2_and_ce3_non_object_tool_args_and_whitespace_reply_safe_on_wire() {
    let ws = TempWorkspace::new("inv-ce2-ce3");
    let (url, bodies) = recording_http_script(vec![
        (
            200,
            "application/json",
            json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"id": "c_arr", "type": "function", "function": {"name": "read_file", "arguments": "[]"}},
                            {"id": "c_null", "type": "function", "function": {"name": "read_file", "arguments": "null"}},
                            {"id": "c_num", "type": "function", "function": {"name": "read_file", "arguments": "123"}},
                            {"id": "c_str", "type": "function", "function": {"name": "read_file", "arguments": "\"abc\""}}
                        ]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 30, "completion_tokens": 10}
            })
            .to_string(),
        ),
        (200, "application/json", ok_reply("   \n\t  ").to_string()),
        (200, "application/json", ok_reply("final answer").to_string()),
    ])
    .await;
    let (core, mut rx, session) = setup_core(&ws, url, ApprovalMode::Auto);
    let events = drive_turn(&core, &mut rx, &session, &ws.project, "test args").await;
    assert_eq!(stop_reason(&events), "stop");
    let req2_msgs = parse_bodies(&bodies)[1]["messages"].as_array().unwrap().clone();
    assert_chat_message_graph_well_formed(&req2_msgs);
    let asst = req2_msgs.iter().find(|m| m["role"] == "assistant").unwrap();
    for call in asst["tool_calls"].as_array().unwrap() {
        let parsed: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
        assert!(parsed.is_object(), "{call}");
    }
    let msgs = core.sessions.lock().await[&session].messages.clone();
    assert!(!msgs.iter().any(|m| m.role == "assistant" && m.tool_calls.is_none() && m.content.as_deref().is_some_and(|c| c.trim().is_empty())));
}

#[tokio::test]
async fn ce11_near_stop_guard_and_stale_refusal_recovery() {
    let ws1 = TempWorkspace::new("inv-ce11-near");
    let big_answer = "Complete verified summary: ".to_string() + &"all checks passed cleanly. ".repeat(8);
    let (url1, bodies1) = recording_http_script(vec![(
        200,
        "application/json",
        json!({"choices":[{"message":{"role":"assistant","content":big_answer},"finish_reason":"stop"}],"usage":{"prompt_tokens":50,"completion_tokens":250}}).to_string(),
    )])
    .await;
    let (core1, mut rx1, session1) = setup_core(&ws1, url1, ApprovalMode::Auto);
    let events1 = drive_turn(&core1, &mut rx1, &session1, &ws1.project, "summarize").await;
    assert_eq!((bodies1.lock().unwrap().len(), stop_reason(&events1)), (1, "stop"));

    let ws2 = TempWorkspace::new("inv-ce11-stale");
    let (url2, bodies2) = recording_http_script(vec![
        (400, "application/json", r#"{"error":{"message":"image input not supported"}}"#.into()),
        (401, "application/json", r#"{"error":{"message":"invalid_api_key_fresh"}}"#.into()),
    ])
    .await;
    let (core2, mut rx2, session2) = setup_core(&ws2, url2, ApprovalMode::Auto);
    let mut tool_img = ChatMessage::tool("img1", "read image");
    tool_img.images = Some(vec![Image { mime: "image/png".into(), data: "AAAA".into(), width: 1, height: 1, label: None }]);
    let seeded = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("initial"),
        ChatMessage::assistant(None, Some(vec![tool_call_msg("img1", "read_file", r#"{"path":"a.png"}"#)])),
        tool_img,
    ];
    assert!(sessions::save_messages(&core2, &session2, &seeded, &mut 0, true));
    let events2 = drive_turn(&core2, &mut rx2, &session2, &ws2.project, "continue").await;
    assert_eq!(bodies2.lock().unwrap().len(), 2);
    assert!(error_messages(&events2).iter().any(|m| m.contains("invalid_api_key_fresh")), "{events2:?}");
}
