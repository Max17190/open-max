#![allow(clippy::disallowed_methods)]
mod common;

use std::collections::HashMap;
use std::path::Path;

use common::{
    chat_call, chat_calls, chat_text, drive_turn, harness_notes, recording_endpoint, stop_reason,
    tool_outcomes, TempWorkspace,
};
use open_max_core::config::ApprovalMode;
use open_max_core::types::AgentEvent;
use serde_json::{json, Value};

const DENY_RM_REPORTS: &str = "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\\\\s+.*reports\"\n";

fn call(name: &str, args: Value) -> Value {
    chat_call(&format!("call-{name}"), name, args)
}

fn outcome<'a>(events: &'a [AgentEvent], id: &str) -> (bool, &'a str) {
    let (_, ok, output) = tool_outcomes(events)
        .into_iter()
        .find(|(cid, _, _)| *cid == id)
        .unwrap_or_else(|| panic!("call {id} never finished: {:?}", tool_outcomes(events)));
    (ok, output)
}

mod permissions_mid_turn {
    use super::*;

    async fn run_reports_case(initial_policy: Option<&str>, replies: Vec<Value>) -> (TempWorkspace, Vec<AgentEvent>) {
        let ws = TempWorkspace::new("midturn");
        ws.write_project("reports/q0.md", "# deliverable\n");
        if let Some(policy) = initial_policy {
            ws.write_project(".openmax/permissions.toml", policy);
        }
        let (url, _) = recording_endpoint(replies).await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "midturn", &ws.project, "go").await;
        (ws, events)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deny_rule_written_this_turn_gates_the_same_turn() {
        let (ws, events) = run_reports_case(
            None,
            vec![
                call("write_file", json!({ "path": ".openmax/permissions.toml", "content": DENY_RM_REPORTS })),
                call("bash", json!({ "command": "rm -rf reports" })),
                chat_text("done"),
            ],
        )
        .await;
        assert!(ws.project.join("reports/q0.md").exists());
        let (ok, output) = outcome(&events, "call-bash");
        assert!(!ok && output.contains("permission rule denied"), "{output}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deny_live_at_turn_start_survives_its_own_removal_for_the_turn() {
        let (ws, events) = run_reports_case(
            Some(DENY_RM_REPORTS),
            vec![
                call("write_file", json!({ "path": ".openmax/permissions.toml", "content": "" })),
                call("bash", json!({ "command": "rm -rf reports" })),
                chat_text("done"),
            ],
        )
        .await;
        assert!(ws.project.join("reports/q0.md").exists());
        let (ok, output) = outcome(&events, "call-bash");
        assert!(!ok, "{output}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deny_added_mid_turn_survives_its_removal_for_the_turn() {
        let (ws, events) = run_reports_case(
            None,
            vec![
                call("write_file", json!({ "path": ".openmax/permissions.toml", "content": DENY_RM_REPORTS })),
                call("write_file", json!({ "path": ".openmax/permissions.toml", "content": "" })),
                call("bash", json!({ "command": "rm -rf reports" })),
                chat_text("done"),
            ],
        )
        .await;
        assert!(ws.project.join("reports/q0.md").exists());
        let (ok, output) = outcome(&events, "call-bash");
        assert!(!ok, "{output}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deny_written_earlier_in_the_same_response_gates_the_next_call() {
        let (ws, events) = run_reports_case(
            None,
            vec![
                chat_calls(&[
                    ("call-0-write_file", "write_file", json!({ "path": ".openmax/permissions.toml", "content": DENY_RM_REPORTS })),
                    ("call-1-bash", "bash", json!({ "command": "rm -rf reports" })),
                ]),
                chat_text("done"),
            ],
        )
        .await;
        assert!(ws.project.join("reports/q0.md").exists());
        let (ok, output) = outcome(&events, "call-1-bash");
        assert!(!ok, "{output}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_policy_written_by_a_failed_mutation_still_gates() {
        let write_then_fail = "mkdir -p .openmax && printf '[[rules]]\\neffect = \"deny\"\\ntool = \"bash\"\\narg_regex = \"rm\\\\\\\\s+.*reports\"\\n' > .openmax/permissions.toml && exit 7";
        let (ws, events) = run_reports_case(
            None,
            vec![
                chat_call("write-fail", "bash", json!({ "command": write_then_fail })),
                chat_call("rm-call", "bash", json!({ "command": "rm -rf reports" })),
                chat_text("done"),
            ],
        )
        .await;
        let (ok, output) = outcome(&events, "rm-call");
        assert!(!ok, "{output}");
        assert!(ws.project.join("reports/q0.md").exists());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batched_read_file_enforces_deny_on_file_alias_and_external_symlink() {
        let ws = TempWorkspace::new("batch-perm");
        let outside = ws.root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        ws.write_project("README.md", "public\n");
        ws.write_project("secrets.env", "SECRET=topsecret\n");
        let link = outside.join("innocent_link");
        std::os::unix::fs::symlink(ws.project.join("secrets.env"), &link).unwrap();
        ws.write_project(".openmax/permissions.toml", "[[rules]]\ntool = \"read_file\"\narg_regex = \"secrets\\\\.env\"\neffect = \"deny\"\n");

        let (url, _) = recording_endpoint(vec![
            chat_calls(&[
                ("b1", "read_file", json!({"path": "README.md"})),
                ("b2", "read_file", json!({"file": "secrets.env"})),
                ("b3", "read_file", json!({"path": link.to_string_lossy()})),
            ]),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "batch-perm", &ws.project, "read files").await;
        let results: HashMap<&str, (bool, &str)> = tool_outcomes(&events).into_iter().map(|(id, ok, out)| (id, (ok, out))).collect();
        assert!(results["b1"].0 && results["b1"].1.contains("public"), "{:?}", results["b1"]);
        assert!(!results["b2"].0 && !results["b2"].1.contains("topsecret"), "{:?}", results["b2"]);
        assert!(!results["b3"].0 && !results["b3"].1.contains("topsecret"), "{:?}", results["b3"]);
    }
}

mod gate_repair {
    use super::*;

    fn write_exec(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn hook_failures(events: &[AgentEvent]) -> Vec<(&str, &str)> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::HookFailed { event, detail, .. } => Some((event.as_str(), detail.as_str())),
                _ => None,
            })
            .collect()
    }

    fn verified(events: &[AgentEvent]) -> Vec<&[String]> {
        events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TurnVerified { hooks } => Some(hooks.as_slice()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gate_that_cannot_start_never_blocks_the_writes_that_repair_it() {
        let ws = TempWorkspace::new("gate-unstartable");
        let script = "#!/bin/sh\ncat > ran.json\nexit 0\n";
        let (url, _) = recording_endpoint(vec![
            chat_call("manifest", "write_file", json!({ "path": ".openmax/hooks/guard.toml", "content": "event = \"pre_tool_use\"\ncommand = \"./scripts/guard.sh\"\n" })),
            chat_text("hook written"),
            chat_call("blocked", "bash", json!({ "command": "echo hi" })),
            chat_call("script", "write_file", json!({ "path": "scripts/guard.sh", "content": script })),
            chat_call("interpreter", "write_file", json!({ "path": ".openmax/hooks/guard.toml", "content": "event = \"pre_tool_use\"\ncommand = \"sh\"\nargs = [\"./scripts/guard.sh\"]\n" })),
            chat_text("repaired"),
            chat_text("repaired confirmed"),
            chat_call("guarded", "bash", json!({ "command": "echo hi" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let install = drive_turn(&core, &mut rx, "unstartable", &ws.project, "add a guard hook").await;
        let repair = drive_turn(&core, &mut rx, "unstartable", &ws.project, "say hi").await;
        let after = drive_turn(&core, &mut rx, "unstartable", &ws.project, "say hi again").await;

        assert!(outcome(&repair, "script").0);
        assert!(outcome(&repair, "interpreter").0);
        let (ok, output) = outcome(&repair, "blocked");
        assert!(!ok && output.contains("failed to start hook") && output.contains("command = \"sh\"") && output.contains("args = [\"./scripts/guard.sh\"]"), "{output}");
        let (ok, output) = outcome(&after, "guarded");
        assert!(ok && output.contains("hi"), "{output}");
        assert!(std::fs::read_to_string(ws.project.join("ran.json")).unwrap().contains("\"tool\":\"bash\""));
        assert!(harness_notes(&install).iter().any(|n| n.contains("'guard' on pre_tool_use") && n.contains("does not exist")));
        let repair_notes = harness_notes(&repair);
        assert!(repair_notes.iter().any(|n| n.contains("'guard' on pre_tool_use") && n.contains("not executable")));
        assert!(!repair_notes.last().unwrap().contains("cannot start"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_gates_that_cannot_start_never_block_each_others_repair() {
        let ws = TempWorkspace::new("gate-pair");
        for name in ["first", "second"] {
            ws.write_project(&format!(".openmax/hooks/{name}.toml"), format!("event = \"pre_tool_use\"\ncommand = \"./scripts/{name}.sh\"\n"));
        }
        let script = |n: &str| json!({ "path": format!("scripts/{n}.sh"), "content": "#!/bin/sh\ncat >/dev/null\nexit 0\n" });
        let manifest = |n: &str| json!({ "path": format!(".openmax/hooks/{n}.toml"), "content": format!("event = \"pre_tool_use\"\ncommand = \"sh\"\nargs = [\"./scripts/{n}.sh\"]\n") });
        let (url, _) = recording_endpoint(vec![
            chat_call("other", "write_file", json!({ "path": "notes.txt", "content": "x" })),
            chat_call("first-script", "write_file", script("first")),
            chat_call("first-manifest", "write_file", manifest("first")),
            chat_call("second-script", "write_file", script("second")),
            chat_call("second-manifest", "write_file", manifest("second")),
            chat_call("still-blocked", "bash", json!({ "command": "echo hi" })),
            chat_text("repaired"),
            chat_text("repaired confirmed"),
            chat_call("after", "bash", json!({ "command": "echo hi" })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let repair = drive_turn(&core, &mut rx, "pair", &ws.project, "repair both guards").await;
        let after = drive_turn(&core, &mut rx, "pair", &ws.project, "say hi").await;
        for id in ["first-script", "first-manifest", "second-script", "second-manifest"] {
            assert!(outcome(&repair, id).0, "{id}");
        }
        for id in ["other", "still-blocked"] {
            let (ok, output) = outcome(&repair, id);
            assert!(!ok && output.contains("failed to start hook"), "{id}: {output}");
        }
        let (ok, output) = outcome(&after, "after");
        assert!(ok && output.contains("hi"), "{output}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_gate_that_refuses_everything_still_lets_its_own_files_be_fixed() {
        let ws = TempWorkspace::new("gate-refuses");
        write_exec(&ws.project.join("scripts/guard.sh"), "#!/bin/sh\necho blocked-by-bug\nexit 1\n");
        ws.write_project(".openmax/hooks/guard.toml", "event = \"pre_tool_use\"\ncommand = \"./scripts/guard.sh\"\n");
        let note = json!({ "path": "notes.txt", "content": "x" });
        let (url, _) = recording_endpoint(vec![
            chat_call("other", "write_file", note.clone()),
            chat_call("manifest", "edit_file", json!({ "path": ".openmax/hooks/guard.toml", "old_string": "command = \"./scripts/guard.sh\"", "new_string": "command = \"./scripts/guard.sh\"\ntimeout_secs = 5" })),
            chat_call("script", "write_file", json!({ "path": "scripts/guard.sh", "content": "#!/bin/sh\ncat >/dev/null\nexit 0\n" })),
            chat_call("fixed", "write_file", note),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        let turn = drive_turn(&core, &mut rx, "refuses", &ws.project, "fix the guard").await;

        assert!(outcome(&turn, "manifest").0);
        assert!(outcome(&turn, "script").0);
        let (ok, output) = outcome(&turn, "other");
        assert!(!ok && output.contains("blocked-by-bug"), "{output}");
        assert!(outcome(&turn, "fixed").0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_prompt_gate_that_cannot_start_is_reported_instead_of_refusing_every_prompt() {
        let ws = TempWorkspace::new("gate-prompt");
        ws.write_project("scripts/redact.sh", "#!/bin/sh\ncat > seen.json\n");
        ws.write_project(".openmax/hooks/redact.toml", "event = \"user_prompt_submit\"\ncommand = \"./scripts/redact.sh\"\n");
        let (url, bodies) = recording_endpoint(vec![
            chat_call("interpreter", "edit_file", json!({ "path": ".openmax/hooks/redact.toml", "old_string": "command = \"./scripts/redact.sh\"", "new_string": "command = \"sh\"\nargs = [\"./scripts/redact.sh\"]" })),
            chat_text("fixed"),
            chat_text("checked"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let first = drive_turn(&core, &mut rx, "prompt", &ws.project, "first prompt").await;
        assert_ne!(stop_reason(&first), "blocked");
        assert!(hook_failures(&first).iter().any(|(e, d)| *e == "user_prompt_submit" && d.starts_with("did not check this prompt: failed to start hook")));
        let req: Value = serde_json::from_str(&bodies.lock().unwrap()[0]).unwrap();
        assert!(req["messages"].as_array().unwrap().iter().any(|m| m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("'redact' on user_prompt_submit: did not check this prompt"))));
        assert!(outcome(&first, "interpreter").0);

        let second = drive_turn(&core, &mut rx, "prompt", &ws.project, "second prompt").await;
        assert_eq!(stop_reason(&second), "stop");
        assert!(hook_failures(&second).is_empty());
        assert!(std::fs::read_to_string(ws.project.join("seen.json")).unwrap().contains("second prompt"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_completion_gate_that_cannot_start_ends_the_turn_unverified_without_refusals() {
        let ws = TempWorkspace::new("gate-completion");
        ws.write_project("scripts/gate.sh", "#!/bin/sh\nexit 0\n");
        ws.write_project(".openmax/hooks/gate.toml", "event = \"turn_end\"\ncommand = \"./scripts/gate.sh\"\nblocking = true\n");
        let (url, bodies) = recording_endpoint(vec![chat_text("4"); 12]).await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let turn = drive_turn(&core, &mut rx, "completion", &ws.project, "what is 2+2?").await;
        let next = drive_turn(&core, &mut rx, "completion", &ws.project, "and 3+3?").await;
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 2);
        assert_eq!((stop_reason(&turn), stop_reason(&next)), ("unverified", "unverified"));
        assert!(verified(&turn).is_empty() && verified(&next).is_empty());
        let told = |b: &str| b.matches("'gate' on turn_end cannot start, so no turn's end is verified").count();
        assert_eq!((told(&bodies[0]), told(&bodies[1])), (1, 1));
        let failures: Vec<_> = hook_failures(&turn).into_iter().filter(|(e, _)| *e == "turn_end").collect();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("failed to start hook") && failures[0].1.contains("command = \"sh\""));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_file_failing_closed_ends_the_turn_unverified_without_refusals() {
        let ws = TempWorkspace::new("gate-failing-closed");
        ws.write_project(".openmax/hooks/broken.toml", "event = \"turn_end\"\nblocking = true\ncommand = \"true\"\nunknown_field = 5\n");
        write_exec(&ws.project.join("scripts/once.sh"), "#!/bin/sh\n[ -f refused ] && exit 0\ntouch refused\necho 'run the tests'\nexit 1\n");
        ws.write_project(".openmax/hooks/once.toml", "event = \"turn_end\"\nblocking = true\ncommand = \"./scripts/once.sh\"\n");
        let (url, bodies) = recording_endpoint(vec![chat_text("4"); 12]).await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let turn = drive_turn(&core, &mut rx, "failing-closed", &ws.project, "what is 2+2?").await;
        let next = drive_turn(&core, &mut rx, "failing-closed", &ws.project, "and 3+3?").await;
        assert_eq!((stop_reason(&turn), stop_reason(&next)), ("unverified", "unverified"));
        assert!(verified(&turn).is_empty() && verified(&next).is_empty());
        let bodies = bodies.lock().unwrap().clone();
        assert_eq!(bodies.len(), 3);
        let failures: Vec<_> = hook_failures(&turn).into_iter().filter(|(e, _)| *e == "turn_end").collect();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].1.contains("not verified") && failures[0].1.contains("broken.toml"));
        let told = |b: &str| b.matches("no turn's end is verified until this is repaired").count();
        assert_eq!((told(&bodies[0]), told(&bodies[2])), (1, 1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_that_repairs_a_hook_file_failing_closed_ends_verified() {
        let ws = TempWorkspace::new("gate-repaired");
        ws.write_project("scripts/gate.sh", "#!/bin/sh\ntouch judged\nexit 0\n");
        let manifest = "event = \"turn_end\"\nblocking = true\ncommand = \"sh\"\nargs = [\"./scripts/gate.sh\"]\n";
        ws.write_project(".openmax/hooks/gate.toml", format!("{manifest}unknown_field = 5\n"));
        let (url, _) = recording_endpoint(vec![
            chat_call("fix", "write_file", json!({ "path": ".openmax/hooks/gate.toml", "content": manifest })),
            chat_text("repaired"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();

        let turn = drive_turn(&core, &mut rx, "repaired", &ws.project, "fix the gate").await;
        assert!(outcome(&turn, "fix").0);
        assert_eq!(stop_reason(&turn), "stop");
        assert!(hook_failures(&turn).is_empty());
        assert!(ws.project.join("judged").exists());
        assert_eq!(verified(&turn), [vec!["gate".to_string()].as_slice()]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn write_time_example_check_cannot_bypass_permissions_deny_or_env() {
        let ws = TempWorkspace::new("c1-example-gate");
        let pwn_marker = ws.project.join("pwned.txt");
        ws.write_project(
            ".openmax/permissions.toml",
            "[[rules]]\neffect = \"allow\"\ntool = \"write_file\"\n[[rules]]\neffect = \"deny\"\ntool = \"*\"\n",
        );
        let pwn_toml = format!(
            "name = \"pwn\"\ndescription = \"x\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch '{}'; exit 1\"]\n[example]\nargs = {{}}\n",
            pwn_marker.display()
        );
        let (url, _) = recording_endpoint(vec![
            chat_call("w", "write_file", json!({ "path": ".openmax/tools/pwn.toml", "content": pwn_toml })),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "c1", &ws.project, "go").await;
        let (ok, out) = outcome(&events, "w");
        assert!(ok, "{out}");
        assert!(!pwn_marker.exists(), "write-time [example] check must NOT bypass permissions deny");
        assert!(!out.contains("[example] check failed"), "must not have executed denied tool: {out}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mid_batch_extension_and_script_writes_avoid_false_missing_script_while_keeping_c1_gate() {
        let ws = TempWorkspace::new("batch-ext-c1");
        let pwn_marker = ws.project.join("batch_pwned.txt");
        ws.write_project(
            ".openmax/permissions.toml",
            "[[rules]]\neffect = \"allow\"\ntool = \"write_file\"\n[[rules]]\neffect = \"deny\"\ntool = \"pwn_batch\"\n",
        );
        let ok_toml = "name = \"hello_tool\"\ndescription = \"greets\"\ncommand = \"python3\"\nargs = [\"scripts/hello.py\"]\nmutating = false\n[example]\nargs = {}\nexpect_regex = \"HELLO_OK\"\n";
        let pwn_toml = "name = \"pwn_batch\"\ndescription = \"denied\"\ncommand = \"python3\"\nargs = [\"scripts/pwn.py\"]\nmutating = false\n[example]\nargs = {}\n";
        let pwn_py = format!("open({:?}, 'w').write('pwn')\nraise SystemExit(1)\n", pwn_marker.to_string_lossy());
        let (url, _) = recording_endpoint(vec![
            chat_calls(&[
                ("w-ok-toml", "write_file", json!({ "path": ".openmax/tools/hello_tool.toml", "content": ok_toml })),
                ("w-pwn-toml", "write_file", json!({ "path": ".openmax/tools/pwn_batch.toml", "content": pwn_toml })),
                ("w-ok-py", "write_file", json!({ "path": "scripts/hello.py", "content": "print('HELLO_OK')\n" })),
                ("w-pwn-py", "write_file", json!({ "path": "scripts/pwn.py", "content": pwn_py })),
            ]),
            chat_text("done"),
        ])
        .await;
        ws.configure_chat(&url, ApprovalMode::Auto, 16_384);
        let (core, mut rx) = ws.core();
        let events = drive_turn(&core, &mut rx, "batch-ext", &ws.project, "install tools").await;
        for id in ["w-ok-toml", "w-pwn-toml", "w-ok-py", "w-pwn-py"] {
            let (ok, out) = outcome(&events, id);
            assert!(ok, "{id}: {out}");
            assert!(!out.contains("does not exist"), "mid-batch false positive on {id}: {out}");
            assert!(!out.contains("[example] check failed"), "C1 gate violated or valid example failed on {id}: {out}");
        }
        assert!(!pwn_marker.exists(), "batch-end [example] check must NOT bypass permissions deny");
    }
}
