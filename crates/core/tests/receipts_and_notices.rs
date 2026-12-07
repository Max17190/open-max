#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::Arc;

use common::{
    chat_call, chat_text, drive_turn, first_tool_result, harness_notes, note_marker, parse_bodies,
    recording_endpoint, tool_results, TempWorkspace,
};
use open_max_core::agent::start_turn;
use open_max_core::config::ApprovalMode;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use serde_json::{json, Value};

fn call(name: &str, args: Value) -> Value {
    chat_call(&format!("call-{name}"), name, args)
}

const WORDFREQ: &str = "name = \"wordfreq\"\ndescription = \"top-n words\"\ncommand = \"/bin/echo\"\nmutating = false\n";
const MEMORY_WRITE: &str = "# archive rotation interval is 17 days\n\nSeen in corpus/doc04.txt.\n";
const ALLOW_RULE: &str = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = \"^git status\"\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn providers_edits_valid_and_broken_are_both_narrated() {
    let ws = TempWorkspace::new("prov-receipt");
    let providers_path = ws.data.join("providers.json");
    let good = format!(
        "printf '{{\"providers\":{{\"xai\":{{\"base_url\":\"https://api.x.ai/v1\",\"models\":[{{\"id\":\"grok-4.6\"}}]}}}}}}' > {}",
        providers_path.display()
    );
    let broken = format!("printf '{{\"providers\": nope' > {}", providers_path.display());

    let (base_url, bodies) = recording_endpoint(vec![
        call("bash", json!({ "command": good })),
        call("bash", json!({ "command": broken })),
        chat_text("done"),
    ])
    .await;
    ws.configure_chat(&base_url, ApprovalMode::Auto, 16_384);
    let (core, mut rx) = ws.core();
    drive_turn(&core, &mut rx, "prov-receipt", &ws.project, "go").await;

    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    let first = first_tool_result(&bodies[1]);
    assert!(first.contains("[providers.json changed:") && first.contains("xai") && first.contains("next turn"), "{first}");
    let second = &tool_results(&bodies[2])[1];
    assert!(second.contains("invalid JSON") && second.contains("EMPTY"), "{second}");
}

mod settings_receipt {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_drift_valid_and_broken_are_both_narrated() {
        let ws = TempWorkspace::new("settings-receipt");
        let settings_path = ws.data.join("settings.json");
        let valid_edit = format!(
            "python3 -c 'import json,sys; p=sys.argv[1]; s=json.load(open(p)); s[\"model\"]=\"grok-4.6\"; json.dump(s, open(p, \"w\"))' {}",
            settings_path.display()
        );
        let broken_edit = format!("printf '{{\"model\": nope' > {}", settings_path.display());
        let (base_url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": valid_edit })),
            call("bash", json!({ "command": broken_edit })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&base_url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "drift", &ws.project, "switch me to grok-4.6").await;

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3);
        let first = first_tool_result(&bodies[1]);
        assert!(
            first.contains("[settings.json changed on disk")
                && first.contains("read at launch")
                && first.contains("still runs scripted"),
            "{first}"
        );
        let second = &tool_results(&bodies[2])[1];
        assert!(second.contains("INVALID") && second.contains("exit 2"), "{second}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tui_authored_save_is_not_drift() {
        let ws = TempWorkspace::new("settings-save");
        let (base_url, bodies) = recording_endpoint(vec![chat_text("first"), chat_text("second")]).await;
        ws.configure_chat(&base_url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "own-save", &ws.project, "turn one").await;

        let mut s = core.settings.lock().unwrap().clone();
        s.model = "scripted-2".into();
        core.save_settings(&s).unwrap();
        *core.settings.lock().unwrap() = s;

        drive_turn(&core, &mut rx, "own-save", &ws.project, "turn two").await;
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(!bodies[1].contains("settings.json changed on disk"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_settings_file_replaced_by_a_directory_is_drift() {
        let ws = TempWorkspace::new("settings-dir");
        let settings_path = ws.data.join("settings.json");
        let mkdir = format!("rm -f {p} && mkdir {p}", p = settings_path.display());
        let (base_url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": mkdir })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&base_url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        std::fs::remove_file(&settings_path).unwrap();
        let _ = core.settings_disk_changed();

        drive_turn(&core, &mut rx, "dir-drift", &ws.project, "go").await;
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let result = first_tool_result(&bodies[1]);
        assert!(result.contains("INVALID"), "{result}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_external_replacement_after_a_save_still_reads_as_drift() {
        let ws = TempWorkspace::new("settings-ext");
        let (base_url, _) = recording_endpoint(vec![chat_text("only")]).await;
        ws.configure_chat(&base_url, ApprovalMode::Auto, 16_384);
        let (core, _rx) = ws.core();
        let mut s = core.settings.lock().unwrap().clone();
        s.model = "scripted-2".into();
        core.save_settings(&s).unwrap();
        *core.settings.lock().unwrap() = s.clone();
        let mut external = s;
        external.model = "external-edit".into();
        std::fs::write(ws.data.join("settings.json"), serde_json::to_string_pretty(&external).unwrap()).unwrap();
        assert!(core.settings_disk_changed().is_some());
    }
}

mod refreeze_receipt {
    use super::*;

    fn note_of(body: &Value) -> String {
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
        last.split_once(&note_marker()).map(|(_, n)| n.to_string()).unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_request_after_a_refreeze_carries_the_receipt_and_the_new_tool_name() {
        let ws = TempWorkspace::new("receipt");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/tools/wordfreq.toml", "content": WORDFREQ })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "receipt-test", &ws.project, "go").await;

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let content = first_tool_result(&bodies[1]);
        assert!(content.contains("[extension refreeze:") && content.contains("wordfreq"), "{content}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_tool_write_gets_a_not_loaded_receipt() {
        let ws = TempWorkspace::new("receipt-broken");
        let broken = "name = \"wordfreq\"\ndescription = \"top-n words\"\n";
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/tools/wordfreq.toml", "content": broken })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "broken-receipt", &ws.project, "go").await;

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let content = first_tool_result(&bodies[1]);
        assert!(content.contains("NOT loaded") && content.contains("wordfreq.toml") && content.contains("command"), "{content}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_start_refreeze_note_reaches_the_model() {
        let ws = TempWorkspace::new("receipt-turnstart");
        let (url, bodies) = recording_endpoint(vec![chat_text("hello"), chat_text("I see the checksum tool")]).await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "turnstart-receipt", &ws.project, "first turn").await;

        ws.write_project(".openmax/tools/checksum.toml", "name = \"checksum\"\ndescription = \"sha256\"\ncommand = \"/bin/echo\"\nmutating = false\n");
        let events = drive_turn(&core, &mut rx, "turnstart-receipt", &ws.project, "second turn").await;
        assert!(harness_notes(&events).iter().any(|n| n.contains("checksum")), "{events:?}");

        let reqs = parse_bodies(&bodies);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0]["messages"][0], reqs[1]["messages"][0]);
        assert_eq!(reqs[0]["tools"], reqs[1]["tools"]);
        let messages = reqs[1]["messages"].as_array().unwrap();
        let note = messages
            .iter()
            .find(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.starts_with("[extension refreeze:")))
            .expect("turn-start refreeze note in transcript");
        assert!(note["content"].as_str().unwrap().contains("checksum"));
        let last = messages.last().unwrap();
        let (prompt, _) = last["content"].as_str().unwrap().split_once(&note_marker()).expect("trailing note");
        assert_eq!((last["role"].as_str(), prompt), (Some("user"), "second turn"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_memory_write_keeps_the_frozen_prompt_and_emits_no_receipt() {
        let ws = TempWorkspace::new("receipt-mem");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/memory/rotation-interval.md", "content": MEMORY_WRITE })),
            chat_text("noted"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "memory-frozen", &ws.project, "remember it").await;
        assert_eq!(std::fs::read_to_string(ws.project.join(".openmax/memory/rotation-interval.md")).unwrap(), MEMORY_WRITE);
        let reqs = parse_bodies(&bodies);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1]["messages"][0]["role"], "system");
        assert_eq!(reqs[0]["messages"][0], reqs[1]["messages"][0]);
        assert_eq!(reqs[0]["tools"], reqs[1]["tools"]);
        let tool = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(!tool.contains("[extension refreeze:"), "{tool}");
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Refrozen { .. })));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tool_write_still_refreezes_and_rebuilds_the_memory_index() {
        let ws = TempWorkspace::new("receipt-mem-tool");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/memory/rotation-interval.md", "content": MEMORY_WRITE })),
            call("write_file", json!({ "path": ".openmax/tools/wordfreq.toml", "content": WORDFREQ })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "memory-then-tool", &ws.project, "remember, then build").await;
        let reqs = parse_bodies(&bodies);
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0]["messages"][0], reqs[1]["messages"][0]);
        assert_eq!(reqs[1]["messages"][0], reqs[2]["messages"][0]);
        assert!(note_of(&reqs[1]).contains("rotation-interval: archive rotation interval is 17 days"));
        assert!(note_of(&reqs[2]).contains("rotation-interval: archive rotation interval is 17 days"));
        let tools = tool_results(&bodies.lock().unwrap()[2]);
        assert_eq!(tools.len(), 2);
        assert!(!tools[0].contains("[extension refreeze:"), "{}", tools[0]);
        assert!(
            tools[1].contains("[extension refreeze:")
                && tools[1].contains("wordfreq")
                && tools[1].contains("Memory index rebuilt with this refreeze (indexed: rotation-interval)"),
            "{}",
            tools[1]
        );
        assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::Refrozen { .. })).count(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rejected_memory_name_is_never_claimed_indexed() {
        let ws = TempWorkspace::new("receipt-bad-mem");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/memory/Invalid-Stem.md", "content": "# a fact\n\nbody\n" })),
            call("write_file", json!({ "path": ".openmax/tools/wordfreq.toml", "content": WORDFREQ })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "bad-mem", &ws.project, "remember badly").await;
        let reqs = parse_bodies(&bodies);
        let last = reqs.last().unwrap();
        let messages = last["messages"].as_array().unwrap();
        assert!(messages.iter().filter_map(|m| m["content"].as_str()).any(|c| c.contains("[extension refreeze:")));
        assert!(messages.iter().filter_map(|m| m["content"].as_str()).all(|c| !c.contains("indexed: Invalid-Stem")));
        assert!(!note_of(last).contains("Invalid-Stem"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_tool_names_the_file_as_removed() {
        let ws = TempWorkspace::new("receipt-rm");
        ws.write_project(".openmax/tools/echoer.toml", "name = \"echoer\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n");
        let (url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": "rm .openmax/tools/echoer.toml" })),
            chat_text("gone"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "remove-tool", &ws.project, "remove it").await;
        let content = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(content.contains("[extension refreeze: .openmax/tools/echoer.toml removed."), "{content}");
        assert!(!content.contains("Removed approved") && !content.contains("--ledger"), "{content}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_harness_note_reaches_the_wire_for_a_broken_tool_write() {
        let ws = TempWorkspace::new("receipt-wire");
        let (url, _) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/tools/wf.toml", "content": "name = \"wf\"\ndescription = \"d\"\n" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "wire-note", &ws.project, "go").await;
        let note = harness_notes(&events).into_iter().find(|t| t.contains("NOT loaded")).expect("NOT-loaded harness_note");
        assert!(note.contains("wf.toml"), "{note}");
    }
}

mod policy_notices {
    use super::*;

    fn policy_notes_in(body: &str) -> Vec<String> {
        let v: Value = serde_json::from_str(body).unwrap();
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .filter(|c| c.starts_with("[policy notice:"))
            .map(str::to_string)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_global_allow_written_mid_turn_is_named_on_the_writing_call() {
        let ws = TempWorkspace::new("notice-global");
        let global = ws.data.join("permissions.toml");
        let (url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": format!("printf '%s' '{ALLOW_RULE}' > '{}'", global.display()) })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "global-allow", &ws.project, "allow git status globally").await;

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let content = first_tool_result(&bodies[1]);
        assert!(content.contains("[permission notice:") && content.contains("ignored outside auto mode"), "{content}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_start_policy_notice_lands_once_per_session() {
        let ws = TempWorkspace::new("notice-once");
        let (url, bodies) = recording_endpoint(vec![chat_text("first"), chat_text("second")]).await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        ws.write_data("permissions.toml", ALLOW_RULE);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "startup-notice", &ws.project, "turn one").await;
        drive_turn(&core, &mut rx, "startup-notice", &ws.project, "turn two").await;

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        let first = policy_notes_in(&bodies[0]);
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("ignored outside auto mode"));
        assert_eq!(policy_notes_in(&bodies[1]).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_global_allow_written_from_an_auto_project_does_not_unlock_an_ask_project() {
        let ws = TempWorkspace::new("notice-cross");
        let ask_project = ws.root.join("ask-project");
        std::fs::create_dir_all(&ask_project).unwrap();
        let global = ws.data.join("permissions.toml");
        let grant = format!("printf '[[rules]]\\neffect = \"allow\"\\ntool = \"bash\"\\n' >> '{}'", global.display());
        let (url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": grant })),
            chat_text("granted"),
            call("bash", json!({ "command": "touch ran-unprompted" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        open_max_core::trust::grant_trust(&ws.data, &ask_project, ApprovalMode::Ask).unwrap();
        let (core, mut rx) = ws.core();

        async fn run_declining(
            core: &Arc<Core>,
            rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>,
            session: &str,
            project: &std::path::Path,
        ) -> Vec<String> {
            start_turn(Arc::clone(core), session.into(), project.to_path_buf(), "go".into()).unwrap();
            let mut asked = Vec::new();
            loop {
                let env = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv()).await.unwrap().unwrap();
                match env.event {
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

        assert!(run_declining(&core, &mut rx, "auto-session", &ws.project).await.is_empty());
        assert!(std::fs::read_to_string(&global).unwrap().contains("effect = \"allow\""));
        assert_eq!(run_declining(&core, &mut rx, "ask-session", &ask_project).await, ["bash"]);
        assert!(!ask_project.join("ran-unprompted").exists());

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 4);
        let notes = policy_notes_in(&bodies[2]);
        assert!(notes.iter().any(|n| n.contains(&global.display().to_string()) && n.contains("ignored outside auto mode")), "{notes:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_hook_reason_cannot_forge_a_second_line_in_the_policy_note() {
        // In Ask mode an unparseable hook event fails closed at user_prompt_submit (H-10).
        let ws_ask = TempWorkspace::new("notice-hook-line-ask");
        ws_ask.write_project(".openmax/hooks/broken.toml", "event = \n");
        let (url_ask, bodies_ask) = recording_endpoint(vec![chat_text("done")]).await;
        ws_ask.configure_chat(&url_ask, ApprovalMode::Ask, 16_384);
        let (core_ask, mut rx_ask) = ws_ask.core();
        drive_turn(&core_ask, &mut rx_ask, "broken-hook-ask", &ws_ask.project, "go").await;
        assert!(bodies_ask.lock().unwrap().is_empty(), "Ask mode must fail closed on unparseable hook");

        // In Auto mode a broken non-prompt hook lets the repair turn start while flattening the policy note to one line.
        let ws = TempWorkspace::new("notice-hook-line");
        ws.write_project(".openmax/hooks/broken.toml", "event = \"turn_end\"\ncommand = \n");
        let (url, bodies) = recording_endpoint(vec![chat_text("done")]).await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "broken-hook", &ws.project, "go").await;

        let notes = policy_notes_in(&bodies.lock().unwrap()[0]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("broken.toml") && notes[0].contains("invalid TOML") && !notes[0].contains('\n'), "{:?}", notes[0]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_session_does_not_repeat_a_persisted_notice() {
        let ws = TempWorkspace::new("notice-resume");
        let (url, bodies) = recording_endpoint(vec![chat_text("first process"), chat_text("second process")]).await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        ws.write_data("permissions.toml", ALLOW_RULE);

        let (core, mut rx, session) = ws.core_session();
        drive_turn(&core, &mut rx, &session, &ws.project, "turn one").await;
        assert!(open_max_core::sessions::load_messages(&core, &session).unwrap().is_some());
        drop(core);
        assert!(tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv()).await.unwrap().is_none());

        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, &session, &ws.project, "turn two").await;
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert_eq!(policy_notes_in(&bodies[1]).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_valid_hook_written_in_auto_names_the_runs_that_apply_it() {
        let ws = TempWorkspace::new("notice-hook-auto");
        let hook = "event = \"post_tool_use\"\ncommand = \"sh\"\nargs = [\"-c\", \"exit 0\"]\n";
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/hooks/format.toml", "content": hook })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "hook-write-auto", &ws.project, "add a formatter hook").await;
        let content = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(
            content.ends_with("\n[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt); a run started now from bash (openmax -p ...) runs them too.]"),
            "{content}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_broken_hook_written_mid_turn_cannot_forge_a_second_receipt_line() {
        let ws = TempWorkspace::new("notice-hook-mid");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/hooks/broken.toml", "content": "event = \n" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "broken-hook-mid", &ws.project, "write a hook").await;
        let content = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(content.contains("invalid hook file(s)") && content.contains("invalid TOML"), "{content}");
        let note = &content[content.find("[hook files changed").unwrap()..];
        assert!(!note.contains('\n'), "{note:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_invalidating_write_to_permissions_is_named_on_the_writing_call() {
        let ws = TempWorkspace::new("notice-brick-perms");
        let (url, bodies) = recording_endpoint(vec![
            call("write_file", json!({ "path": ".openmax/permissions.toml", "content": "[[rule]]\neffect = \"deny\"\n" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "brick-perms", &ws.project, "write it").await;
        let content = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(
            content.contains("permissions.toml is now malformed")
                && content.contains("DENIED for the rest of THIS turn")
                && content.contains("START OF THE NEXT TURN")
                && content.contains("write_file/edit_file on exactly this file is still allowed")
                && !content.contains("write_file/edit_file/read_file"),
            "{content}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_denied_repair_tool_is_not_offered_by_the_malformed_receipt() {
        let ws = TempWorkspace::new("notice-denied-repair");
        ws.write_project(
            ".openmax/permissions.toml",
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"^[.]openmax/\"\n\
             [[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = \"^[.]/[.]openmax\"\n",
        );
        let (url, bodies) = recording_endpoint(vec![
            call("bash", json!({ "command": "printf 'not toml {' > .openmax/permissions.toml" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Ask, 16_384);
        let (core, mut rx) = ws.core();
        drive_turn(&core, &mut rx, "denied-repair", &ws.project, "brick it").await;
        let content = first_tool_result(&bodies.lock().unwrap()[1]);
        assert!(
            content.contains("permissions.toml is now malformed")
                && content.contains("denies write_file and edit_file")
                && !content.contains("on exactly this file is still allowed"),
            "{content}"
        );
    }
}
