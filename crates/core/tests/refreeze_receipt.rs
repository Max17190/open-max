//! The mid-turn refreeze receipt reaches the model, not just the UI.
//!
//! What this guards: an agent that writes a valid tool file gets a Refrozen
//! event on the wire, but that event is frontend chrome - nothing in the
//! transcript told the model its new tool became callable. The eval showed
//! the resulting failure shape twice: a correct tool authored, three
//! refreezes fired, and the model ran the script by hand instead of calling
//! the tool. The receipt must land where the model reads: in the transcript
//! the next request carries.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use common::{drive_turn, note_marker, recording_endpoint};
use open_max_core::agent::start_turn;
use open_max_core::state::Core;
use open_max_core::types::AgentEvent;

fn completion_with_tool_call(name: &str, args: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": format!("call-{name}"),
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
}

fn completion_with_text(text: &str) -> serde_json::Value {
    serde_json::json!({
        "choices": [{
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }]
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_after_a_refreeze_carries_the_receipt_and_the_new_tool_name() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let manifest = "name = \"wordfreq\"\ndescription = \"top-n words\"\ncommand = \"/bin/echo\"\nmutating = false\n";
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/tools/wordfreq.toml", "content": manifest }),
        ),
        completion_with_text("done"),
    ])
    .await;

    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        serde_json::json!({
            "base_url": base_url,
            "model": "scripted",
            "approval_mode": "auto",
            "context_tokens": 16384,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        serde_json::json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    start_turn(Arc::clone(&core), "receipt-test".into(), PathBuf::from(&project), "go".into())
        .unwrap();
    loop {
        let envelope = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await
            .expect("turn finishes within 30s")
            .expect("event channel stays open");
        if matches!(envelope.event, AgentEvent::Done { .. }) {
            break;
        }
    }

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "the scripted turn makes exactly two requests");
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let tool_msg = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the write_file result is in the transcript");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(
        content.contains("[extension refreeze:"),
        "the refreeze receipt must reach the model's transcript: {content}"
    );
    assert!(
        content.contains("wordfreq"),
        "the receipt names the tool that became callable: {content}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

fn write_config(data: &std::path::Path, base_url: &str, project: &std::path::Path) {
    std::fs::create_dir_all(data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        serde_json::json!({
            "base_url": base_url,
            "model": "scripted",
            "approval_mode": "ask",
            "context_tokens": 16384,
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        data.join("trust.json"),
        serde_json::json!({ "version": 1, "projects": [project.to_string_lossy()] }).to_string(),
    )
    .unwrap();
}

/// A broken tool write refreezes too (its bytes moved the fingerprint), and
/// the receipt the model reads says the file did NOT load and why - without
/// this, "file changed" reads as "tool is live" and the model calls a tool
/// that does not exist, or worse, believes its work is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_tool_write_gets_a_not_loaded_receipt() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    // Missing required field `command`: valid TOML, invalid manifest.
    let broken = "name = \"wordfreq\"\ndescription = \"top-n words\"\n";
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/tools/wordfreq.toml", "content": broken }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);

    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "broken-receipt", &project, "go").await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "the scripted turn makes exactly two requests");
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let tool_msg = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the write_file result is in the transcript");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(
        content.contains("NOT loaded"),
        "the receipt must flag the failed load: {content}"
    );
    assert!(content.contains("wordfreq.toml"), "the receipt names the file: {content}");
    assert!(
        content.contains("command"),
        "the receipt carries the parse reason (missing field): {content}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The turn-start refreeze - a tool installed by a human, git, or another
/// session between turns - must be narrated to the MODEL, not only to the
/// UI. The next turn's first request carries a harness note naming the
/// added tool ahead of the user's prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_start_refreeze_note_reaches_the_model() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_text("hello"),
        completion_with_text("I see the checksum tool"),
    ])
    .await;
    write_config(&data, &base_url, &project);

    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "turnstart-receipt", &project, "first turn").await;

    // A teammate installs a tool while no turn is running.
    std::fs::create_dir_all(project.join(".openmax/tools")).unwrap();
    std::fs::write(
        project.join(".openmax/tools/checksum.toml"),
        "name = \"checksum\"\ndescription = \"sha256\"\ncommand = \"/bin/echo\"\nmutating = false\n",
    )
    .unwrap();
    let events = drive_turn(&core, &mut rx, "turnstart-receipt", &project, "second turn").await;
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::HarnessNote { text, .. } if text.contains("checksum"))),
        "the turn-start refreeze receipt also reaches the wire as a harness_note: {events:?}"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(first["messages"][0], second["messages"][0], "the turn-start refreeze keeps the prompt");
    assert_eq!(first["tools"], second["tools"], "and the tools array");
    let messages = second["messages"].as_array().unwrap();
    let note = messages
        .iter()
        .find(|m| {
            m["role"] == "user"
                && m["content"].as_str().is_some_and(|c| c.starts_with("[extension refreeze:"))
        })
        .expect("the turn-start refreeze note is in the model's transcript");
    let content = note["content"].as_str().unwrap();
    assert!(
        content.contains("checksum"),
        "the note names the tool that appeared: {content}"
    );
    // The trailing note ends the last message on the wire, the user's
    // prompt, and adds none; the refreeze receipt precedes the prompt.
    let last = messages.last().unwrap();
    let (prompt, _) = last["content"]
        .as_str()
        .unwrap()
        .split_once(&note_marker())
        .unwrap_or_else(|| panic!("the request ends with the trailing note: {last}"));
    assert_eq!(last["role"], "user");
    assert_eq!(prompt, "second turn", "the user's prompt stays the final history message; the receipt precedes it");
    let _ = std::fs::remove_dir_all(dir);
}

const MEMORY_WRITE: &str = "# archive rotation interval is 17 days\n\nSeen in corpus/doc04.txt.\n";

fn request(bodies: &[String], i: usize) -> serde_json::Value {
    serde_json::from_str(&bodies[i]).unwrap()
}

/// Saving a memory must not rewrite the session's prompt. Memory bytes used
/// to sit in the extension fingerprint, so the call that saved a fact
/// replaced the system message and rewrote the whole transcript: the next
/// request missed the provider's prompt cache from its first byte, only to
/// show the model a fact it had just written. The prefix stays byte-identical
/// across the write and no refreeze receipt is emitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_write_keeps_the_frozen_prompt_and_emits_no_receipt() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({
                "path": ".openmax/memory/rotation-interval.md",
                "content": MEMORY_WRITE
            }),
        ),
        completion_with_text("noted"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    let events = drive_turn(&core, &mut rx, "memory-frozen", &project, "remember it").await;
    assert_eq!(
        std::fs::read_to_string(project.join(".openmax/memory/rotation-interval.md")).unwrap(),
        MEMORY_WRITE,
        "the memory write landed"
    );
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let (first, second) = (request(&bodies, 0), request(&bodies, 1));
    assert_eq!(second["messages"][0]["role"], "system");
    assert_eq!(
        first["messages"][0], second["messages"][0],
        "a memory write must leave the frozen prompt byte-identical"
    );
    assert_eq!(first["tools"], second["tools"], "and the tool schemas with it");
    let messages = second["messages"].as_array().unwrap();
    let tool = messages.iter().find(|m| m["role"] == "tool").unwrap()["content"].as_str().unwrap();
    assert!(!tool.contains("[extension refreeze:"), "no receipt rides the memory write: {tool}");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Refrozen { .. })),
        "no refreeze is announced: {events:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A memory write refreshes the note from disk, with no refreeze and no
/// receipt, so the saved fact's line rides the next request; a tool write
/// after it still refreezes, and that receipt names the memory the rebuilt
/// index gained, its baseline being the generation's own scan. The prompt
/// stays as it was through both writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_write_still_refreezes_and_rebuilds_the_memory_index() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let manifest = "name = \"wordfreq\"\ndescription = \"top-n words\"\ncommand = \"/bin/echo\"\nmutating = false\n";
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({
                "path": ".openmax/memory/rotation-interval.md",
                "content": MEMORY_WRITE
            }),
        ),
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/tools/wordfreq.toml", "content": manifest }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    let events = drive_turn(&core, &mut rx, "memory-then-tool", &project, "remember, then build").await;
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    let (first, second, third) = (request(&bodies, 0), request(&bodies, 1), request(&bodies, 2));
    assert_eq!(first["messages"][0], second["messages"][0], "the memory write froze nothing");
    assert_eq!(second["messages"][0], third["messages"][0], "the tool write leaves the prompt alone");
    let note_of = |body: &serde_json::Value| {
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
        last.split_once(&note_marker()).map(|(_, note)| note.to_string()).unwrap_or_default()
    };
    let note = note_of(&second);
    assert!(
        note.contains("rotation-interval: archive rotation interval is 17 days"),
        "the memory write refreshes the note: {note}"
    );
    let note = note_of(&third);
    assert!(
        note.contains("rotation-interval: archive rotation interval is 17 days"),
        "the refreeze rebuilds the memory index from disk: {note}"
    );
    let tools: Vec<&str> = third["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap())
        .collect();
    assert_eq!(tools.len(), 2);
    assert!(!tools[0].contains("[extension refreeze:"), "{}", tools[0]);
    assert!(tools[1].contains("[extension refreeze:"), "the tool write refreezes: {}", tools[1]);
    assert!(tools[1].contains("wordfreq"), "{}", tools[1]);
    assert!(
        tools[1].contains("Memory index rebuilt with this refreeze (indexed: rotation-interval)"),
        "the receipt names the memory the rebuilt index gained: {}",
        tools[1]
    );
    let refrozen = events.iter().filter(|e| matches!(e, AgentEvent::Refrozen { .. })).count();
    assert_eq!(refrozen, 1, "exactly one refreeze, for the tool: {events:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A memory file the prompt index REJECTS (bad stem) must not be claimed
/// indexed. The receipt's memory clause is built from the indexed selection,
/// so a refreeze that rebuilds the index after
/// `.openmax/memory/Invalid-Stem.md` was written names no such entry, and the
/// rebuilt prompt carries none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_memory_name_is_never_claimed_indexed() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let manifest = "name = \"wordfreq\"\ndescription = \"top-n words\"\ncommand = \"/bin/echo\"\nmutating = false\n";
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({
                "path": ".openmax/memory/Invalid-Stem.md",
                "content": "# a fact\n\nbody\n"
            }),
        ),
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/tools/wordfreq.toml", "content": manifest }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "bad-mem", &project, "remember badly").await;
    let bodies = bodies.lock().unwrap();
    let last = request(&bodies, bodies.len() - 1);
    let messages = last["messages"].as_array().unwrap();
    assert!(
        messages.iter().filter_map(|m| m["content"].as_str()).any(|c| c.contains("[extension refreeze:")),
        "the tool write refreezes, so the index was rebuilt"
    );
    for m in messages {
        if let Some(c) = m["content"].as_str() {
            assert!(
                !c.contains("indexed: Invalid-Stem"),
                "a rejected name must not be claimed indexed: {c}"
            );
        }
    }
    // And the rebuilt note carries no Invalid-Stem index line.
    let last = messages.last().unwrap()["content"].as_str().unwrap();
    let (_, note) = last.split_once(&note_marker()).unwrap_or_else(|| panic!("the request ends with the note: {last}"));
    assert!(!note.contains("Invalid-Stem"), "the note omits it: {note}");
    let _ = std::fs::remove_dir_all(dir);
}

/// Removing a tool file is named in the receipt as exactly that: the file,
/// and that it was removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_tool_names_the_file_as_removed() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join(".openmax/tools")).unwrap();
    let project = project.canonicalize().unwrap();
    let manifest_path = project.join(".openmax/tools/echoer.toml");
    std::fs::write(&manifest_path, "name = \"echoer\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n").unwrap();
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "bash",
            serde_json::json!({ "command": "rm .openmax/tools/echoer.toml" }),
        ),
        completion_with_text("gone"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "remove-tool", &project, "remove it").await;
    let bodies = bodies.lock().unwrap();
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let content = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        content.contains("[extension refreeze: .openmax/tools/echoer.toml removed."),
        "{content}"
    );
    assert!(!content.contains("Removed approved"), "{content}");
    assert!(!content.contains("--ledger"), "{content}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The receipt the model reads also reaches the WIRE as a harness_note, so a
/// custom frontend can render what the model sees. Without it the tool_end
/// output is bare and the NOT-loaded receipt is invisible off-transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_harness_note_reaches_the_wire_for_a_broken_tool_write() {
    let dir = std::env::temp_dir().join(format!("omx-receipt-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let broken = "name = \"wf\"\ndescription = \"d\"\n"; // missing command
    let (base_url, _bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/tools/wf.toml", "content": broken }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    open_max_core::agent::start_turn(std::sync::Arc::clone(&core), "wire-note".into(), project.clone(), "go".into()).unwrap();
    let mut note = None;
    loop {
        let env = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await.expect("30s").expect("open");
        match env.event {
            AgentEvent::ApprovalRequest { approval_id, .. } => { core.respond_approval(&approval_id, true); }
            AgentEvent::HarnessNote { text, .. } => {
                if text.contains("NOT loaded") { note = Some(text); }
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    let note = note.expect("the NOT-loaded receipt reaches the wire as a harness_note");
    assert!(note.contains("wf.toml"), "{note}");
    let _ = std::fs::remove_dir_all(dir);
}
