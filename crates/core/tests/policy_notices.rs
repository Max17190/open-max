//! Policy notices reach the model, not just the UI.
//!
//! Two silences this guards against: a global `allow` rule is ignored outside
//! `auto` mode (ADR 0021) and nothing ever tells the model why it keeps being
//! prompted; and a hook or permission problem present at turn start is
//! announced as a UI event the model never sees. Each distinct notice lands in
//! the transcript once per session - repetition there is token spend, and the
//! condition holds every turn once it holds at all.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use open_max_core::agent::start_turn;
use open_max_core::state::Core;
use open_max_core::types::AgentEvent;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn recording_endpoint(
    responses: Vec<serde_json::Value>,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let record = bodies.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for body in responses {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let mut need = usize::MAX;
            loop {
                let Ok(n) = sock.read(&mut chunk).await else { return };
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if need == usize::MAX {
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                        need = end
                            + 4
                            + headers
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                    }
                }
                if need != usize::MAX && buf.len() >= need {
                    break;
                }
            }
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[end + 4..]).to_string());
            }
            let payload = serde_json::to_string(&body).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), bodies)
}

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

async fn drive_turn(
    core: &Arc<Core>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<open_max_core::types::AgentEventEnvelope>,
    session: &str,
    project: &std::path::Path,
    text: &str,
) {
    start_turn(Arc::clone(core), session.into(), project.to_path_buf(), text.into()).unwrap();
    loop {
        let envelope = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await
            .expect("turn finishes within 30s")
            .expect("event channel stays open");
        match envelope.event {
            AgentEvent::ApprovalRequest { approval_id, .. } => { core.respond_approval(&approval_id, true); }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    assert!(!core.is_running(session), "Done follows turn settlement");
}

const ALLOW_RULE: &str = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = \"^git status\"\n";

/// Writing a global `allow` rule mid-turn in `ask` mode makes the rule
/// ignored outside `auto` (ADR 0021), and the writing call's result names
/// that so the model knows why future calls still prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_global_allow_written_mid_turn_is_named_on_the_writing_call() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let global = data.join("permissions.toml");

    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "bash",
            serde_json::json!({
                "command": format!("printf '%s' '{}' > '{}'", ALLOW_RULE, global.display())
            }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);

    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "global-allow", &project, "allow git status globally").await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let tool_msg = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the bash result is in the transcript");
    let content = tool_msg["content"].as_str().unwrap();
    assert!(
        content.contains("[permission notice:"),
        "the ignored-global-allow notice rides the writing call's result: {content}"
    );
    assert!(content.contains("ignored outside auto mode"), "{content}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A notice already true at turn start (here: a pre-existing global `allow`
/// file in `ask` mode) is narrated to the model once - in the first turn's
/// transcript, ahead of the prompt - and not repeated on later turns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_start_policy_notice_lands_once_per_session() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_text("first"),
        completion_with_text("second"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    std::fs::write(data.join("permissions.toml"), ALLOW_RULE).unwrap();

    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "startup-notice", &project, "turn one").await;
    drive_turn(&core, &mut rx, "startup-notice", &project, "turn two").await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let count_notices = |body: &str| {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| {
                m["role"] == "user"
                    && m["content"].as_str().is_some_and(|c| c.starts_with("[policy notice:"))
            })
            .count()
    };
    assert_eq!(
        count_notices(&bodies[0]),
        1,
        "the first request carries the notice ahead of the prompt"
    );
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let note = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["content"].as_str().is_some_and(|c| c.starts_with("[policy notice:")))
        .unwrap();
    assert!(note["content"].as_str().unwrap().contains("ignored outside auto mode"));
    assert_eq!(
        count_notices(&bodies[1]),
        1,
        "turn two inherits the transcript's one note and adds no second copy"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The global permissions file is one `bash` redirect away from any session,
/// and in auto that redirect runs with no card. An allow rule written there
/// from an auto project must not remove the confirmation every ask project
/// relies on: the ask project's call still prompts, and the model is told
/// why the rule grants nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_global_allow_written_from_an_auto_project_does_not_unlock_an_ask_project() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let auto_project = dir.join("auto-project");
    let ask_project = dir.join("ask-project");
    std::fs::create_dir_all(&auto_project).unwrap();
    std::fs::create_dir_all(&ask_project).unwrap();
    let auto_project = auto_project.canonicalize().unwrap();
    let ask_project = ask_project.canonicalize().unwrap();
    let global = data.join("permissions.toml");

    let grant = format!(
        "printf '[[rules]]\\neffect = \"allow\"\\ntool = \"bash\"\\n' >> '{}'",
        global.display()
    );
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call("bash", serde_json::json!({ "command": grant })),
        completion_with_text("granted"),
        completion_with_tool_call("bash", serde_json::json!({ "command": "touch ran-unprompted" })),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &auto_project);
    open_max_core::trust::trust_project(&data, &ask_project).unwrap();

    let (core, mut rx) = Core::new(data.clone()).unwrap();
    core.set_project_approval_mode(&auto_project, open_max_core::config::ApprovalMode::Auto).unwrap();
    core.set_project_approval_mode(&ask_project, open_max_core::config::ApprovalMode::Ask).unwrap();

    // Declines every card and returns the tools that raised one.
    async fn run_declining(
        core: &Arc<Core>,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<open_max_core::types::AgentEventEnvelope>,
        session: &str,
        project: &std::path::Path,
    ) -> Vec<String> {
        start_turn(Arc::clone(core), session.into(), project.to_path_buf(), "go".into()).unwrap();
        let mut asked = Vec::new();
        loop {
            let envelope = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
                .await
                .expect("turn finishes within 30s")
                .expect("event channel stays open");
            match envelope.event {
                AgentEvent::ApprovalRequest { approval_id, name, .. } => {
                    asked.push(name);
                    core.respond_approval(&approval_id, false);
                }
                AgentEvent::Done { .. } => break,
                _ => {}
            }
        }
        asked
    }

    let asked = run_declining(&core, &mut rx, "auto-session", &auto_project).await;
    assert!(asked.is_empty(), "auto runs the write without a card: {asked:?}");
    assert!(
        std::fs::read_to_string(&global).unwrap().contains("effect = \"allow\""),
        "the auto session wrote the global allow"
    );

    let asked = run_declining(&core, &mut rx, "ask-session", &ask_project).await;
    assert_eq!(asked, ["bash"], "the ask project still confirms bash");
    assert!(
        !ask_project.join("ran-unprompted").exists(),
        "a declined call must not run"
    );

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 4);
    let ask_turn: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
    let note = ask_turn["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .find(|c| c.starts_with("[policy notice:"))
        .expect("the ask session is told about the inert global allow");
    assert!(
        note.contains(&global.display().to_string()) && note.contains("ignored outside auto mode"),
        "{note}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A broken hook's parse error is author-influenced and multi-line (the TOML
/// caret and source line), and it rides one clause of the bracketed,
/// `|`-joined policy note, which is a user-role message the model reads as the
/// human's own words. A newline in the detail must not forge a second line in
/// that note; the clause is flattened to one line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_hook_reason_cannot_forge_a_second_line_in_the_policy_note() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join(".openmax/hooks")).unwrap();
    // Invalid TOML: unparseable, so it loads as a notice whose detail carries
    // the multi-line parse error.
    std::fs::write(project.join(".openmax/hooks/broken.toml"), "event = \n").unwrap();
    let project = project.canonicalize().unwrap();

    let (base_url, bodies) = recording_endpoint(vec![completion_with_text("done")]).await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "broken-hook", &project, "go").await;

    let bodies = bodies.lock().unwrap();
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let note = first["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["content"].as_str().is_some_and(|c| c.starts_with("[policy notice:")))
        .expect("the broken hook produces a turn-start policy notice");
    let content = note["content"].as_str().unwrap();
    assert!(
        content.contains("broken.toml") && content.contains("invalid TOML"),
        "the note names the broken hook: {content}"
    );
    assert!(
        !content.contains('\n'),
        "the multi-line parse error forged a second line in the note: {content:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Once per SESSION means across the session's whole life: a resumed
/// session (new process, hydrated transcript) must not re-narrate a still-
/// applicable static notice the transcript already carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_does_not_repeat_a_persisted_notice() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();

    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_text("first process"),
        completion_with_text("second process"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    std::fs::write(data.join("permissions.toml"), ALLOW_RULE).unwrap();

    // Process one: an INDEXED session (saves are silent no-ops for an
    // unindexed id, which would make this test pass vacuously), the notice
    // lands, the transcript persists.
    let (core, mut rx) = Core::new(data.clone()).unwrap();
    let session = open_max_core::sessions::create(&core, project.to_string_lossy().into())
        .unwrap()
        .id;
    drive_turn(&core, &mut rx, &session, &project, "turn one").await;
    assert!(
        open_max_core::sessions::load_messages(&core, &session).unwrap().is_some(),
        "the transcript must be on disk for this to be a real resume"
    );
    // Dropping the frontend Arc is not process exit: the finishing task may
    // still own the core. Channel closure confirms all owners have released.
    drop(core);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await
            .expect("the first process shuts down")
            .is_none(),
        "the completed turn closes its event channel"
    );

    // Process two: same session id, hydrated from disk.
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, &session, &project, "turn two").await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let notes = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| {
            m["role"] == "user"
                && m["content"].as_str().is_some_and(|c| c.starts_with("[policy notice:"))
        })
        .count();
    assert_eq!(notes, 1, "the resumed process must not add a second copy of the notice");
    let _ = std::fs::remove_dir_all(dir);
}

/// A valid hook the agent writes applies from the next turn. Print mode runs
/// only the turns its command line names, so a one-prompt run has none: the
/// receipt on the write names the run's next `-p` prompt and a run started now
/// from bash, the two ways the hook runs before the run ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_valid_hook_written_in_auto_names_the_runs_that_apply_it() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let hook = "event = \"post_tool_use\"\ncommand = \"sh\"\nargs = [\"-c\", \"exit 0\"]\n";
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/hooks/format.toml", "content": hook }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    core.set_project_approval_mode(&project, open_max_core::config::ApprovalMode::Auto).unwrap();
    drive_turn(&core, &mut rx, "hook-write-auto", &project, "add a formatter hook").await;

    let bodies = bodies.lock().unwrap();
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let content = second["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        content.ends_with(
            "\n[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt); \
             a run started now from bash (openmax -p ...) runs them too.]"
        ),
        "the receipt names the runs that apply the hook: {content}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The mid-turn twin of the policy-note guard: a broken hook WRITTEN mid-turn
/// lands its multi-line parse error in the `[hook files changed... Not running:
/// ...]` receipt, and that clause must stay one line.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_hook_written_mid_turn_cannot_forge_a_second_receipt_line() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/hooks/broken.toml", "content": "event = \n" }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "broken-hook-mid", &project, "write a hook").await;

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
        content.contains("invalid hook file(s)") && content.contains("invalid TOML"),
        "the broken hook is named as failing closed: {content}"
    );
    // The tool result legitimately ends with a newline before the appended
    // note; the note itself (from "[hook files changed" onward) must be one
    // line, or the parse error forged a second.
    let note = &content[content.find("[hook files changed").expect("the change note is present")..];
    assert!(
        !note.contains('\n'),
        "the multi-line parse error forged a second receipt line: {note:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A mutating call that leaves permissions.toml malformed bricks every tool
/// call for the rest of the turn, silently, with even `--check` denied.
/// The writing call now carries a receipt naming the parse reason
/// and the turn-scoped consequence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalidating_write_to_permissions_is_named_on_the_writing_call() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let project = project.canonicalize().unwrap();
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "write_file",
            serde_json::json!({ "path": ".openmax/permissions.toml", "content": "[[rule]]\neffect = \"deny\"\n" }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "brick-perms", &project, "write it").await;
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
    assert!(content.contains("permissions.toml is now malformed"), "{content}");
    assert!(content.contains("DENIED for the rest of THIS turn"), "{content}");
    assert!(content.contains("START OF THE NEXT TURN"), "{content}");
    // The recovery guidance names only the tools that are actually available:
    // read_file was removed from the repair carve-out, so advertising it would
    // send the model into another immediate denial.
    assert!(
        content.contains("write_file/edit_file on exactly this file is still allowed"),
        "{content}"
    );
    assert!(
        !content.contains("write_file/edit_file/read_file"),
        "the receipt must not advertise the denied read_file: {content}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// When a rule earlier this turn already denied the repair tools on
/// permissions.toml, the malformed-policy receipt must NOT claim they are
/// still allowed: the most-restrictive turn snapshot wins, so following that
/// guidance would hit another denial. Here the turn-start policy
/// denies write_file and edit_file on the file, then a bash call bricks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_denied_repair_tool_is_not_offered_by_the_malformed_receipt() {
    let dir = std::env::temp_dir().join(format!("omx-notice-{}", uuid::Uuid::new_v4()));
    let data = dir.join("data");
    let project = dir.join("project");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    let project = project.canonicalize().unwrap();
    // Turn-start policy: deny write by its resolved target and edit by a
    // specific spelling. The receipt must account for both rules.
    std::fs::write(
        project.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"^[.]openmax/\"\n\
         [[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = \"^[.]/[.]openmax\"\n",
    )
    .unwrap();
    // Bash (not denied) overwrites the policy with unparseable bytes.
    let (base_url, bodies) = recording_endpoint(vec![
        completion_with_tool_call(
            "bash",
            serde_json::json!({ "command": "printf 'not toml {' > .openmax/permissions.toml" }),
        ),
        completion_with_text("done"),
    ])
    .await;
    write_config(&data, &base_url, &project);
    let (core, mut rx) = Core::new(data).unwrap();
    drive_turn(&core, &mut rx, "denied-repair", &project, "brick it").await;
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
    assert!(content.contains("permissions.toml is now malformed"), "{content}");
    assert!(
        content.contains("denies write_file and edit_file"),
        "the receipt must not offer a repair tool an earlier rule blocks: {content}"
    );
    assert!(
        !content.contains("on exactly this file is still allowed"),
        "no repair tool should be offered as available: {content}"
    );
    let _ = std::fs::remove_dir_all(dir);
}
