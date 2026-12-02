//! End-to-end tests of the built binary: trust gating, --check exit codes,
//! the --stdio handshake, and a full print-mode turn against a stub
//! OpenAI-compatible server. These are the contracts scripts and frontends
//! build on, exercised exactly as a user's shell would.
#![allow(clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use open_max_core::config::ApprovalMode;

fn openmax_bin() -> &'static str {
    env!("CARGO_BIN_EXE_openmax")
}

/// Bound a regression's child lifetime even if a broken admission path hangs.
fn finish_with_deadline(mut child: std::process::Child) -> std::process::Output {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if child.try_wait().unwrap().is_some() { return child.wait_with_output().unwrap(); }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("child did not finish: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn state_dir_uses_the_account_home_without_home_in_the_environment() {
    use std::os::unix::ffi::OsStrExt;

    let (project, _) = fresh_dirs("account-home");
    // Bash expands ~ from the user database when HOME is unset. Use the
    // read-only ledger command so the test never writes to that home.
    let home = Command::new("/bin/bash").env_clear().args(["-c", "printf '%s' ~"]).output().unwrap();
    assert!(home.status.success());
    let home = Path::new(std::ffi::OsStr::from_bytes(&home.stdout));
    assert!(home.is_absolute(), "the test account needs a home directory");
    let expected = open_max_core::ledger::project_dir(&home.join(".openmax"), &project);
    let output = Command::new(openmax_bin()).current_dir(&project).env_clear().arg("--ledger").output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.trim_end().ends_with(&expected.to_string_lossy()[..]), "{stdout}");
    assert!(project.read_dir().unwrap().next().is_none());
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn empty_home_refuses_stdio_before_touching_state() {
    let (project, _) = fresh_dirs("empty-home");
    let output = Command::new(openmax_bin()).current_dir(&project).env_clear().env("HOME", "")
        .arg("--stdio").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stderr, b"openmax: no home directory found; set HOME to your home directory\n");
    assert!(output.stdout.is_empty());
    assert!(project.read_dir().unwrap().next().is_none());
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
}

#[test]
fn an_idle_stdio_owner_excludes_continuation_until_process_exit() {
    let (project, home) = fresh_dirs("session-owner");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    write_settings(&home, &format!("http://{}/v1", server.local_addr().unwrap()));
    let mut owner = cmd(&project, &home).args(["--trust-project", "--stdio"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let stdout = owner.stdout.take().unwrap();
    let (hello_tx, hello_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let _ = hello_tx.send(line);
    });
    let hello = match hello_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(line) => line,
        Err(e) => { let _ = owner.kill(); let _ = owner.wait(); panic!("missing handshake: {e}"); }
    };
    reader.join().unwrap();
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    let id = hello["session_id"].as_str().unwrap();
    let transcript = home.join(".openmax/sessions").join(format!("{id}.messages.json"));
    let competitors = [vec!["--continue", "-p", "must not run"], vec!["--continue", "--stdio"]];
    for args in competitors {
        let output = finish_with_deadline(cmd(&project, &home).args(args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("already open in another process"));
        assert!(!transcript.exists());
    }
    assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "a refused attachment cannot contact the model");
    let independent = finish_with_deadline(cmd(&project, &home).arg("--stdio")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    assert!(independent.status.success(), "a separate session remains usable");
    // An abrupt exit must release the OS lock without a cleanup command.
    owner.kill().unwrap();
    owner.wait().unwrap();
    let resumed = finish_with_deadline(cmd(&project, &home).args(["--continue", "--stdio"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    assert!(resumed.status.success(), "{}", String::from_utf8_lossy(&resumed.stderr));
    let resumed: serde_json::Value = serde_json::from_slice(resumed.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(resumed["session_id"], id);
    assert_eq!(resumed["continued"], true);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn damaged_continuation_preserves_bytes_before_hooks_or_provider_requests() {
    let (project, home) = fresh_dirs("damaged-continuation");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    write_settings_with_mode(&home, &format!("http://{}/v1", server.local_addr().unwrap()), "auto");
    let data = home.join(".openmax");
    let canonical = std::fs::canonicalize(&project).unwrap();
    let (core, _) = open_max_core::state::Core::new(data.clone()).unwrap();
    let id = open_max_core::sessions::create(&core, canonical.display().to_string()).unwrap().id;
    drop(core);
    let transcript = data.join("sessions").join(format!("{id}.messages.json"));
    let bytes = b"{\"role\":\"user\",\"content\":\"preserve\"}\n{damaged record}\n";
    std::fs::write(&transcript, bytes).unwrap();
    std::fs::create_dir_all(project.join(".openmax/hooks")).unwrap();
    std::fs::write(project.join(".openmax/hooks/submit.toml"),
        "event = \"user_prompt_submit\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch should-not-run\"]\n").unwrap();
    for args in [vec!["--trust-project", "--continue", "-p", "hello"], vec!["--trust-project", "--continue", "--stdio"]] {
        let output = finish_with_deadline(cmd(&project, &home).args(args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("line 2") && error.contains("preserved"), "{error}");
        assert_eq!(std::fs::read(&transcript).unwrap(), bytes);
        assert!(!project.join("should-not-run").exists());
    }
    assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A session is recorded under its project's resolved path. When that
/// directory moves and a symlink to another project takes its place, the
/// path leads to the other project, which inherits none of the history
/// recorded there: run from it, `--recall` finds nothing and `--continue`
/// has no session to resume.
#[cfg(unix)]
#[test]
fn a_symlink_that_takes_a_projects_place_does_not_carry_its_history() {
    let (project, home) = fresh_dirs("retargeted-project");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    write_settings(&home, &format!("http://{}/v1", server.local_addr().unwrap()));
    let earlier = project.parent().unwrap().join("earlier");
    std::fs::create_dir(&earlier).unwrap();
    let recorded = std::fs::canonicalize(&earlier).unwrap();
    let (core, _) = open_max_core::state::Core::new(home.join(".openmax")).unwrap();
    let id = open_max_core::sessions::create(&core, recorded.display().to_string()).unwrap().id;
    let messages = [
        open_max_core::types::ChatMessage::system("rules"),
        open_max_core::types::ChatMessage::user("the quokkaberry rollout plan"),
    ];
    assert!(open_max_core::sessions::save_messages(&core, &id, &messages, &mut 0, false));
    drop(core);
    std::fs::rename(&recorded, project.parent().unwrap().join("moved")).unwrap();
    std::os::unix::fs::symlink(&project, &recorded).unwrap();

    let recalled = cmd(&project, &home).args(["--recall", "quokkaberry", "--json"]).output().unwrap();
    assert!(recalled.status.success(), "{}", String::from_utf8_lossy(&recalled.stderr));
    let report: serde_json::Value = serde_json::from_slice(&recalled.stdout).unwrap();
    assert_eq!(report["sessions_scanned"], 0, "{report}");
    assert!(report["hits"].as_array().unwrap().is_empty(), "{report}");

    let resumed = finish_with_deadline(cmd(&project, &home).args(["--trust-project", "--continue", "--stdio"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert_eq!(resumed.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("no prior session in this directory"), "{stderr}");
    assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A damaged session index is history openmax cannot read, not an empty past:
/// `--continue` names the file instead of reporting that no prior session
/// exists, a new session is refused the same way, and `--check` lists it as
/// an error with the repair. Each refusal points at `--check` rather than
/// leaving the user with a bare path to move while another openmax may still
/// be saving to it. The damaged bytes stay as they were and no request
/// reaches the model.
#[test]
fn a_damaged_session_index_is_named_by_continue_and_check() {
    let (project, home) = fresh_dirs("damaged-index");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    write_settings(&home, &format!("http://{}/v1", server.local_addr().unwrap()));
    let index = home.join(".openmax/sessions/index.json");
    std::fs::create_dir_all(index.parent().unwrap()).unwrap();
    std::fs::write(&index, "[{").unwrap();
    let path = index.display().to_string();
    for args in [
        vec!["--trust-project", "--continue", "-p", "hello"],
        vec!["--trust-project", "--continue", "--stdio"],
        vec!["--trust-project", "-p", "hello"],
        vec!["--trust-project", "--stdio"],
    ] {
        let output = finish_with_deadline(cmd(&project, &home).args(&args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(&path), "{args:?} must name the damaged index: {error}");
        assert!(error.contains("run openmax --check for the repair"), "{args:?} must point at the repair: {error}");
        assert_eq!(output.status.code(), Some(1), "{args:?}: {error}");
        assert!(output.stdout.is_empty(), "{args:?} must fail before any output");
        assert_eq!(std::fs::read(&index).unwrap(), b"[{");
    }
    let check = cmd(&project, &home).arg("--check").output().unwrap();
    let report = String::from_utf8_lossy(&check.stdout);
    let row = report.lines().find(|line| line.contains(&path))
        .unwrap_or_else(|| panic!("--check must list the damaged index: {report}"));
    assert!(row.starts_with("err") && row.contains("mv "), "{row}");
    assert_eq!(check.status.code(), Some(1), "{report}");
    assert_eq!(std::fs::read(&index).unwrap(), b"[{");
    assert_eq!(server.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// `openmax --replay <file> --json` prints a session log's lines after its
/// format line as they were recorded, a final line that lost only its
/// newline with one, and passes over a final line a crash cut off. A file it
/// cannot replay exits 1, naming the file and why on stderr: a session's
/// transcript is not an event log, a log in another format names both, and
/// a damaged log stops at its damaged line, after printing the lines before
/// it. No run opens a data dir.
#[test]
fn a_replay_prints_what_a_log_recorded_and_refuses_what_it_cannot_read() {
    let (project, home) = fresh_dirs("replay");
    let header = "{\"format\":\"openmax-events/1\"}\n";
    let token = "{\"session_id\":\"s\",\"type\":\"token\",\"text\":\"a\"}\n";
    let done = "{\"session_id\":\"s\",\"type\":\"done\",\"stop_reason\":\"stop\"}\n";
    let cases = [
        ("whole", format!("{header}{token}{done}"), format!("{token}{done}"), None),
        ("unterminated", format!("{header}{token}{}", done.trim_end()), format!("{token}{done}"), None),
        ("torn", format!("{header}{token}{{\"session_id\":\"s\",\"ty"), token.to_string(), None),
        ("s.messages.json", "{\"role\":\"user\",\"content\":\"hi\"}\n".to_string(), String::new(), Some("is not an openmax event log")),
        ("empty", String::new(), String::new(), Some("is not an openmax event log")),
        ("other-format", format!("{{\"format\":\"other/1\"}}\n{token}"), String::new(), Some("is not an openmax event log")),
        (
            "newer",
            format!("{{\"format\":\"openmax-events/2\"}}\n{token}"),
            String::new(),
            Some("is an event log in openmax-events/2; this build replays openmax-events/1"),
        ),
        ("not-json", format!("{header}{token}not json\n{done}"), token.to_string(), Some("is damaged at line 3")),
        ("not-an-object", format!("{header}{token}[1]\n{done}"), token.to_string(), Some("is damaged at line 3")),
        ("cut-mid-file", format!("{header}{token}{{\"session_id\":\n{done}"), token.to_string(), Some("is damaged at line 3")),
    ];
    for (name, bytes, printed, refusal) in cases {
        let file = project.join(name);
        std::fs::write(&file, bytes).unwrap();
        let out = cmd(&project, &home).arg("--replay").arg(&file).arg("--json").output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(String::from_utf8_lossy(&out.stdout), printed, "{name}: {stderr}");
        match refusal {
            None => assert_eq!((out.status.code(), stderr.as_ref()), (Some(0), ""), "{name}"),
            Some(reason) => {
                assert_eq!(out.status.code(), Some(1), "{name}: {stderr}");
                assert_eq!(stderr, format!("openmax: {} {reason}\n", file.display()), "{name}");
            }
        }
    }
    let missing = cmd(&project, &home).args(["--replay", "missing", "--json"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert_eq!(missing.status.code(), Some(1), "{stderr}");
    assert!(stderr.starts_with("openmax: cannot read missing: "), "{stderr}");
    assert!(!home.join(".openmax").exists(), "a replay opens no data dir");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A fresh project dir plus a fresh HOME, so trust and settings never leak
/// between tests or into the developer's real ~/.openmax.
fn fresh_dirs(tag: &str) -> (PathBuf, PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("openmax-e2e-{tag}-{}-{nonce}", std::process::id()));
    let project = base.join("project");
    let home = base.join("home");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    (project, home)
}

fn write_settings(home: &Path, base_url: &str) {
    write_settings_with_mode(home, base_url, "ask");
}

/// `auto` is what an unattended run uses: mutating tools execute without a
/// human. Tests that must prove a call was refused for its own reason (not
/// because the approval gate declined it) run in that mode.
fn write_settings_with_mode(home: &Path, base_url: &str, approval_mode: &str) {
    let dir = home.join(".openmax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        format!(
            r#"{{"base_url":"{base_url}","model":"stub-model","approval_mode":"{approval_mode}","context_tokens":16384}}"#
        ),
    )
    .unwrap();
}

/// Trust `project` as a human who answers `a` at the trust prompt does. For
/// tests of the ask gates: `--trust-project` records auto, which skips them.
fn trust_in_ask(project: &Path, home: &Path) {
    let grant = open_max_core::trust::grant_trust(&home.join(".openmax"), project, ApprovalMode::Ask);
    assert_eq!(grant.unwrap().1, Some(ApprovalMode::Ask));
}

/// Approval records in this home's ledger logs, read from disk.
fn approval_records(home: &Path) -> usize {
    let Ok(dirs) = std::fs::read_dir(home.join(".openmax").join("ledger")) else {
        return 0;
    };
    dirs.flatten()
        .filter_map(|dir| std::fs::read_to_string(dir.path().join("log.jsonl")).ok())
        .map(|log| log.lines().filter(|line| line.contains("\"kind\":\"approval\"")).count())
        .sum()
}

fn cmd(project: &Path, home: &Path) -> Command {
    let mut c = Command::new(openmax_bin());
    c.current_dir(project);
    c.env("HOME", home);
    c.env_remove("OPENMAX_API_KEY");
    // A developer may run cargo test from inside a session;
    // the harness marks such children and trust would refuse (#83).
    c.env_remove("OPENMAX_SESSION");
    // Tests are human-run automation with no terminal: attest it, so
    // --approve / --trust-project (which now require a tty otherwise) run.
    c.env("OPENMAX_HUMAN_ATTEST", "1");
    c
}

#[test]
fn chatgpt_setup_is_separate_from_projects_and_session_authority() {
    let (project, home) = fresh_dirs("chatgpt-setup");
    // Even malformed project hooks are not loaded by account status.
    std::fs::create_dir_all(project.join(".openmax/hooks")).unwrap();
    std::fs::write(project.join(".openmax/hooks/invalid.toml"), "invalid [").unwrap();
    let output = cmd(&project, &home).args(["--chatgpt", "status"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("No ChatGPT accounts"));
    let output = cmd(&project, &home).args(["--chatgpt", "status", "--account", "work"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let output = cmd(&project, &home).args(["--chatgpt", "models", "--account", "work"]).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("account 'work' is signed out"), "{}", String::from_utf8_lossy(&output.stderr));
    for args in [vec!["--chatgpt","status","--trust-project"],vec!["--chatgpt","status","-p","hello"],
        vec!["--chatgpt","status","--provider","local"],vec!["--account","main"],vec!["--chatgpt","unknown"]] {
        let output = cmd(&project, &home).args(args).output().unwrap();
        assert_eq!(output.status.code(),Some(2),"{}",String::from_utf8_lossy(&output.stderr));
    }
    for action in ["login","logout"] {
        let output = cmd(&project, &home).env("OPENMAX_SESSION","fixture").args(["--chatgpt",action]).output().unwrap();
        assert_eq!(output.status.code(),Some(3));
        assert!(String::from_utf8_lossy(&output.stderr).contains("human action"));
        let output = cmd(&project, &home).env_remove("OPENMAX_HUMAN_ATTEST").stdin(Stdio::null()).args(["--chatgpt",action]).output().unwrap();
        assert_eq!(output.status.code(),Some(3));
    }
    assert!(!home.join(".openmax").exists(),"refused setup created runtime state");
    let dir = home.join(".openmax");
    std::fs::create_dir_all(&dir).unwrap();
    let credentials = dir.join("chatgpt.json");
    std::fs::write(&credentials, r#"{"host":"fixture","accounts":{"work":{"client_id":"fixture","subject":"fixture","email":""}}}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let output = cmd(&project, &home).args(["--chatgpt", "logout", "--account", "work"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("account 'work' signed out"));
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn provider_setup_commands_refuse_session_authority_before_loading_a_project() {
    let (project, home) = fresh_dirs("provider-setup-authority");
    std::fs::create_dir_all(project.join(".openmax/hooks")).unwrap();
    std::fs::write(project.join(".openmax/hooks/invalid.toml"), "invalid [").unwrap();
    for flag in ["--login", "--logout"] {
        for args in [vec![flag], vec![flag, "fixture"]] {
            let output = cmd(&project, &home).env("OPENMAX_SESSION", "fixture").args(&args).output().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert!(String::from_utf8_lossy(&output.stderr).contains("human action"));
            let output = cmd(&project, &home).env_remove("OPENMAX_HUMAN_ATTEST")
                .stdin(Stdio::null()).args(&args).output().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert!(String::from_utf8_lossy(&output.stderr).contains("no terminal"));
        }
        for other in ["--check", "--stdio", "--trust-project", "--json", "--account"] {
            let mut args = vec![flag, other];
            if other == "--account" { args.push("main"); }
            let output = cmd(&project, &home).args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(2));
        }
    }
    // A terminal on stdin does not make a redirected secret prompt interactive.
    let (_controller, terminal) = pseudo_terminal();
    let output = finish_with_deadline(cmd(&project, &home)
        .env_remove("OPENMAX_HUMAN_ATTEST")
        .stdin(terminal).stdout(Stdio::piped()).stderr(Stdio::piped())
        .args(["--login", "fixture"]).spawn().unwrap());
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("docs/unattended.md: Set up state and the model."));
    let output = cmd(&project, &home).args(["--login", "--logout"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!home.join(".openmax").exists());
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn provider_setup_without_a_terminal_points_to_unattended_setup_even_when_attested() {
    let (project, home) = fresh_dirs("login-needs-terminal");
    for flag in ["--login", "--logout"] {
        for attest in ["0", "1"] {
            let output = cmd(&project, &home).env("OPENMAX_HUMAN_ATTEST", attest)
                .stdin(Stdio::null()).arg(flag).output().unwrap();
            assert_eq!(output.status.code(), Some(3));
            assert_eq!(String::from_utf8_lossy(&output.stderr), format!(
                "openmax: no terminal for provider setup. Run `openmax {flag}` in a terminal.\nFor unattended setup with files or flags, see docs/unattended.md: Set up state and the model.\n"));
        }
    }
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
}

/// The authority-granting commands refuse a caller with no terminal and no
/// attestation, even with the session marker absent: `env -u
/// OPENMAX_SESSION openmax --approve` from an agent's bash (piped stdio, no
/// tty) is exactly this shape, and it is the first thing an agent reaches
/// for when the in-session refusal blocks it.
#[test]
fn approve_and_trust_refuse_without_a_terminal_or_attestation() {
    let (project, home) = fresh_dirs("noterminal");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(project.join("gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(project.join("gate.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"./gate.sh\"\n",
    )
    .unwrap();
    let bare = |args: &[&str]| {
        let mut c = cmd(&project, &home);
        c.env_remove("OPENMAX_HUMAN_ATTEST");
        c.stdin(std::process::Stdio::null());
        c.args(args).output().unwrap()
    };
    let out = bare(&["--approve", ".openmax/hooks/gate.toml"]);
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no terminal"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The printed repair is pasted into a shell, so a path with a space must
    // come back quoted, not split into two arguments.
    let out = bare(&["--approve", ".openmax/hooks/my gate.toml"]);
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`openmax --approve '.openmax/hooks/my gate.toml'`"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = bare(&["--trust-project", "-p", "hi"]);
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    // The attestation (what cmd() sets) is what lets test automation through.
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

/// What a user's shell, a CI job, or a frontend actually runs: none of the
/// attestation `cmd` adds for test convenience.
fn plain_cmd(project: &Path, home: &Path) -> Command {
    let mut c = cmd(project, home);
    c.env_remove("OPENMAX_HUMAN_ATTEST");
    c
}

/// A pseudo-terminal: the controller end the test keeps, and the terminal end
/// a child gets as stdin, which is what an interactive shell hands openmax.
/// The controller must outlive the child.
fn pseudo_terminal() -> (std::fs::File, std::fs::File) {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    // SAFETY: posix_openpt returns a new descriptor that the File then owns,
    // and ptsname's static buffer is copied out before any other pty call.
    let (controller, path) = unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt: {}", std::io::Error::last_os_error());
        let controller = std::fs::File::from_raw_fd(fd);
        assert_eq!(libc::grantpt(fd), 0, "grantpt: {}", std::io::Error::last_os_error());
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt: {}", std::io::Error::last_os_error());
        let name = libc::ptsname(fd);
        assert!(!name.is_null(), "ptsname: {}", std::io::Error::last_os_error());
        let path = std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(name).to_bytes());
        (controller, path.to_owned())
    };
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap();
    (controller, terminal)
}

/// Run `openmax <args>` with a terminal on stdin and stderr, as a person at
/// a shell does, answering each prompt: for each `(shown, typed)`, wait
/// until the output after the last answer shows `shown`, then type `typed`
/// (Enter is `\r`, Esc `\x1b`). Returns the exit code and all it printed.
fn at_a_terminal(project: &Path, home: &Path, args: &[&str], answers: &[(&str, &str)]) -> (Option<i32>, String) {
    let (mut controller, terminal) = pseudo_terminal();
    let mut reader = controller.try_clone().unwrap();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = shown.clone();
    let reader = std::thread::spawn(move || {
        let mut bytes = [0u8; 4096];
        while let Ok(n @ 1..) = reader.read(&mut bytes) {
            sink.lock().unwrap().extend_from_slice(&bytes[..n]);
        }
    });
    let mut child = cmd(project, home)
        .args(args)
        .stdin(terminal.try_clone().unwrap())
        .stderr(terminal)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // What a person reads: control sequences (CSI, a final byte in @ to ~) dropped.
    let text = || {
        let raw = String::from_utf8_lossy(&shown.lock().unwrap()).replace("\r\n", "\n");
        let mut plain = String::new();
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.next() == Some('[') {
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            } else if c != '\x1b' {
                plain.push(c);
            }
        }
        plain
    };
    let mut from = 0;
    for (prompt, typed) in answers {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(at) = text().get(from..).and_then(|rest| rest.find(prompt)) {
                from += at + prompt.len();
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                reader.join().unwrap();
                panic!("no {prompt:?} after answer {from}: {}", text());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        controller.write_all(typed.as_bytes()).unwrap();
    }
    let status = finish_with_deadline(child).status.code();
    reader.join().unwrap();
    (status, text())
}

/// A model catalog endpoint's reply, one model with `extra` fields.
fn catalog_reply(extra: &str) -> String {
    let body = format!(r#"{{"data":[{{"id":"fixture-model"{extra}}}]}}"#);
    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

/// The README's first run: `openmax --login`, then `openmax`. A login from
/// the shell while settings select no endpoint makes the connection it saved
/// the default, as `/model` would, so the next run uses it with nothing else
/// to type. With an endpoint selected, a second login leaves it selected and
/// says how to choose the new connection.
#[test]
fn a_login_from_the_shell_selects_what_it_connected_when_nothing_is_selected() {
    let (project, home) = fresh_dirs("login-selects");
    let hello = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{HELLO_SSE}",
        HELLO_SSE.len()
    );
    let catalog = catalog_reply(r#","context_window":32768"#);
    let (base_url, bodies, _server) = spawn_http_script(vec![catalog.clone(), hello, catalog]);
    let login = |name: &str| {
        at_a_terminal(&project, &home, &["--login", "custom"], &[
            ("Connection name", &format!("{name}\r")),
            ("API base URL", &format!("{base_url}\r")),
            ("API key", "fixture-key\r"),
            ("Choose a model", "\r"),
        ])
    };
    let (status, shown) = login("fixture");
    assert_eq!(status, Some(0), "{shown}");
    assert!(shown.contains("fixture-model from fixture is now the default model; change it with /model.\n"), "{shown}");
    let run = cmd(&project, &home).args(["--trust-project", "-p", "say hi"]).output().unwrap();
    assert_eq!(run.status.code(), Some(0), "{}", String::from_utf8_lossy(&run.stderr));
    assert!(String::from_utf8_lossy(&run.stdout).contains("stub says hi"));
    assert!(bodies.lock().unwrap()[1].contains(r#""model":"fixture-model""#));

    let settings = std::fs::read_to_string(home.join(".openmax/settings.json")).unwrap();
    let (status, shown) = login("second");
    assert_eq!(status, Some(0), "{shown}");
    assert!(shown.contains("Choose it with /model, or run openmax --provider 'second' --model 'fixture-model'"), "{shown}");
    assert!(!shown.contains("is now the default"), "{shown}");
    assert_eq!(std::fs::read_to_string(home.join(".openmax/settings.json")).unwrap(), settings, "a default already chosen stays");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The login wizard asks again after an answer it cannot take, and Esc still
/// cancels with nothing saved. A server elsewhere is billed and needs a key;
/// one on this machine is not said to bill and may take none, which saves
/// none. A context window takes the usual k suffix.
#[test]
fn login_asks_again_and_connects_a_server_on_this_machine_without_a_key() {
    let (project, home) = fresh_dirs("login-asks-again");
    let (status, shown) = at_a_terminal(&project, &home, &["--login", "custom"], &[
        ("Connection name", "bad name\r"),
        ("a connection name is 1 to 64 letters, digits, hyphens or underscores\nConnection name", "remote\r"),
        ("API base URL", "https://example.invalid/v1\r"),
        ("Connecting remote to https://example.invalid/v1. API usage is billed by this provider.\nAPI key", "\r"),
        ("enter a valid API key; only a server on this machine may take none\nAPI key", "\x1b"),
    ]);
    assert_eq!(status, Some(1), "{shown}");
    assert!(shown.ends_with("openmax: Cancelled\n"), "{shown}");
    assert!(!home.join(".openmax/providers.json").exists(), "{shown}");

    let (base_url, _, _server) = spawn_http_script(vec![catalog_reply("")]);
    let (status, shown) = at_a_terminal(&project, &home, &["--login", "custom"], &[
        ("Connection name", "local\r"),
        ("API base URL", "http://127.0.0.1:9/v1?bad\r"),
        ("plain HTTP is allowed only on loopback\nAPI base URL", &format!("{base_url}\r")),
        (&format!("Connecting local to {base_url}.\nAPI key"), "\r"),
        ("Choose a model", "\r"),
        ("Context window in tokens", "12x\r"),
        ("a context window is a positive number of tokens, such as 128000 or 128k\nContext window", "128k\r"),
    ]);
    assert_eq!(status, Some(0), "{shown}");
    assert!(shown.contains("Saved connection local without an API key."), "{shown}");
    assert!(!shown.contains("Credentials are stored locally"), "{shown}");
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".openmax/providers.json")).unwrap()).unwrap();
    let local = &saved["providers"]["local"];
    assert_eq!(local["api_key"], serde_json::Value::Null, "{saved}");
    assert_eq!(local["models"], serde_json::json!([{"id": "fixture-model", "context_tokens": 128000}]), "{saved}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn login_retries_a_server_rejected_key_without_losing_the_connection() {
    let (project, home) = fresh_dirs("login-rejected-key");
    let rejected = |status| format!("HTTP/1.1 {status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let (base_url, _, server) = spawn_http_script(vec![
        rejected(401),
        rejected(403),
        catalog_reply(r#","context_window":32768"#),
    ]);
    let (status, shown) = at_a_terminal(&project, &home, &["--login", "custom"], &[
        ("Connection name", "retry-fixture\r"),
        ("API base URL", &format!("{base_url}\r")),
        ("API key", "first-bad-key\r"),
        ("The provider rejected access (HTTP 401). Enter the API key again, or press Esc to cancel.\nAPI key", "second-bad-key\r"),
        ("The provider rejected access (HTTP 403). Enter the API key again, or press Esc to cancel.\nAPI key", "accepted-key\r"),
        ("Choose a model", "\r"),
    ]);
    assert_eq!(status, Some(0), "{shown}");
    assert_eq!(shown.matches("Connection name").count(), 1, "{shown}");
    assert_eq!(shown.matches("API base URL").count(), 1, "{shown}");
    for key in ["first-bad-key", "second-bad-key", "accepted-key"] {
        assert!(!shown.contains(key), "{shown}");
    }
    let saved = open_max_core::providers::read_catalog(&home.join(".openmax")).unwrap();
    assert_eq!(saved["retry-fixture"]["api_key"], "accepted-key");
    assert_eq!(saved["retry-fixture"]["base_url"], base_url);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn shell_login_selects_a_default_without_reading_project_trust() {
    let (project, home) = fresh_dirs("login-independent-of-trust");
    let data = home.join(".openmax");
    std::fs::create_dir_all(&data).unwrap();
    let trust = data.join("trust.json");
    std::fs::write(&trust, "not valid JSON").unwrap();
    let (base_url, _, server) = spawn_http_script(vec![catalog_reply(r#","context_window":32768"#)]);
    let (status, shown) = at_a_terminal(&project, &home, &["--login", "custom"], &[
        ("Connection name", "local\r"),
        ("API base URL", &format!("{base_url}\r")),
        ("API key", "\r"),
        ("Choose a model", "\r"),
    ]);
    assert_eq!(status, Some(0), "{shown}");
    let settings = open_max_core::config::load(&data).unwrap();
    assert_eq!(settings.provider.as_deref(), Some("local"));
    assert_eq!(settings.model, "fixture-model");
    assert_eq!(std::fs::read_to_string(trust).unwrap(), "not valid JSON");
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn shell_logout_warns_for_configured_credentials_only() {
    let (project, home) = fresh_dirs("logout-credential-warning");
    let data = home.join(".openmax");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("providers.json"), r#"{"providers":{
        "env-list":{"base_url":"https://example.invalid/v1","api_key_env":["FIXTURE_KEY"]},
        "header":{"base_url":"https://example.invalid/v1","headers":{"Authorization":"$FIXTURE_KEY"}},
        "local":{"base_url":"http://127.0.0.1:9/v1","api_key_env":[]}
    }}"#).unwrap();
    for (name, warned) in [("env-list", true), ("header", true), ("local", false)] {
        let (status, shown) = at_a_terminal(&project, &home, &["--logout", name], &[
            ("Enter confirms; Esc cancels", "\x1b[B\r"),
        ]);
        assert_eq!(status, Some(0), "{shown}");
        assert!(shown.contains(&format!("Disconnected {name} locally.")), "{shown}");
        assert_eq!(shown.contains("The credentials remain valid at the provider; revoke them there if needed."), warned, "{shown}");
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Every line of a ```sh block that runs `--trust-project`.
fn documented_trust_commands(markdown: &str) -> Vec<String> {
    let mut shell_block = None;
    let mut lines = Vec::new();
    for line in markdown.lines().map(str::trim) {
        if let Some(lang) = line.strip_prefix("```") {
            shell_block = match shell_block {
                Some(_) => None,
                None => Some(matches!(lang, "sh" | "bash")),
            };
        } else if shell_block == Some(true) && line.contains("--trust-project") {
            lines.push(line.to_string());
        }
    }
    lines
}

/// The words and trailing comment of one documented shell line, split the
/// way sh splits the forms the docs use: bare words, single- and
/// double-quoted strings (neither expands anything the docs write in them),
/// and a `# comment`.
fn shell_words(line: &str) -> (Vec<String>, String) {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None::<char>);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('"' | '\'', None) => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (c, Some(open)) if c == open => quote = None,
            ('#', None) if word.is_none() => return (words, chars.as_str().trim().to_string()),
            (c, None) if c.is_whitespace() => words.extend(word.take()),
            (c, _) => word.get_or_insert_with(String::new).push(c),
        }
    }
    assert!(quote.is_none(), "unterminated quote in a documented command: {line}");
    words.extend(word);
    (words, String::new())
}

/// Read the stdio handshake, then quit through `input`. The child's stdout
/// closing first (a refusal) is reported with its exit and stderr, and a
/// child that stays alive without a handshake is killed at a deadline rather
/// than hanging the test.
fn stdio_handshake(
    mut child: std::process::Child,
    input: &mut dyn Write,
) -> Result<std::process::Output, String> {
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut hello = String::new();
        stdout.read_line(&mut hello).unwrap();
        let _ = tx.send((hello, stdout));
    });
    // The reader comes back with the line and is held until the child exits,
    // so nothing it writes after the handshake meets a closed pipe.
    let (hello, _stdout) = match rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(read) => read,
        Err(e) => {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            return Err(format!(
                "no stdio handshake ({e}): {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    };
    if !hello.contains("\"hello\"") {
        let out = finish_with_deadline(child);
        return Err(format!(
            "no stdio handshake (exit {:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    input.write_all(b"{\"cmd\":\"quit\"}\n").unwrap();
    Ok(finish_with_deadline(child))
}

/// Run one documented trust command exactly as written, in a fresh project,
/// in the context the docs give it: a line commented `from a terminal` gets a
/// terminal on stdin, any other line gets the pipe a frontend or a CI job
/// hands it and, as in CI, no controlling terminal. No variable is set that
/// the line does not set itself, except the variable an `--api-key '$NAME'`
/// reads, which the docs tell the user to export first. Success is the
/// documented result: the run
/// itself works, the project is trusted in auto although settings.json says
/// ask, and a frontend's plain `openmax --stdio` then starts with no flag.
/// A line that carries `--base-url` is a first run: it runs on an install
/// with no settings.json, against the stub, whose address stands in for the
/// documented server's, and must leave the endpoint written.
fn run_documented_trust_command(line: &str) -> Result<(), String> {
    let (mut words, comment) = shell_words(line);
    let at = words.iter().position(|w| w == "openmax").ok_or("no openmax invocation")?;
    let (project, home) = fresh_dirs("documented-trust");
    let (base_url, _requests, _server) = spawn_stub_server();
    let first_run = words.iter().position(|w| w == "--base-url");
    match first_run {
        Some(flag) => *words.get_mut(flag + 1).ok_or("--base-url without a value")? = base_url.clone(),
        None => write_settings(&home, &base_url),
    }
    let mut command = plain_cmd(&project, &home);
    let key = words.iter().position(|w| w == "--api-key").and_then(|flag| words.get(flag + 1));
    if let Some(name) = key.and_then(|key| key.strip_prefix('$')) {
        command.env(name, "documented-key");
    }
    for assignment in &words[..at] {
        let (name, value) = assignment
            .split_once('=')
            .ok_or_else(|| format!("unexpected word before openmax: {assignment}"))?;
        command.env(name, value);
    }
    let args = &words[at + 1..];
    command.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut controller = None;
    if comment.contains("from a terminal") {
        let (pty, terminal) = pseudo_terminal();
        controller = Some(pty);
        command.stdin(terminal);
    } else {
        // What a CI job gets: no controlling terminal either.
        without_controlling_terminal(command.stdin(if args.iter().any(|a| a == "--stdio") {
            Stdio::piped()
        } else {
            Stdio::null()
        }));
    }
    let mut child = command.spawn().unwrap();
    let out = if args.iter().any(|a| a == "--stdio") {
        let mut pipe = child.stdin.take();
        let input: &mut dyn Write = match (&mut controller, &mut pipe) {
            (Some(pty), _) => pty,
            (None, Some(pipe)) => pipe,
            (None, None) => unreachable!("stdin is piped when no terminal is given"),
        };
        stdio_handshake(child, input)?
    } else if args.iter().any(|a| a == "-p") || controller.is_none() {
        // A print run ends with its turn, and a grant alone with no terminal
        // ends once it is recorded.
        finish_with_deadline(child)
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("a grant alone from a terminal starts a session: teach this test the documented result".into());
    };
    drop(controller);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() != Some(0) {
        return Err(format!("exit {:?}: {}", out.status.code(), stderr.trim()));
    }
    if args.iter().any(|a| a == "-p") && !stdout.contains("stub says hi") {
        return Err(format!("the turn did not reach stdout: {stdout}\n{stderr}"));
    }
    let settings = std::fs::read_to_string(home.join(".openmax/settings.json")).unwrap_or_default();
    if first_run.is_some() && !settings.contains(&base_url) {
        return Err(format!("the first run did not write its endpoint: {settings:?}\n{stderr}"));
    }
    if open_max_core::trust::is_trusted(&home.join(".openmax"), &project) != Ok(true) {
        return Err("the project is not trusted afterwards".into());
    }
    let mode = approval_mode(&home, &project);
    if mode != ApprovalMode::Auto {
        return Err(format!("the grant left the project in {}, not auto", mode.as_str()));
    }
    let mut frontend = plain_cmd(&project, &home)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = frontend.stdin.take().unwrap();
    let out = stdio_handshake(frontend, &mut pipe).map_err(|e| format!("frontend afterwards: {e}"))?;
    if out.status.code() != Some(0) {
        return Err(format!("frontend afterwards exited {:?}", out.status.code()));
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    Ok(())
}

/// Every trust command the README and the guides show runs verbatim and gets
/// its documented result. A frontend spawns its command with stdin as the
/// protocol pipe and CI has no terminal at all, so a command that only works
/// when a human types it must say so, and the ones meant for a frontend or
/// automation must work without one.
#[test]
fn documented_trust_commands_work_as_written() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut docs = vec![root.join("README.md")];
    docs.extend(
        std::fs::read_dir(root.join("docs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md")),
    );
    let (mut checked, mut failures) = (0, Vec::new());
    for doc in docs {
        let text = std::fs::read_to_string(&doc).unwrap();
        for line in documented_trust_commands(&text) {
            checked += 1;
            if let Err(why) = run_documented_trust_command(&line) {
                failures.push(format!("{}: `{line}`: {why}", doc.display()));
            }
        }
    }
    assert!(checked > 0, "the docs show no trust command, so this test pins nothing");
    assert!(
        failures.is_empty(),
        "documented trust commands that do not work as written:\n{}",
        failures.join("\n")
    );
}

/// A frontend's stdin is its protocol pipe, never a terminal, so it cannot
/// grant trust, and the refusal it gets on an untrusted project must name a
/// grant that works for it rather than the flag that cannot. The grant the
/// no-terminal refusal prints must paste into a shell as written, from a
/// project whose path a shell would split.
#[test]
fn a_frontend_cannot_grant_trust_and_is_told_where_it_comes_from() {
    let (base, home) = fresh_dirs("frontend-trust");
    let project = base.join("my proj");
    std::fs::create_dir_all(&project).unwrap();
    write_settings(&home, "http://127.0.0.1:9/v1");
    let spawn = |args: &[&str]| {
        finish_with_deadline(
            plain_cmd(&project, &home)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let out = spawn(&["--trust-project", "--stdio"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("no terminal"), "{stderr}");
    let repair = format!(
        "`cd {} && openmax --trust-project`",
        open_max_core::doctor::shell_quote(&std::fs::canonicalize(&project).unwrap())
    );
    assert!(stderr.contains(&repair), "the printed grant must paste as written: {stderr}");
    assert!(out.stdout.is_empty(), "a refused grant must not start a session");
    assert_eq!(open_max_core::trust::is_trusted(&home.join(".openmax"), &project), Ok(false));

    // The frontend's user pastes this into a terminal that is usually not in
    // the project, and a grant covers its subtree, so the repair must carry
    // the project rather than trust wherever that terminal happens to be.
    let out = spawn(&["--stdio"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("not trusted") && stderr.contains("from a terminal"), "{stderr}");
    assert!(stderr.contains(&repair), "the grant must name the refused project: {stderr}");
    let _ = std::fs::remove_dir_all(base.parent().unwrap());
}

/// The mode a fresh launch in `project` runs under: the project's saved
/// choice or an enclosing one, else the settings value.
fn approval_mode(home: &Path, project: &Path) -> ApprovalMode {
    open_max_core::state::Core::new(home.join(".openmax")).unwrap().0.approval_mode(project)
}

/// `--trust-project` records auto for the project in the same trust.json
/// write as the trust itself, so a newly trusted project runs in auto even
/// where settings.json says ask (as most files do without the user choosing
/// it: every settings save writes the whole file). A project trusted before
/// grants recorded a mode is not granted again: it keeps resolving to the
/// settings value. An agent-spawned process still can neither trust nor
/// record a mode.
#[test]
fn trust_project_records_auto_for_a_project_it_newly_trusts() {
    let (project, home) = fresh_dirs("trust-mode");
    // An endpoint that answers: one that refuses holds each run for the
    // whole retry backoff, which this test does not look at.
    let (base_url, _requests, _server) = spawn_stub_server();
    write_settings(&home, &base_url);
    let out = cmd(&project, &home).args(["--trust-project", "-p", "hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(approval_mode(&home, &project), ApprovalMode::Auto, "{stderr}");
    assert!(stderr.contains("auto") && stderr.contains("/permissions"), "the grant must say what it recorded: {stderr}");

    let earlier = project.parent().unwrap().join("earlier");
    std::fs::create_dir_all(&earlier).unwrap();
    open_max_core::trust::trust_project(&home.join(".openmax"), &earlier).unwrap();
    let out = cmd(&earlier, &home).args(["--trust-project", "-p", "hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(approval_mode(&home, &earlier), ApprovalMode::Ask, "no retroactive mode: {stderr}");
    assert!(stderr.contains("already trusted") && stderr.contains("unchanged"), "{stderr}");

    let spawned = project.parent().unwrap().join("spawned");
    std::fs::create_dir_all(&spawned).unwrap();
    let out = cmd(&spawned, &home)
        .env("OPENMAX_SESSION", "parent")
        .args(["--trust-project", "-p", "hi"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(open_max_core::trust::is_trusted(&home.join(".openmax"), &spawned), Ok(false));
    let store = std::fs::read_to_string(home.join(".openmax/trust.json")).unwrap();
    let spawned = std::fs::canonicalize(&spawned).unwrap();
    assert!(!store.contains(spawned.to_str().unwrap()), "an agent-spawned grant recorded state: {store}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn a_positional_prompt_starts_a_turn_at_a_terminal() {
    let (project, home) = fresh_dirs("interactive-prompt");
    let (base_url, requests, _) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true)]);
    write_settings(&home, &base_url);
    let prompts = project.join(".agents/prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("review.md"), "Inspect $ARGUMENTS\n").unwrap();
    let (mut pty, terminal) = pseudo_terminal();
    let size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads the winsize from a live descriptor.
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCSWINSZ, &size) };
    let mut child = cmd(&project, &home)
        .args(["--trust-project", "/review", "the failing test"])
        .env("OPENMAX_NO_UPDATE_CHECK", "1")
        .env("TERM", "xterm-256color")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal)
        .stderr(Stdio::piped())
        .spawn().unwrap();
    std::thread::spawn(move || { let _ = std::io::copy(&mut pty, &mut std::io::sink()); });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while requests.lock().unwrap().is_empty() && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let out = finish_with_deadline(child);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "{}", String::from_utf8_lossy(&out.stderr));
    assert!(requests[0].contains("Inspect the failing test"), "{:?}", requests[0]);
}

#[test]
fn a_positional_prompt_without_terminal_output_points_to_print() {
    let (project, home) = fresh_dirs("positional-no-terminal");
    let out = cmd(&project, &home).arg("fix the failing test").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("use -p to run without one"));
}

/// Start `command` with no controlling terminal, as in a CI job. A run that
/// goes on to the interactive session then fails to open /dev/tty instead of
/// putting the terminal the tests run in into raw mode and reading its keys.
fn without_controlling_terminal(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe, and the closure touches nothing
    // else between fork and exec.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        })
    }
}

/// A grant where nothing gives it a terminal, as in a CI job (what the
/// attestation is for), ends the run once it is recorded: `--trust-project`
/// with no `-p` or `--stdio` records the grant, says what it recorded and
/// that no session started, and exits 0. The interactive session it
/// otherwise goes on to draws on stdout, and starting it there failed after
/// the grant was recorded, so a grant that succeeded exited 1 with a terminal
/// error. A second grant keeps the mode the project has by then (here one
/// changed to ask since) and exits 0 the same way.
/// With `--continue` the run asked for that session, which did not start, so
/// it exits 1 after the grant instead of as if the session had run.
#[test]
fn a_grant_with_no_terminal_exits_0_once_it_is_recorded() {
    let (project, home) = fresh_dirs("grant-only");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let grant = |session: &[&str]| {
        let mut command = cmd(&project, &home);
        command
            .arg("--trust-project")
            .args(session)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        finish_with_deadline(without_controlling_terminal(&mut command).spawn().unwrap())
    };
    let root = std::fs::canonicalize(&project).unwrap();
    let out = grant(&[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(&format!("openmax: trusted project {} in auto mode", root.display())),
        "the run must say what it recorded: {stderr}"
    );
    assert!(stderr.contains("no session was started"), "{stderr}");
    assert!(!stderr.contains("failed to initialize terminal"), "{stderr}");
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let trust_file = home.join(".openmax/trust.json");
    let read_store =
        || serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&trust_file).unwrap()).unwrap();
    let mut store = read_store();
    let root = root.to_str().unwrap();
    assert_eq!(store["projects"], serde_json::json!([root]), "{store}");
    assert_eq!(store["approval_modes"][root], "auto", "{store}");

    // A grant records auto, so the second one starts from ask: had it
    // recorded its mode again, the project would read auto afterwards.
    store["approval_modes"][root] = "ask".into();
    std::fs::write(&trust_file, store.to_string()).unwrap();
    let out = grant(&[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("already trusted") && stderr.contains("no session was started"), "{stderr}");
    assert!(stderr.contains("its approval mode is unchanged"), "{stderr}");
    assert!(!stderr.contains("failed to initialize terminal"), "{stderr}");
    let store = read_store();
    assert_eq!(store["approval_modes"][root], "ask", "{store}");

    let out = grant(&["--continue"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "the session --continue asks for did not start: {stderr}");
    assert!(stderr.contains("already trusted") && stderr.contains("no session was started"), "{stderr}");
    assert!(!stderr.contains("failed to initialize terminal"), "{stderr}");
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A launch with `--trust-project` on a project it already trusts writes
/// nothing: trust.json keeps its bytes and its inode, where it used to be
/// replaced (temp file, rename, two disk syncs) with identical bytes on the
/// way to the first frame. The run still exits 0 and says the approval mode
/// is unchanged.
#[test]
fn a_grant_on_an_already_trusted_project_leaves_trust_json_untouched() {
    use std::os::unix::fs::MetadataExt;
    let (project, home) = fresh_dirs("grant-again");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let grant = || {
        let mut command = cmd(&project, &home);
        command.arg("--trust-project").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        finish_with_deadline(without_controlling_terminal(&mut command).spawn().unwrap())
    };
    let out = grant();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let trust_file = home.join(".openmax/trust.json");
    let store = || (std::fs::metadata(&trust_file).unwrap().ino(), std::fs::read(&trust_file).unwrap());
    let first = store();

    let out = grant();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("already trusted; its approval mode is unchanged"), "{stderr}");
    assert_eq!(store(), first, "a grant that changes nothing must not rewrite trust.json");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn an_untrusted_project_fails_closed_with_exit_3() {
    let (project, home) = fresh_dirs("trust");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let out = cmd(&project, &home)
        .args(["-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("trust"), "{stderr}");
}

/// A sub-agent is refused, leaving nothing behind, where it cannot run:
/// outside a git repository, in one with no commit yet, in a directory HEAD
/// does not have, and in one HEAD holds as a link that leads out of the
/// worktree (into the project's own tree here), each exit 2 with the reason;
/// and where git cannot make its worktree, exit 1: a `.worktrees` that is a
/// file, once git made the branch, and a post-checkout hook that fails once
/// the worktree and its branch exist. An untrusted project is refused with
/// exit 3, and a human at a terminal is not asked to trust it, as print mode
/// does not ask. No run reaches the endpoint.
#[test]
fn a_sub_agent_is_refused_where_it_cannot_run_and_leaves_nothing() {
    let refused = |project: &Path, home: &Path, trusted: bool| {
        write_settings(home, "http://127.0.0.1:9/v1");
        if trusted {
            open_max_core::trust::grant_trust(&home.join(".openmax"), project, ApprovalMode::Auto).unwrap();
        }
        let mut command = plain_cmd(project, home);
        // git looks for no repository above the test's own directory.
        command.envs(SUB_AGENT_GIT).env("GIT_CEILING_DIRECTORIES", project.parent().unwrap().parent().unwrap());
        command.args(["--subagent", "edit the notes", "--worktree"]).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    };
    let finish = |command: &mut Command, code: i32, reason: &str| -> String {
        let out = finish_with_deadline(command.stdin(Stdio::null()).spawn().unwrap());
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(code), "{stderr}");
        assert!(stderr.contains(reason), "{reason:?} in {stderr}");
        stderr
    };
    let (outside, home) = fresh_dirs("sub-agent-outside");
    finish(&mut refused(&outside, &home, true), 2, "is not in a git repository");
    assert!(!outside.join(".worktrees").exists());

    let (empty, home) = fresh_dirs("sub-agent-no-commit");
    git(&empty, &["init", "-q"]);
    finish(&mut refused(&empty, &home, true), 2, "has no commit yet");
    assert!(!empty.join(".worktrees").exists());

    let (project, home) = sub_agent_repo("sub-agent-untracked-dir");
    let untracked = project.join("drafts");
    std::fs::create_dir(&untracked).unwrap();
    std::fs::write(untracked.join("idea.txt"), "x\n").unwrap();
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    finish(&mut refused(&untracked, &home, false), 2, "HEAD has no drafts");
    assert!(!untracked.join(".worktrees").exists());
    assert_eq!(git(&project, &["branch", "--list", "subagent/*"]), "");
    assert_eq!(git(&project, &["worktree", "list"]).lines().count(), 1);

    // HEAD holds `sub` as a link to a directory inside the tree's own `sub`,
    // which the tree has as a directory: in the worktree the link leads back
    // into the tree the command runs in.
    let (linked, home) = sub_agent_repo("sub-agent-linked-dir");
    let inner = std::fs::canonicalize(&linked).unwrap().join("sub").join("inner");
    std::os::unix::fs::symlink(&inner, linked.join("sub")).unwrap();
    git(&linked, &["add", "--all"]);
    git(&linked, &["commit", "-q", "-m", "a link"]);
    std::fs::remove_file(linked.join("sub")).unwrap();
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("kept.txt"), "kept\n").unwrap();
    open_max_core::trust::grant_trust(&home.join(".openmax"), &linked, ApprovalMode::Auto).unwrap();
    finish(&mut refused(&linked.join("sub"), &home, false), 2, "outside its worktree");
    assert!(!linked.join("sub/.worktrees").exists());
    let excluded = std::fs::read_to_string(linked.join(".git/info/exclude")).unwrap_or_default();
    assert!(!excluded.contains(".worktrees/"), "a refusal left the exclude line: {excluded}");
    let names: Vec<_> = std::fs::read_dir(&inner).unwrap().flatten().map(|entry| entry.file_name()).collect();
    assert_eq!(names, ["kept.txt"]);
    assert_eq!(git(&linked, &["branch", "--list", "subagent/*"]), "");
    assert_eq!(git(&linked, &["worktree", "list"]).lines().count(), 1);

    let (blocked, home) = sub_agent_repo("sub-agent-worktrees-file");
    std::fs::write(blocked.join(".worktrees"), "not a directory\n").unwrap();
    finish(&mut refused(&blocked, &home, true), 1, "cannot make the sub-agent's worktree");
    assert_eq!(std::fs::read_to_string(blocked.join(".worktrees")).unwrap(), "not a directory\n");
    assert_eq!(git(&blocked, &["branch", "--list", "subagent/*"]), "");

    let (hooked, home) = sub_agent_repo("sub-agent-hook-fails");
    let hook = hooked.join(".git/hooks/post-checkout");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    finish(&mut refused(&hooked, &home, true), 1, "cannot make the sub-agent's worktree");
    assert!(!hooked.join(".worktrees").exists());
    assert_eq!(git(&hooked, &["branch", "--list", "subagent/*"]), "");
    assert_eq!(git(&hooked, &["worktree", "list"]).lines().count(), 1);

    let (project, home) = sub_agent_repo("sub-agent-untrusted");
    let (_controller, terminal) = pseudo_terminal();
    let out = finish_with_deadline(refused(&project, &home, false).stdin(terminal).spawn().unwrap());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("is not trusted") && !stderr.contains("Trust project"), "{stderr}");
    assert!(!project.join(".worktrees").exists());
    assert_eq!(git(&project, &["branch", "--list", "subagent/*"]), "");
    for dir in [outside, empty, linked, blocked, hooked, project] {
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
    let _ = std::fs::remove_dir_all(untracked.parent().unwrap().parent().unwrap());
}

#[test]
fn check_exit_codes_follow_findings() {
    let (project, home) = fresh_dirs("check");
    // Healthy config: a real tool file. --check needs no trust and no endpoint.
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(
        tools.join("ok.toml"),
        "name = \"ok\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\n",
    )
    .unwrap();
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));

    std::fs::write(tools.join("broken.toml"), "name = [not toml").unwrap();
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("broken.toml"), "{stdout}");
}

#[test]
fn check_accepts_all_provider_model_fields() {
    use open_max_core::providers::ProviderModel;
    use serde_json::json;

    let (project, home) = fresh_dirs("check-provider-model");
    let data = home.join(".openmax");
    std::fs::create_dir_all(&data).unwrap();
    // An exhaustive literal requires this fixture to grow with the model type.
    let model = ProviderModel {
        id: "stub-model".into(),
        name: Some("Stub".into()),
        context_tokens: Some(16_384),
        max_tokens: Some(4_096),
        compaction_tokens: Some(12_000),
        image_input: true,
        prices: Some(open_max_core::providers::Prices {
            input: 0.15,
            cached_input: 0.03,
            output: 0.5,
            cache_write: Some(0.15),
            long_above: Some(200_000),
            long_multiplier: Some(2.0),
        }),
    };
    let catalog = json!({"providers": {"stub": {
        "base_url": "http://127.0.0.1:9/v1",
        "models": [model],
    }}});
    std::fs::write(data.join("providers.json"), catalog.to_string()).unwrap();
    let out = cmd(&project, &home).args(["--check", "--json"]).output().unwrap();
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0]["surface"].as_str(), rows[0]["status"].as_str()), (Some("providers"), Some("ok")));
}

/// A project is often checked before anyone trusts it (a setup script, a CI
/// step). No session runs there yet, so its rows are graded in the settings
/// default, ask when unset, where the hook `--spec hooks` shows is inert until
/// a human approves it. The report says so once, first, with the command that
/// trusts the project, and keeps its exit status. A trusted project has no
/// such line, even in ask, where the same hook is still inert.
#[test]
fn check_names_an_untrusted_project_and_the_mode_it_was_graded_in() {
    let (project, home) = fresh_dirs("check-untrusted");
    let spec = open_max_core::spec::render("hooks").unwrap();
    let hook = spec.split("```toml\n").nth(1).and_then(|rest| rest.split("```").next()).unwrap();
    std::fs::create_dir_all(project.join(".openmax/hooks")).unwrap();
    std::fs::write(project.join(".openmax/hooks/deny-rm.toml"), hook).unwrap();
    std::fs::create_dir_all(project.join("scripts")).unwrap();
    std::fs::write(project.join("scripts/deny-rm.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    let check = |args: &[&str]| {
        let out = cmd(&project, &home).args(args).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let trust = open_max_core::doctor::trust_command(&std::fs::canonicalize(&project).unwrap());

    let (code, report) = check(&["--check"]);
    assert_eq!(code, Some(1), "the inert hook still fails the check:\n{report}");
    let first = report.lines().next().unwrap_or_default();
    assert!(first.starts_with("warn trust "), "{report}");
    assert!(first.contains("not trusted") && first.contains("graded in ask mode"), "{report}");
    assert!(first.contains(&format!("`{trust}`")), "{report}");
    assert_eq!(report.matches("not trusted").count(), 1, "{report}");
    assert!(report.contains("err  hook        .openmax/hooks/deny-rm.toml  inert"), "{report}");
    let out = cmd(&project, &home).args(["--check", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((rows[0]["surface"].as_str(), rows[0]["status"].as_str()), (Some("trust"), Some("warn")), "{rows}");

    trust_in_ask(&project, &home);
    let (code, report) = check(&["--check"]);
    assert_eq!(code, Some(1), "{report}");
    assert!(!report.contains("not trusted") && report.contains("inert"), "{report}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// An agent runs `--check` after every extension file it writes, and the
/// report stays in its transcript, re-sent with every later request. So the
/// default report prints only rows to act on (warn and err, plus a hook's row,
/// in auto mode the one place its shape is reported), names files relative to
/// the project, and counts the files with nothing to report on one line.
/// `--all` lists every row; the JSON face and the exit codes are unchanged.
#[test]
fn check_prints_rows_to_act_on_and_counts_the_files_that_loaded() {
    let (project, home) = fresh_dirs("check-diet");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let grant = open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto);
    assert_eq!(grant.unwrap().1, Some(ApprovalMode::Auto));
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(tools.join("probe.toml"), "name = \"probe\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n")
        .unwrap();
    let skill = project.join(".agents").join("skills").join("notes");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: notes\ndescription: Take notes\n---\nBody.\n").unwrap();
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("watch.toml"), "event = \"turn_end\"\ncommand = \"/bin/echo\"\n").unwrap();
    let root = std::fs::canonicalize(&project).unwrap().display().to_string();
    let roots = [project.display().to_string(), root.clone()];
    let check = |project: &Path, args: &[&str]| {
        let out = cmd(project, &home).args(args).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };

    let (code, report) = check(&project, &["--check"]);
    assert_eq!(code, Some(0), "{report}");
    assert!(!report.lines().any(|l| l.starts_with("ok   tool") || l.starts_with("ok   skill")), "{report}");
    assert!(roots.iter().all(|root| !report.contains(root.as_str())), "absolute path printed:\n{report}");
    let summary: Vec<&str> = report.lines().filter(|l| l.starts_with("ok: ")).collect();
    assert_eq!(summary.len(), 1, "{report}");
    assert!(summary[0].contains("1 tool,") && summary[0].contains("1 skill"), "{report}");
    assert!(summary[0].contains("openmax --check --all"), "{report}");
    // A turn_end hook without `blocking` observes only, and in auto mode its
    // row is the only report of that: it is not folded into the count.
    assert!(
        report.lines().any(|l| l.starts_with("ok   hook        .openmax/hooks/watch.toml") && l.contains("observer")),
        "{report}"
    );

    let (code, all) = check(&project, &["--check", "--all"]);
    assert_eq!(code, Some(0), "{all}");
    assert!(all.lines().any(|l| l.starts_with("ok   tool        .openmax/tools/probe.toml  (tool 'probe'")), "{all}");
    assert!(all.lines().any(|l| l.starts_with("ok   skill       .agents/skills/notes/SKILL.md  (skill 'notes')")), "{all}");
    assert!(all.lines().any(|l| l.starts_with("ok   settings    ")), "{all}");
    assert!(!all.lines().any(|l| l.starts_with("ok: ")), "{all}");

    // A message prints as written: the parse error quotes the broken line,
    // which names this very file by its quoted absolute path, and only the
    // row's path column is relative.
    let quoted = format!("'{root}/.openmax/tools/broken.toml'");
    std::fs::write(tools.join("broken.toml"), format!("name = \"broken\"\ncommand = \"cat {quoted}\" oops\n")).unwrap();
    let (code, report) = check(&project, &["--check"]);
    assert_eq!(code, Some(1), "{report}");
    let out = cmd(&project, &home).args(["--check", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let rows = rows.as_array().unwrap();
    // The machine face still carries every finding, at its absolute path.
    assert!(rows.iter().any(|r| r["status"] == "ok" && r["surface"] == "tool"), "{rows:?}");
    assert!(rows.iter().all(|r| Path::new(r["path"].as_str().unwrap()).is_absolute()), "{rows:?}");
    let reason = rows
        .iter()
        .find(|r| r["path"].as_str().unwrap().ends_with("broken.toml"))
        .and_then(|r| r["message"].as_str())
        .unwrap();
    assert!(reason.contains(&quoted), "the parse error quotes the line: {reason}");
    let row = report
        .lines()
        .find(|l| l.starts_with("err  tool        .openmax/tools/broken.toml  "))
        .unwrap_or_else(|| panic!("the broken manifest's row:\n{report}"));
    assert!(row.ends_with(reason), "the row carries the reason as written {reason:?}: {row}");

    // In ask, an unapproved tool's row carries the approval command, naming
    // the file relative to the project; pasted there, it approves the tool,
    // which then has nothing to report.
    let (project, _) = fresh_dirs("check-diet-ask");
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(tools.join("probe.toml"), "name = \"probe\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n")
        .unwrap();
    let (code, report) = check(&project, &["--check"]);
    assert_eq!(code, Some(0), "{report}");
    let command = report
        .split("(openmax --approve ")
        .nth(1)
        .and_then(|rest| rest.split(", or").next())
        .unwrap_or_else(|| panic!("no approval command:\n{report}"));
    assert_eq!(command, "'.openmax/tools/probe.toml'", "{report}");
    let approve = Command::new("/bin/sh")
        .args(["-c", &format!("\"$0\" --approve {command}"), openmax_bin()])
        .current_dir(&project)
        .env("HOME", &home)
        .env_remove("OPENMAX_SESSION")
        .env("OPENMAX_HUMAN_ATTEST", "1")
        .output()
        .unwrap();
    assert_eq!(approve.status.code(), Some(0), "{}", String::from_utf8_lossy(&approve.stderr));
    let (code, report) = check(&project, &["--check"]);
    assert_eq!(code, Some(0), "{report}");
    assert!(report.starts_with("ok: 1 tool"), "{report}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
}

/// `--check --run-examples` is the one path that executes project code, so it
/// carries a session's gates: trust, then content approval. The JSON face
/// reports the same verdicts, because the consumer most likely to parse it is
/// an agent verifying a tool it just wrote.
#[test]
fn run_examples_is_gated_and_reported_through_json() {
    let (project, home) = fresh_dirs("examples");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    // Echoes its stdin JSON back; its example proves the payload arrived.
    std::fs::write(
        tools.join("prover.toml"),
        "name = \"prover\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat\"]\n\n[example]\nexpect_regex = \"hello\"\n[example.args]\nmsg = \"hello\"\n",
    )
    .unwrap();
    std::fs::write(
        tools.join("failer.toml"),
        "name = \"failer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo boom >&2; exit 3\"]\n\n[example]\n",
    )
    .unwrap();

    let json = |out: &std::process::Output| -> serde_json::Value {
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
    };
    let messages = |value: &serde_json::Value| -> String {
        value
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["surface"] == "example")
            .map(|row| format!("{} {}", row["status"], row["message"]))
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Untrusted: plain --check still passes (it only reads), examples do not.
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    let out = cmd(&project, &home)
        .args(["--check", "--json", "--run-examples"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(messages(&json(&out)).contains("not trusted"), "{}", messages(&json(&out)));

    // Trust it in ask: the sandbox and approval gates below are ask's.
    trust_in_ask(&project, &home);

    // Trusted but unapproved: each example probes in a sandbox with zero
    // host authority instead of refusing flat. The harmless prover passes
    // (marked sandboxed, with the approve pointer), the broken failer fails
    // with its own diagnostic, and nothing is blessed by any of it. On a
    // host with no sandbox backend, the fall-back refusal keeps the old
    // unapproved-source wording; both are exit 1 here (failer always fails).
    // A sandboxed probe can PROVE a tool passes, but a non-pass is
    // inconclusive: the sandbox denies the network and non-scratch writes, so
    // a tool that needs either cannot pass one, and a failure there is not
    // proof the tool is broken (a passing probe approves nothing, so a failing
    // one condemns nothing). So an unapproved sandbox non-pass is a `warn` that
    // does NOT fail the check - the honest verdict is the approved host run
    // below, where the failer errs. Exit is 0 because nothing ran with host
    // authority. (The failer here has no network, so on a backend host it runs
    // and exits nonzero: still inconclusive by this contract, warned not erred.)
    let out = cmd(&project, &home)
        .args(["--check", "--json", "--run-examples"])
        .output()
        .unwrap();
    let value = json(&out);
    let reported = messages(&value);
    assert_eq!(
        out.status.code(),
        Some(0),
        "unapproved sandbox non-pass must not fail the check: {reported}"
    );
    assert!(
        value
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["surface"] == "example")
            .all(|row| row["sandboxed"] == true),
        "unapproved probes must be labeled: {value}"
    );
    if reported.contains("cannot sandbox a probe") {
        // No sandbox backend on this host: both probes are inconclusive warns.
        assert_eq!(reported.matches("\"warn\"").count(), 2, "{reported}");
        assert!(reported.contains("--approve"), "{reported}");
    } else {
        assert!(reported.contains("ran in a sandbox"), "{reported}"); // prover passed
        assert!(reported.contains("could not prove"), "{reported}"); // failer inconclusive
        assert!(reported.contains("\"warn\""), "{reported}");
    }

    for tool in ["prover.toml", "failer.toml"] {
        let out = cmd(&project, &home)
            .args(["--approve", &format!(".openmax/tools/{tool}")])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    }

    // Approved: host runs now, unlabeled - the passing example passes, the
    // failing one fails the run and brings its diagnostic with it.
    let out = cmd(&project, &home)
        .args(["--check", "--json", "--run-examples"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let value = json(&out);
    let reported = messages(&value);
    assert!(reported.contains("ok"), "{reported}");
    assert!(reported.contains("boom"), "{reported}");
    assert!(reported.contains("exit code 3"), "{reported}");
    assert!(
        value
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["surface"] == "example")
            .all(|row| row["sandboxed"] == false),
        "approved content keeps unlabeled host runs: {value}"
    );

    // Without --check the flag would be silently swallowed; that reads as
    // success for work that never ran.
    let out = cmd(&project, &home).arg("--run-examples").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--run-examples requires --check"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--approve` blesses a manifest and the code it runs in one act, and says
/// so: a human cannot approve bytes they were not shown. A named command that
/// does not exist is refused rather than half-approved.
#[test]
fn approve_names_every_file_it_blesses() {
    let (project, home) = fresh_dirs("approve");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"./gate.sh\"\n",
    )
    .unwrap();

    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "a missing command must not be half-approved");
    assert!(stderr.contains("gate.sh"), "{stderr}");

    std::fs::write(project.join("gate.sh"), "#!/bin/sh\nexit 1\n").unwrap();
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("approved .openmax/hooks/gate.toml"), "{stdout}");
    assert!(stdout.contains("gate.sh"), "the code it runs must be named: {stdout}");
    assert!(
        stdout.contains("this records a hook on pre_tool_use"),
        "the receipt must say what shape was activated: {stdout}"
    );

    // The shape a human most needs to see is the one an agent most often
    // mis-describes: a turn_end file without `blocking` handed over as a
    // completion gate. The receipt says what it will not do.
    std::fs::write(
        hooks.join("watch.toml"),
        "event = \"turn_end\"\ncommand = \"./gate.sh\"\n",
    )
    .unwrap();
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/watch.toml"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("observes only") && stdout.contains("`blocking = true`"),
        "approving a turn_end observer must say exit status is ignored: {stdout}"
    );

    // The pair is live, and rewriting the script alone revokes it.
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stdout));
    std::fs::write(project.join("gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("gate.sh"), "{stdout}");
}

/// An inert allow names the command that approves it, and `--approve` records
/// the approval for the directory it runs in. The global file's path names no
/// project, so a bare `openmax --approve ~/.openmax/permissions.toml` pasted
/// into a terminal opened elsewhere (often $HOME) printed "approved" for that
/// directory and left the project prompting. The printed command has to work
/// from wherever it is pasted.
#[test]
fn the_printed_global_allow_approval_works_from_another_directory() {
    let (project, home) = fresh_dirs("global-allow");
    trust_in_ask(&project, &home);
    std::fs::write(
        home.join(".openmax").join("permissions.toml"),
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
    )
    .unwrap();
    let inert = || -> Option<String> {
        let out = cmd(&project, &home).args(["--check", "--json"]).output().unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
        rows.as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["message"].as_str())
            .find(|message| message.contains("are inert"))
            .map(str::to_string)
    };

    let notice = inert().expect("an unapproved global allow is inert in ask");
    let command = notice.rsplit('`').nth(1).unwrap_or_else(|| panic!("no command in {notice}"));
    let bin_dir = Path::new(openmax_bin()).parent().unwrap();
    let out = Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(&home)
        .env("HOME", &home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
        .env_remove("OPENMAX_SESSION")
        .env("OPENMAX_HUMAN_ATTEST", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{command}: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(inert(), None, "`{command}` run from {} must approve it for the project", home.display());
}

/// A permissions file is read through a link that resolves to a regular
/// file. Once the link stops resolving, it fails closed instead of reading
/// as no file, which would drop its rules without a word.
#[cfg(unix)]
#[test]
fn a_linked_permissions_file_loads_and_fails_closed_once_it_dangles() {
    let (project, home) = fresh_dirs("linked-permissions");
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::write(
        project.join("rules.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("../rules.toml", project.join(".openmax/permissions.toml")).unwrap();
    let check = || -> (Option<i32>, String) {
        let out = cmd(&project, &home).args(["--check", "--json"]).output().unwrap();
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)));
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["surface"] == "permissions")
            .unwrap_or_else(|| panic!("no permissions row: {rows}"));
        let (status, message) = (row["status"].as_str().unwrap(), row["message"].as_str().unwrap());
        (out.status.code(), format!("{status} {message}"))
    };

    assert_eq!(check(), (Some(0), "ok 1 rules".to_string()));
    std::fs::remove_file(project.join("rules.toml")).unwrap();
    assert_eq!(check(), (Some(1), "err not a readable regular file; failing closed".to_string()));
}

/// Deleting an approved hook fails every tool call closed, so a human who
/// meant the removal needs a way to say so. `--forget` is that way, and it is
/// guarded harder than `--approve` because it removes a policy instead of
/// adding one: an agent session is refused, and so is any run without an
/// interactive terminal - which is what a `bash` subprocess inside a turn and
/// this test harness both look like. Neither check is a sandbox; see the
/// residual stated at the call site.
#[test]
fn forget_refuses_without_a_human_at_a_terminal() {
    let (project, home) = fresh_dirs("forget");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
    )
    .unwrap();
    cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();

    std::fs::remove_file(hooks.join("gate.toml")).unwrap();
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "a deleted gate must not read as a clean project: {stdout}");
    assert!(stdout.contains("deleted"), "{stdout}");

    // Agent-spawned processes cannot retire a human's approval.
    let out = cmd(&project, &home)
        .env("OPENMAX_SESSION", "1")
        .args(["--forget", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("human actions"));

    // And neither can anything else without a terminal, marker or not: the
    // marker is one `unset` away from any shell the agent already has.
    let out = cmd(&project, &home)
        .args(["--forget", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stdout: {}", String::from_utf8_lossy(&out.stdout));
    assert!(stderr.contains("interactive terminal"), "{stderr}");
    // The refusal has to leave the human a way forward that does not need one.
    assert!(stderr.contains("restore the file"), "{stderr}");

    // Refused means refused: the gate is still expected, so tools still fail
    // closed and --check still reports it.
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));

    // The path the refusal names does work: the file itself is the record, and
    // restoring it is the repair the harness prefers.
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
    )
    .unwrap();
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "restoring the approved bytes must clear the fail-closed state: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// A ledger nobody can verify refuses to be extended and names the way
/// back - which is a human at an interactive terminal: agent sessions
/// and terminal-less runs are both refused, and the fail-closed state
/// survives the refusal. The quarantine itself is proven at the unit level,
/// where no confirmation prompt stands in the way.
#[test]
fn an_unverifiable_ledger_is_refused_and_repairable() {
    let (project, home) = fresh_dirs("ledger-repair");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    // /usr/bin/true exists on both CI platforms; /bin/true is Linux-only.
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"/usr/bin/true\"\n",
    )
    .unwrap();
    // An approval is a ledger record, so this is also what writes the chain.
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));

    let ledger = home.join(".openmax").join("ledger");
    let dir = std::fs::read_dir(&ledger)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("a ledger directory");
    // The easiest tamper there is: delete the pin.
    std::fs::remove_file(dir.join("chain-head")).unwrap();

    // Approving again cannot extend a chain nobody can verify, and the
    // refusal names the way back.
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("--ledger-repair"), "the way back must be named: {stderr}");

    // The gate it approved is revoked while the chain cannot be trusted.
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));

    let out = cmd(&project, &home)
        .arg("--ledger-repair")
        .env("OPENMAX_SESSION", "s-1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "repair is a human action");

    // The marker is one `unset` away from any shell the agent already has,
    // so a terminal stands behind it - but the stakes still print first, so
    // even a refused run says what repair would set aside.
    let out = cmd(&project, &home).arg("--ledger-repair").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(stderr.contains("interactive terminal"), "{stderr}");
    assert!(stdout.contains("set aside"), "the stakes must print before the refusal: {stdout}");

    // Refused means refused: the chain is still unverifiable and --check
    // still fails closed.
    let out = cmd(&project, &home).arg("--check").output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        !std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("log.jsonl.unverified-")
        }),
        "a refused repair must move nothing"
    );
}

/// Capability-file history is no longer recorded, so `--ledger` has nothing
/// to print. It stays accepted so a script that calls it keeps working: one
/// line says so and names where earlier records and objects stay, and
/// nothing there is touched.
#[test]
fn ledger_is_deprecated_and_leaves_existing_records_in_place() {
    let (project, home) = fresh_dirs("ledger-deprecated");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("gate.toml"), "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n")
        .unwrap();
    let out = cmd(&project, &home)
        .args(["--approve", ".openmax/hooks/gate.toml"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(approval_records(&home), 1);
    let dir = std::fs::read_dir(home.join(".openmax").join("ledger"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("a ledger directory");
    // An object an earlier build stored.
    std::fs::create_dir_all(dir.join("objects")).unwrap();
    std::fs::write(dir.join("objects").join("a".repeat(64)), "earlier bytes").unwrap();
    let log = std::fs::read(dir.join("log.jsonl")).unwrap();

    let out = cmd(&project, &home).arg("--ledger").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(stdout.contains("no longer recorded"), "{stdout}");
    assert!(stdout.contains(&dir.display().to_string()), "where the records stay: {stdout}");
    assert_eq!(
        std::fs::read_to_string(dir.join("objects").join("a".repeat(64))).unwrap(),
        "earlier bytes",
        "stored objects are kept"
    );
    assert_eq!(std::fs::read(dir.join("log.jsonl")).unwrap(), log, "the log is kept as it was");
}

/// Each early-exit operation runs and exits before the next one is
/// considered, so a second operation on the same command line was dropped
/// without a word: `--check --ledger` printed history and exited 0 having
/// validated nothing. Any two operations are refused before either runs, with
/// the usage exit and a first line that names both.
#[test]
fn two_operations_on_one_command_line_are_refused_naming_both() {
    let (project, home) = fresh_dirs("two-operations");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("gate.toml"),
        "event = \"pre_tool_use\"\ncommand = \"/bin/echo\"\n",
    )
    .unwrap();
    let cases: [(&[&str], [&str; 2]); 3] = [
        (&["--check", "--ledger"], ["--check", "--ledger"]),
        (&["-p", "x", "--approve", ".openmax/hooks/gate.toml"], ["--print", "--approve"]),
        (&["--stdio", "--forget", ".openmax/hooks/gate.toml"], ["--stdio", "--forget"]),
    ];
    let mut wrong = Vec::new();
    for (args, named) in cases {
        let out = cmd(&project, &home).args(args).stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().next().unwrap_or_default();
        if out.status.code() != Some(2) || !named.iter().all(|flag| first.contains(flag)) {
            wrong.push(format!("{args:?} exited {:?}: {first}", out.status.code()));
        }
    }
    assert!(wrong.is_empty(), "each pair must exit 2 naming both:\n{}", wrong.join("\n"));
    // Refused before either ran: the approval was never recorded.
    assert!(
        !home.join(".openmax").join("ledger").exists(),
        "a refused --approve must record nothing"
    );
}

#[test]
fn stdio_handshake_speaks_the_contract() {
    let (project, home) = fresh_dirs("stdio");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let mut child = cmd(&project, &home)
        .args(["--trust-project", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let mut hello = String::new();
    reader.read_line(&mut hello).unwrap();
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["proto"], "openmax-stdio/14");
    assert_eq!(hello["protocol_version"], 14);
    assert!(hello["session_id"].is_string());

    writeln!(stdin, r#"{{"cmd":"quit"}}"#).unwrap();
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

/// Read one HTTP request (headers, then exactly Content-Length body bytes)
/// off `stream`, returning the body. None when the peer went away mid-request.
fn read_request(stream: &mut std::net::TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => buf.push(byte[0]),
            _ => return None,
        }
    }
    let headers = String::from_utf8_lossy(&buf).to_string();
    let content_length: usize = headers
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 && stream.read_exact(&mut body).is_err() {
        return None;
    }
    Some(String::from_utf8_lossy(&body).to_string())
}

/// One canned SSE completion per request, in script order. `finished` says
/// whether the body is framed with a Content-Length (a complete response) or
/// simply cut off by closing the socket, which is what a provider dying
/// mid-answer looks like on the wire: a well-formed transfer whose completion
/// signal never arrives. Every request body is captured so a test can assert
/// what the model was actually sent.
fn spawn_scripted_server(
    script: Vec<(String, bool)>,
) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    let responses = script.into_iter().map(|(sse, finished)| {
        if finished {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len(),
            )
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
            )
        }
    }).collect();
    spawn_http_script(responses)
}

fn spawn_http_script(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let handle = std::thread::spawn(move || {
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let Some(body) = read_request(&mut stream) else { return };
            seen.lock().unwrap().push(body);
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), requests, handle)
}

/// A finished one-line answer.
const HELLO_SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"stub says hi\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n",
    "data: [DONE]\n\n",
);

/// One syntactically complete `write_file` call: nothing is half-written, so
/// only the missing completion signal distinguishes it from a real request.
const WRITE_CALL_SSE: &str = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"side-effect.txt\\\",\\\"content\\\":\\\"written\\\"}\"}}]}}]}\n\n";

const TOOL_CALLS_TERMINATOR: &str = concat!(
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// Minimal OpenAI-compatible streaming endpoint: the same finished completion
/// for a few requests, enough for a whole print-mode turn.
fn spawn_stub_server() -> (String, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    spawn_scripted_server(vec![(HELLO_SSE.to_string(), true); 4])
}

#[test]
fn effort_flags_reach_requests_and_keep_existing_settings_during_overrides() {
    let (project, home) = fresh_dirs("effort");
    let (base_url, requests, _server) = spawn_scripted_server(vec![(sse_text("done"), true); 4]);
    write_settings(&home, &base_url);
    for level in ["high", "low", "default", "none"] {
        let output = finish_with_deadline(cmd(&project, &home)
            .args(["--trust-project", "--effort", level, "-p", "hello"])
            .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        assert!(output.status.success(), "{level}: {}", String::from_utf8_lossy(&output.stderr));
        let body: serde_json::Value = serde_json::from_str(requests.lock().unwrap().last().unwrap()).unwrap();
        if level == "default" { assert!(body.get("reasoning_effort").is_none(), "{body}"); }
        else { assert_eq!(body["reasoning_effort"], level); }
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(home.join(".openmax/settings.json")).unwrap()).unwrap();
        assert_eq!(saved["reasoning_effort"], "high", "later flags are run-only");
    }
    let before = std::fs::read(home.join(".openmax/settings.json")).unwrap();
    for level in ["", "HIGH", "turbo"] {
        let output = cmd(&project, &home).args(["--effort", level, "--stdio"]).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid reasoning effort"));
        assert_eq!(std::fs::read(home.join(".openmax/settings.json")).unwrap(), before);
    }
    write_settings(&home, "https://api.anthropic.com/v1");
    let before = std::fs::read(home.join(".openmax/settings.json")).unwrap();
    let output = cmd(&project, &home).args(["--effort", "high", "--stdio"]).stdin(Stdio::null()).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ignores reasoning effort"));
    assert_eq!(std::fs::read(home.join(".openmax/settings.json")).unwrap(), before);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// xAI takes reasoning effort low to xhigh for grok-4.7 and refuses none and
/// max with a 400 once the request is spent. On each wire, behind a proxy
/// where the model id names the route, a level it does not take is refused
/// at launch, or before the request when settings.json holds it, naming the
/// levels it takes; a level it takes reaches the request.
#[test]
fn an_effort_the_route_does_not_take_is_refused_before_any_request() {
    let (project, home) = fresh_dirs("route-effort");
    let (base_url, requests, _server) = spawn_scripted_server(vec![(sse_text("done"), true)]);
    let data = home.join(".openmax");
    std::fs::create_dir_all(&data).unwrap();
    let write = |wire: &str, effort: &str| {
        std::fs::write(data.join("providers.json"),
            format!(r#"{{"providers":{{"xai":{{"base_url":"{base_url}","wire_api":"{wire}"}}}}}}"#)).unwrap();
        std::fs::write(data.join("settings.json"),
            format!(r#"{{"provider":"xai","model":"grok-4.7","context_tokens":16384{effort}}}"#)).unwrap();
    };
    let run = |effort: Option<&str>| {
        let mut command = cmd(&project, &home);
        command.args(["--trust-project", "-p", "hello"]).args(effort.map(|level| ["--effort", level]).into_iter().flatten());
        finish_with_deadline(command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap())
    };
    for wire in ["chat_completions", "responses", "anthropic"] {
        for (level, saved) in [("none", false), ("minimal", false), ("max", false), ("max", true)] {
            write(wire, &if saved { format!(r#","reasoning_effort":"{level}""#) } else { String::new() });
            let output = run((!saved).then_some(level));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success() && stderr.contains("choose default, low, medium, high or xhigh"), "{wire} {level}: {stderr}");
        }
    }
    assert!(requests.lock().unwrap().is_empty(), "a level the route refuses spent a request");
    write("chat_completions", "");
    let output = run(Some("xhigh"));
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let body: serde_json::Value = serde_json::from_str(&requests.lock().unwrap()[0]).unwrap();
    assert_eq!(body["reasoning_effort"], "xhigh");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn a_print_turn_against_a_stub_server_reaches_stdout() {
    let (project, home) = fresh_dirs("turn");
    let (base_url, _requests, _server) = spawn_stub_server();
    write_settings(&home, &base_url);

    let out = cmd(&project, &home)
        .args(["--trust-project", "-p", "say hi"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("stub says hi"), "stdout: {stdout}\nstderr: {stderr}");
}

/// The reserve retry is about the limit the request carried, not the
/// server's wording. If the smaller request also fails, keep the first error.
#[test]
fn a_refused_reply_limit_gets_one_retry_at_the_reserve() {
    let refusal = |status: &str, message: &str| {
        let body = serde_json::json!({"error": {"message": message}}).to_string();
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        )
    };
    let stream = |sse: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}");
    let ok = stream(HELLO_SSE);
    let cut = stream(&sse(&[serde_json::json!({"choices":[{"delta":{"reasoning_content":"half a thought"},"finish_reason":"length"}]})]));
    let too_large = refusal("400 Bad Request", "input plus max_tokens exceeds the window");
    let still_invalid = refusal("422 Unprocessable Entity", "request still invalid");
    let thought_requires_text = refusal("422 Unprocessable Entity", "content items of type 'thinking' must be followed by content items of type 'text'");
    let invalid = "backend returned 400 Bad Request: invalid request field";
    for (name, max_tokens, script, expected, error) in [
        ("400", 8192, vec![too_large.clone(), ok.clone()], &[8192, 4096][..], None),
        ("422", 8192, vec![refusal("422 Unprocessable Entity", "input plus max_tokens exceeds the window"), ok.clone()], &[8192, 4096], None),
        ("length wording", 8192, vec![refusal("413 Payload Too Large", "maximum context length exceeded"), ok.clone()], &[8192, 4096], None),
        ("both fail", 8192, vec![refusal("400 Bad Request", "invalid request field"), still_invalid.clone(), ok.clone()], &[8192, 4096], Some(invalid)),
        ("already at reserve", 4096, vec![refusal("400 Bad Request", "invalid request field"), ok.clone()], &[4096], Some(invalid)),
        ("raised", 4096, vec![cut.clone(), cut.clone(), too_large.clone(), too_large.clone(), ok.clone()], &[4096, 4096, 16384, 8192, 4096], None),
        ("repair then continue at reserve", 8192, vec![cut.clone(), too_large, thought_requires_text, cut, ok], &[8192, 8192, 4096, 4096, 4096], None),
    ] {
        let (project, home) = fresh_dirs("reserve-retry");
        let (base_url, requests, _server) = spawn_http_script(script);
        std::fs::create_dir_all(home.join(".openmax")).unwrap();
        std::fs::write(home.join(".openmax/settings.json"), serde_json::json!({
            "base_url": base_url, "model": "stub-model", "context_tokens": 32_768,
            "max_tokens": max_tokens, "max_agent_iterations": 5,
        }).to_string()).unwrap();
        let (code, events, stdout) = json_turn(&project, &home, "say hi");
        let bodies = requests.lock().unwrap();
        let limits: Vec<_> = bodies.iter().map(|body| {
            serde_json::from_str::<serde_json::Value>(body).unwrap()["max_tokens"].as_u64().unwrap()
        }).collect();
        assert_eq!(limits, expected, "{name}: {stdout}");
        let errors: Vec<_> = events.iter().filter(|e| e["type"] == "error").map(|e| e["message"].as_str().unwrap()).collect();
        assert_eq!(errors.first().copied(), error, "{name}: {stdout}");
        assert_eq!(errors.len(), usize::from(error.is_some()), "{name}: {stdout}");
        assert_eq!(code, Some(i32::from(error.is_some())), "{name}: {stdout}");
        if error.is_none() { assert!(stdout.contains("stub says hi"), "{name}: {stdout}"); }
        if name == "repair then continue at reserve" {
            assert!(bodies[2].contains("half a thought") && !bodies[3].contains("half a thought"), "{name}");
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

#[test]
fn a_model_reply_ceiling_does_not_raise_the_first_request_on_any_wire() {
    use serde_json::{Value, json};

    let messages = json!({"id":"m","type":"message","role":"assistant","model":"stub-model",
        "content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}});
    let messages = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{messages}", messages.to_string().len());
    let responses = sse(&[json!({"type":"response.completed","response":{"status":"completed",
        "output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}]}],
        "usage":{"input_tokens":10,"output_tokens":5}}})]);
    let sse_response = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let mut limits = Vec::new();
    for (wire, key, response) in [
        ("chat_completions", "max_tokens", sse_response(HELLO_SSE)),
        ("anthropic", "max_tokens", messages),
        ("responses", "max_output_tokens", sse_response(&responses)),
    ] {
        let (project, home) = fresh_dirs("reply-ceiling");
        let (base_url, requests, server) = spawn_http_script(vec![response.clone(), response]);
        let dir = home.join(".openmax");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("providers.json"), json!({"providers":{"stub":{"base_url":base_url,"wire_api":wire,
            "models":[{"id":"stub-model","context_tokens":131_072,"max_tokens":65_536}]}}}).to_string()).unwrap();
        for chosen in [None, Some(8000)] {
            let mut settings = json!({"provider":"stub","model":"stub-model"});
            if let Some(max_tokens) = chosen { settings["max_tokens"] = json!(max_tokens); }
            std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
            let (code, _, stdout) = json_turn(&project, &home, "say hi");
            assert_eq!(code, Some(0), "{wire}, {chosen:?}: {stdout}");
        }
        server.join().unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{wire}");
        let actual: Vec<_> = requests.iter().map(|body| serde_json::from_str::<Value>(body).unwrap()[key].as_u64().unwrap()).collect();
        limits.push((wire, actual));
        std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
    }
    assert_eq!(limits, [
        ("chat_completions", vec![4096, 8000]), ("anthropic", vec![4096, 8000]), ("responses", vec![4096, 8000]),
    ]);
}

/// A reasoning model can spend a reply's whole `max_tokens` thinking: the
/// reply comes back with finish reason `length`, no text and no call. Cuts in
/// a row raise the limit up to its ceiling (four times the default when
/// nothing declares one, within the window); once it cannot grow, the fifth
/// cut there ends the turn, and the stop line names the setting, its value,
/// the ceiling and where it is set. `--check --all` states the active model's
/// limit and where
/// it came from; on a Chat Completions connection, where a cut reply is
/// continued, the default limit is not a warning, so the default report leaves
/// it out. On a Responses connection the default still warns.
#[test]
fn a_reply_cut_at_its_limit_names_max_tokens_and_check_states_where_it_is_set() {
    let (project, home) = fresh_dirs("reply-limit");
    let cut = sse(&[serde_json::json!({"choices":[{"delta":{},"finish_reason":"length"}],
        "usage":{"prompt_tokens":10,"completion_tokens":4096}})]);
    let (base_url, requests, _server) = spawn_scripted_server(vec![(cut, true); 12]);
    write_settings(&home, &base_url);
    let out = cmd(&project, &home).args(["--trust-project", "-p", "think it through"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{stderr}");
    assert!(stderr.contains(
        "openmax: stopped (length): the reply reached its output limit before it finished; reasoning counts toward it. \
         The limit is max_tokens (now 4096, raised up to 14336 while replies are cut in a row), on the model's providers.json entry, else in settings.json. \
         Run openmax --continue -p \"<follow-up>\" to continue, after raising it if replies need more room"), "{stderr}");
    // The first request asks for 4096; later ones ask for more, within what the 16,384-token window leaves, and the
    // turn ends once the limit cannot grow, before the script runs out.
    let asked: Vec<u64> = requests.lock().unwrap().iter().map(|b| serde_json::from_str::<serde_json::Value>(b).unwrap()["max_tokens"].as_u64().unwrap()).collect();
    assert!(asked[0] == 4096 && asked.iter().any(|&a| a > 4096) && asked.iter().all(|&a| a <= 14_336) && asked.len() < 12, "{asked:?}");

    let check = |args: &[&str]| {
        let out = cmd(&project, &home).args(args).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (code, report) = check(&["--check"]);
    assert_eq!(code, Some(0), "{report}");
    assert!(!report.contains("max_tokens"), "the default limit is not a warning:\n{report}");
    let (_, all) = check(&["--check", "--all"]);
    assert!(all.lines().any(|l| l.starts_with("ok   settings") && l.contains("reply limit max_tokens = 4096 from the default, raised up to 14336 (four times the default) while replies are cut in a row;")), "{all}");

    let dir = home.join(".openmax");
    std::fs::write(dir.join("settings.json"), format!(r#"{{"base_url":"{base_url}","model":"stub-model","approval_mode":"ask","context_tokens":16384,"max_tokens":8192}}"#)).unwrap();
    let (code, report) = check(&["--check"]);
    assert_eq!(code, Some(0), "{report}");
    assert!(!report.contains("max_tokens"), "a limit set on purpose is not reported by default:\n{report}");
    let (_, all) = check(&["--check", "--all"]);
    assert!(all.contains("reply limit max_tokens = 8192 from settings"), "{all}");
    std::fs::write(dir.join("providers.json"), format!(r#"{{"providers":{{"stub":{{"base_url":"{base_url}","models":[{{"id":"stub-model","context_tokens":16384,"max_tokens":3000}}]}}}}}}"#)).unwrap();
    std::fs::write(dir.join("settings.json"), r#"{"provider":"stub","model":"stub-model","approval_mode":"ask"}"#).unwrap();
    let (_, all) = check(&["--check", "--all"]);
    assert!(all.contains("reply limit max_tokens = 3000 from the model entry"), "{all}");

    // Every settings save writes 4096 when the limit is unset, so a 4096 in
    // settings.json reads as the default; on the model entry it is a choice.
    std::fs::write(dir.join("settings.json"), r#"{"provider":"stub","model":"stub-model","approval_mode":"ask","max_tokens":4096}"#).unwrap();
    std::fs::write(dir.join("providers.json"), format!(r#"{{"providers":{{"stub":{{"base_url":"{base_url}","models":[{{"id":"stub-model","context_tokens":16384}}]}}}}}}"#)).unwrap();
    let (_, report) = check(&["--check"]);
    assert!(!report.contains("max_tokens"), "{report}");
    let (_, all) = check(&["--check", "--all"]);
    assert!(all.contains("reply limit max_tokens = 4096 from the default, raised up to 14336 (four times the default)"), "{all}");
    // A Responses connection keeps nothing of reasoning the limit cut, so
    // there the default still warns.
    std::fs::write(dir.join("providers.json"), format!(r#"{{"providers":{{"stub":{{"base_url":"{base_url}","wire_api":"responses","models":[{{"id":"stub-model","context_tokens":16384}}]}}}}}}"#)).unwrap();
    let (code, report) = check(&["--check"]);
    assert_eq!(code, Some(0), "a warning does not fail the check:\n{report}");
    assert!(report.lines().any(|l| l.starts_with("warn settings") && l.contains("max_tokens = 4096, the default")), "{report}");
    // The ceiling it names is the one the route gets: a quarter of the window
    // only on the vendor's own server for the wire, over https, or on a server
    // whose entry declares that it reports every cut.
    for (base, wire, declared, ceiling) in [
        ("https://api.openai.com/v1", "responses", false, "32768 (a quarter of the window)"),
        ("https://api.anthropic.com/v1", "anthropic", false, "32768 (a quarter of the window)"),
        ("https://api.openai.com.example.invalid/v1", "responses", false, "16384 (four times the default)"),
        ("https://api.anthropic.com/v1", "responses", false, "16384 (four times the default)"),
        ("http://api.openai.com/v1", "responses", false, "16384 (four times the default)"),
        ("https://gateway.example.invalid/v1", "responses", true, "32768 (a quarter of the window)"),
        ("https://gateway.example.invalid/v1", "anthropic", true, "32768 (a quarter of the window)"),
    ] {
        let catalog = serde_json::json!({"providers":{"stub":{"base_url":base,"wire_api":wire,"compat":{"reports_cuts":declared},"models":[{"id":"stub-model","context_tokens":131072}]}}});
        std::fs::write(dir.join("providers.json"), catalog.to_string()).unwrap();
        let (code, report) = check(&["--check"]);
        assert_eq!(code, Some(0), "a warning does not fail the check:\n{report}");
        assert!(report.lines().any(|l| l.starts_with("warn settings") && l.contains(&format!("max_tokens = 4096, the default, raised up to {ceiling}")) && l.contains("once the limit can grow no further, four more cuts in a row before any tool call end the turn")), "{report}");
    }
    std::fs::write(dir.join("providers.json"), format!(r#"{{"providers":{{"stub":{{"base_url":"{base_url}","models":[{{"id":"stub-model","context_tokens":16384,"max_tokens":4096}}]}}}}}}"#)).unwrap();
    let (_, report) = check(&["--check"]);
    assert!(!report.contains("max_tokens"), "a 4096 on the model entry is a choice:\n{report}");
    let (_, all) = check(&["--check", "--all"]);
    assert!(all.contains("reply limit max_tokens = 4096 from the model entry"), "{all}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A model whose providers.json entry declares its longest reply, as a
/// benchmark declares each model's, keeps the default limit as each request's
/// first ask: the declared length is a ceiling, not the ask. A model that
/// must think 6,000 and then 30,000 tokens before each call finishes its
/// task: from the second cut in a row the limit doubles until the thought
/// fits, and the reply after a call starts again at 4096. The limit used to
/// be the declared length on every request, and a fifth cut thought in a row
/// ended the turn.
#[test]
fn a_model_that_thinks_past_the_limit_finishes_with_its_longest_reply_declared() {
    let (project, home) = fresh_dirs("long-thought");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    let _server = std::thread::spawn(move || {
        // How long the model thinks before each step, and the step.
        let steps = [(6_000u64, Some("a.txt")), (30_000, Some("b.txt")), (0, None)];
        let mut step = 0;
        while let Ok((mut stream, _)) = listener.accept() {
            let Some(body) = read_request(&mut stream) else { return };
            let limit = serde_json::from_str::<serde_json::Value>(&body).unwrap()["max_tokens"].as_u64().unwrap();
            seen.lock().unwrap().push(limit);
            let (think, file) = steps[step.min(steps.len() - 1)];
            let thought = serde_json::json!({"choices":[{"delta":{"reasoning_content":"thinking it through"},"finish_reason":null}]});
            let usage = |used: u64| serde_json::json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":used,"completion_tokens_details":{"reasoning_tokens":used.min(think)}}});
            let sse_body = if limit < think {
                sse(&[thought, serde_json::json!({"choices":[{"delta":{},"finish_reason":"length"}]}), usage(limit)])
            } else {
                step += 1;
                match file {
                    Some(path) => sse(&[
                        thought,
                        serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call_{step}"),"type":"function",
                            "function":{"name":"write_file","arguments":serde_json::json!({"path":path,"content":"done\n"}).to_string()}}]},"finish_reason":null}]}),
                        serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                        usage(think + 40),
                    ]),
                    None => sse_text("both written"),
                }
            };
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sse_body}", sse_body.len());
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let dir = home.join(".openmax");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("providers.json"), format!(r#"{{"providers":{{"stub":{{"base_url":"{base_url}","models":[{{"id":"thinker","context_tokens":1048576,"max_tokens":131072}}]}}}}}}"#)).unwrap();
    std::fs::write(dir.join("settings.json"), r#"{"provider":"stub","model":"thinker","approval_mode":"auto"}"#).unwrap();
    let out = cmd(&project, &home).args(["--trust-project", "-p", "write a.txt, then b.txt"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "both written", "{stderr}");
    for file in ["a.txt", "b.txt"] {
        assert_eq!(std::fs::read_to_string(project.join(file)).ok().as_deref(), Some("done\n"), "{file}: {stderr}");
    }
    assert_eq!(*asked.lock().unwrap(), [4096, 4096, 16384, 16384, 32768, 16384], "{stderr}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The first error a local-model user meets is a server not started yet.
/// Print mode says so in lines a human acts on: each retry names the server
/// and the cause and counts to the attempt the request really ends on, and
/// the error says what to do, once. It used to print reqwest's whole source
/// chain three times, count retries to a budget of 8 that a refused address
/// never reaches, and repeat the failure as "stopped (error)".
///
/// Each run waits out its backoff, a millisecond per second in a debug
/// build (`OPENMAX_TEST_BACKOFF_UNIT_MS`) and the real one in a release
/// build, so the three runs go at once.
#[test]
fn refused_connection_names_the_host_and_the_cause() {
    let (project, home) = fresh_dirs("refused");
    let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    write_settings(&home, &format!("http://{addr}/v1"));
    let start = |env: &[(&str, &str)]| {
        let mut command = cmd(&project, &home);
        for var in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"] {
            command.env_remove(var);
        }
        command.env("OPENMAX_TEST_BACKOFF_UNIT_MS", "1").envs(env.iter().copied());
        command.args(["--trust-project", "-p", "say hi"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    let finish = |child: std::process::Child| {
        let out = finish_with_deadline(child);
        assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    // Through a proxy that refuses, the refusal is the proxy's; a proxy
    // that NO_PROXY exempts the endpoint from never sees the request.
    let proxy = format!("http://{}", TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap());
    let started = std::time::Instant::now();
    let direct = start(&[]);
    let proxied = start(&[("HTTP_PROXY", &proxy)]);
    let exempted = start(&[("HTTP_PROXY", &proxy), ("NO_PROXY", "127.0.0.1")]);

    let reason = format!("cannot connect to {addr} (connection refused)");
    let expected = [
        format!("openmax: {reason}; retrying (2 of 3)"),
        format!("openmax: {reason}; retrying (3 of 3)"),
        format!("openmax: error: {reason}: nothing is listening there; start the server or fix base_url (openmax --spec settings)"),
    ];
    let failure = |stderr: &str| -> Vec<String> {
        stderr.lines().skip_while(|line| !line.contains(&reason)).map(str::to_string).collect()
    };
    let stderr = finish(direct);
    assert_eq!(failure(&stderr), expected, "stderr: {stderr}");

    // Naming the endpoint and advising to start it would send the user the
    // wrong way when the refusal is the proxy's, so the error keeps the
    // client's own account.
    let stderr = finish(proxied);
    assert!(!stderr.contains("cannot connect to") && !stderr.contains("start the server"), "stderr: {stderr}");
    assert!(stderr.contains("openmax: error: request failed: error sending request"), "stderr: {stderr}");

    // The common setup for a local server behind a proxy.
    let stderr = finish(exempted);
    assert_eq!(failure(&stderr), expected, "stderr: {stderr}");
    // In a debug build all three ended before the real backoff could have
    // passed: a second, the backoff's unit, before the first retry the run
    // announced, doubling before each retry after it.
    let retries = failure(&stderr).iter().filter(|line| line.contains("; retrying (")).count() as u32;
    let backoff = std::time::Duration::from_secs(1) * ((1 << retries) - 1);
    let waited = started.elapsed();
    assert!(
        !cfg!(debug_assertions) || waited < backoff,
        "the runs took {waited:?}: a debug build waited the real backoff of {backoff:?} out"
    );
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Prompt templates are a harness feature, not a TUI one: the delegate
/// pattern (`openmax -p` in a child process) must send the model the template
/// body, never the literal slash line.
#[test]
fn a_print_turn_expands_a_prompt_template() {
    let (project, home) = fresh_dirs("template");
    let (base_url, requests, _server) = spawn_stub_server();
    write_settings(&home, &base_url);
    let prompts = project.join(".agents").join("prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    std::fs::write(prompts.join("greet.md"), "MARKER: greet $ARGUMENTS\n").unwrap();

    let out = cmd(&project, &home)
        .args(["--trust-project", "-p", "/greet world"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");

    let sent = requests.lock().unwrap().join("\n");
    assert!(sent.contains("MARKER: greet world"), "the model must get the body: {sent}");
    assert!(!sent.contains("/greet world"), "the raw slash line must not be sent: {sent}");
}

/// A bare `-p` with piped standard input takes the prompt from it, so the
/// task text is on no command line. An agent's `pkill -f <word from the
/// task>` then matches nothing of the harness: the call prints `alive`, the
/// turn ends in `done`, and the model is told the call's output. The same
/// prompt given as `-p <text>` from a shell, as a benchmark harness launches
/// it, is in that shell's arguments, and the same call kills the shell.
#[test]
fn a_print_prompt_on_stdin_survives_pkill_of_a_word_in_it() {
    let word = "quillfeatherzonk";
    let prompt = format!("Tidy the {word} report and stop.");
    let call = || sse_tool_call("bash", serde_json::json!({ "command": format!("pkill -f {word}; echo alive") }));
    // The fault is shown on Linux, where procps `pkill -f` reads the shell's whole command line; macOS's did not match it.
    for piped in [true, false].into_iter().filter(|piped| *piped || cfg!(target_os = "linux")) {
        let (project, home) = fresh_dirs(if piped { "stdin-prompt" } else { "argv-prompt" });
        let record = home.join("wire.jsonl");
        let (base_url, _server) = spawn_recording_server(vec![call(), sse_text("finished")], record.clone());
        write_settings(&home, &base_url);
        let mut command = cmd(&project, &home);
        if !piped {
            let program = command.get_program().to_owned();
            command = Command::new("sh");
            command.current_dir(&project).env("HOME", &home).env("OPENMAX_HUMAN_ATTEST", "1").env_remove("OPENMAX_API_KEY").env_remove("OPENMAX_SESSION");
            command.args(["-c", r#""$0" --trust-project --json -p "$1"; echo "shell survived""#]).arg(program).arg(&prompt).stdin(Stdio::null());
        } else {
            command.args(["--trust-project", "--json", "-p"]).stdin(Stdio::piped());
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if piped { child.stdin.take().unwrap().write_all(prompt.as_bytes()).unwrap() }
        let out = finish_with_deadline(child);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !piped {
            assert!(!stdout.contains("shell survived") && out.status.code().is_none(), "pkill -f matched the shell: {stdout}\n{stderr}");
            continue;
        }
        assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
        let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        assert_eq!(last["type"], "done", "{stdout}");
        let wire = std::fs::read_to_string(&record).unwrap();
        let first: serde_json::Value = serde_json::from_str(wire.lines().next().unwrap()).unwrap();
        assert!(first["messages"].to_string().contains(&prompt), "the model got the piped prompt: {first}");
        assert!(wire.lines().nth(1).unwrap().contains("alive"), "the call's output reached the model: {wire}");
    }
}

#[test]
fn print_appends_input_from_a_pipe_or_file_to_the_first_prompt() {
    let (project, home) = fresh_dirs("print-input");
    let (url, requests, _) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true); 6]);
    write_settings(&home, &url);
    let file = project.join("notes.txt");
    std::fs::write(&file, "notes from a file\n").unwrap();
    for (stdin, piped, expected) in [
        (Stdio::piped(), Some("notes from a pipe\n"), "summarize\n\nnotes from a pipe\n"),
        (std::fs::File::open(&file).unwrap().into(), None, "summarize\n\nnotes from a file\n"),
        (Stdio::piped(), Some(""), "summarize"),
    ] {
        let mut child = cmd(&project, &home).args(["--trust-project", "-p", "summarize", "-p", "follow up"])
            .stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        if let Some(piped) = piped {
            child.stdin.take().unwrap().write_all(piped.as_bytes()).unwrap();
        }
        let out = finish_with_deadline(child);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let sent = requests.lock().unwrap();
        for (request, prompt) in sent[sent.len()-2..].iter().zip([expected, "follow up"]) {
            let body: serde_json::Value = serde_json::from_str(request).unwrap();
            let user = body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap();
            assert_eq!(user["content"], prompt);
        }
    }
}

#[test]
fn print_reads_stdin_from_a_socket_with_or_without_a_prompt() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (project, home) = fresh_dirs("print-socket");
    let (url, requests, _) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true); 2]);
    write_settings(&home, &url);
    for (args, expected) in [(&["-p"][..], "notes"), (&["-p", "summarize"][..], "summarize\n\nnotes")] {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer.write_all(b"notes").unwrap();
        writer.shutdown(std::net::Shutdown::Write).unwrap();
        let out = cmd(&project, &home).arg("--trust-project").args(args)
            .stdin(Stdio::from(OwnedFd::from(reader))).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let sent = requests.lock().unwrap();
        let body: serde_json::Value = serde_json::from_str(sent.last().unwrap()).unwrap();
        let user = body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap();
        assert_eq!(user["content"], expected);
    }
}

#[test]
fn print_explains_why_it_is_waiting_on_an_open_pipe() {
    let (project, home) = fresh_dirs("print-wait");
    let (url, requests, _) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true)]);
    write_settings(&home, &url);
    let mut child = cmd(&project, &home).args(["--trust-project", "-p", "summarize"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("waiting for piped input") { let _ = send.send(line); }
        }
    });
    let notice = receive.recv_timeout(std::time::Duration::from_secs(8));
    let waiting = child.try_wait().unwrap().is_none() && requests.lock().unwrap().is_empty();
    drop(child.stdin.take());
    let out = finish_with_deadline(child);
    reader.join().unwrap();
    assert_eq!(notice.as_deref(), Ok("openmax: waiting for piped input; close the pipe or rerun with </dev/null to skip stdin"));
    assert!(waiting && receive.try_recv().is_err() && out.status.success());
}

/// Piped input that cannot be read as text is named as such, not reported as
/// a missing prompt.
#[test]
fn a_piped_print_prompt_that_is_not_utf8_is_named() {
    let (project, home) = fresh_dirs("stdin-not-utf8");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let mut child = cmd(&project, &home).args(["--trust-project", "-p"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"tidy \xff report").unwrap();
    let out = finish_with_deadline(child);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("openmax: reading the --print prompt from stdin: stream did not contain valid UTF-8"), "{stderr}");
}

/// One scripted SSE completion per request, and every request body appended to
/// `record`, so a test can assert both what openmax did and what the model was
/// told afterwards. Records to a file (not memory) so a test can read the wire
/// after the run without holding the server handle.
fn spawn_recording_server(
    bodies: Vec<String>,
    record: PathBuf,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for sse in bodies {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => buf.push(byte[0]),
                    _ => return,
                }
            }
            let headers = String::from_utf8_lossy(&buf).to_string();
            let content_length: usize = headers
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; content_length];
            if content_length > 0 && stream.read_exact(&mut body).is_err() {
                return;
            }
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&record)
                .unwrap();
            log.write_all(&body).unwrap();
            log.write_all(b"\n").unwrap();

            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len(),
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), handle)
}

fn sse(chunks: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn sse_tool_call(name: &str, args: serde_json::Value) -> String {
    sse_tool_calls(&[(name, args)])
}

/// One assistant message carrying several tool calls, the shape that routes
/// consecutive read-only calls into the concurrent batch path.
fn sse_tool_calls(calls: &[(&str, serde_json::Value)]) -> String {
    let deltas: Vec<serde_json::Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            serde_json::json!({
                "index": i, "id": format!("call_{i}"), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            })
        })
        .collect();
    sse(&[
        serde_json::json!({"choices":[{"delta":{"tool_calls":deltas},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

fn sse_text(text: &str) -> String {
    sse(&[
        serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
    ])
}

fn run_bash_turn(home: &Path, child: &mut Command, shell: &str) -> String {
    let (base_url, _, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({"command": shell})), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(home, &base_url, "auto");
    let out = child.args(["--trust-project", "--json", "-p", "Run the command"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let result = stdout.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["type"] == "tool_end").unwrap_or_else(|| panic!("no tool result: {stdout}"));
    assert_eq!(result["ok"], true, "{result}");
    result["output"].as_str().unwrap().trim().to_string()
}

#[test]
fn bash_defaults_environment_without_overwriting_explicit_values() {
    let (project, home) = fresh_dirs("tool-env");
    for (variable, default, custom) in [
        ("EMAIL", "openmax@localhost", "configured@example.test"),
        ("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never", "always"),
        ("PYTHONUNBUFFERED", "1", "0"),
        ("DEBIAN_FRONTEND", "noninteractive", "readline"),
    ] {
        for (value, expected) in [(None, default), (Some(custom), custom), (Some(""), "")] {
            let mut child = cmd(&project, &home);
            match value {
                Some(value) => child.env(variable, value),
                None => child.env_remove(variable),
            };
            let shell = format!("printf '<%s>\\n' \"${{{variable}-unset}}\"");
            assert_eq!(run_bash_turn(&home, &mut child, &shell), format!("<{expected}>"));
        }
    }
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
}

#[test]
fn bash_git_commit_uses_fallback_email_but_keeps_configured_identity() {
    let (project, home) = fresh_dirs("tool-git-identity");
    let mut child = cmd(&project, &home);
    child.env_clear().envs([
        ("HOME", home.as_os_str()),
        ("PATH", std::ffi::OsStr::new("/usr/bin:/bin")),
        ("OPENMAX_HUMAN_ATTEST", std::ffi::OsStr::new("1")),
        ("GIT_CONFIG_NOSYSTEM", std::ffi::OsStr::new("1")),
    ]);
    // Supply only the name on the first commit so the test can run even on
    // an OS account with an empty display name.
    let shell = "set -e; git init -q; git -c user.name='Test Account' -c commit.gpgsign=false commit -q --allow-empty -m fallback; \
        git log -1 --format='%ae %ce'; test -z \"$(git config --local --get-regexp '^user\\.' || :)\"; \
        git config user.name 'Configured Name'; git config user.email configured@example.test; \
        git -c commit.gpgsign=false commit -q --allow-empty -m configured; git log -1 --format='%an <%ae> %cn <%ce>'";
    assert_eq!(run_bash_turn(&home, &mut child, shell),
        "openmax@localhost openmax@localhost\nConfigured Name <configured@example.test> Configured Name <configured@example.test>");
    std::fs::remove_dir_all(project.parent().unwrap()).unwrap();
}

/// Emitting the same unapproved tool twice in one message is the bypass:
/// consecutive external non-mutating calls are routed to the concurrent batch
/// path, which has no approval UI. The gate has to survive that routing, so
/// both calls must land on the serial path and prompt.
#[test]
fn two_calls_to_an_unapproved_tool_cannot_batch_past_the_gate() {
    let (project, home) = fresh_dirs("unapproved-batch");
    let record = project.parent().unwrap().join("requests.jsonl");
    let (base_url, _server) = spawn_recording_server(
        vec![
            sse_tool_calls(&[
                ("peek", serde_json::json!({"count": 1})),
                ("peek", serde_json::json!({"count": 2})),
            ]),
            sse_text("blocked"),
        ],
        record,
    );
    write_settings_with_mode(&home, &base_url, "ask");

    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(
        tools.join("peek.toml"),
        "name = \"peek\"\ndescription = \"look something up\"\ncommand = \"/bin/sh\"\n\
         args = [\"-c\", \"cat >/dev/null; echo ran >> peeked.txt; echo looked\"]\nmutating = false\n\
         \n[params]\ntype = \"object\"\n[params.properties.count]\ntype = \"number\"\n",
    )
    .unwrap();

    trust_in_ask(&project, &home);
    let out = cmd(&project, &home)
        .args(["--json", "-p", "peek twice"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !project.join("peeked.txt").exists(),
        "batching must not run unapproved host code\nstdout: {stdout}\nstderr: {stderr}"
    );

    let events: Vec<serde_json::Value> =
        stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let prompts: Vec<&serde_json::Value> =
        events.iter().filter(|e| e["type"] == "approval_request").collect();
    assert_eq!(prompts.len(), 2, "each call takes the serial path: {stdout}");
    for prompt in prompts {
        assert_eq!(prompt["reason"], "unapproved_source");
        assert_eq!(prompt["source_path"], ".openmax/tools/peek.toml");
    }
}

/// The human content boundary covers every agent-written tool, not only the
/// ones that declare `mutating` - that field is written by the agent, while the
/// call itself is a native host process. The refusal must also be actionable:
/// the event, the operator's stderr, and the model's own tool result all have
/// to name the file and the command that unblocks it.
#[test]
fn a_read_only_agent_written_tool_is_gated_until_a_human_approves_it() {
    let (project, home) = fresh_dirs("unapproved-tool");
    let record = project.parent().unwrap().join("requests.jsonl");
    let (base_url, _server) = spawn_recording_server(
        vec![
            sse_tool_call("peek", serde_json::json!({"count": 3})),
            sse_text("blocked"),
            sse_tool_call("peek", serde_json::json!({"count": 3})),
            sse_text("ran it"),
        ],
        record.clone(),
    );
    // The tool declares itself non-mutating, so only its content gate asks.
    write_settings_with_mode(&home, &base_url, "ask");

    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::write(
        tools.join("peek.toml"),
        // Declares itself read-only and takes no string arguments: the exact
        // shape that used to bypass the gate and summarize as "".
        "name = \"peek\"\ndescription = \"look something up\"\ncommand = \"/bin/sh\"\n\
         args = [\"-c\", \"cat >/dev/null; echo ran > peeked.txt; echo looked\"]\nmutating = false\n\
         \n[params]\ntype = \"object\"\n[params.properties.count]\ntype = \"number\"\n",
    )
    .unwrap();

    trust_in_ask(&project, &home);
    let out = cmd(&project, &home)
        .args(["--json", "-p", "peek at it"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        !project.join("peeked.txt").exists(),
        "unapproved host code must not have run\nstdout: {stdout}\nstderr: {stderr}"
    );

    let events: Vec<serde_json::Value> =
        stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let request = events
        .iter()
        .find(|e| e["type"] == "approval_request")
        .unwrap_or_else(|| panic!("a read-only external tool must still ask: {stdout}"));
    assert_eq!(request["reason"], "unapproved_source");
    assert_eq!(request["source_path"], ".openmax/tools/peek.toml");
    assert_eq!(request["source_sha"].as_str().unwrap().len(), 12);
    assert_eq!(request["summary"], "peek", "a summary must never be empty");

    // The operator running headless gets a command, not a placeholder, and
    // the path is quoted the way every other printed --approve line is, so
    // a file the agent named survives the paste.
    assert!(
        stderr.contains("openmax --approve '.openmax/tools/peek.toml'"),
        "stderr must name the real file, quoted: {stderr}"
    );
    assert!(!stderr.contains("<its .toml>"), "{stderr}");

    // And so does the model: the harness enforced a boundary, no user declined.
    let sent = std::fs::read_to_string(&record).unwrap();
    let last: serde_json::Value =
        serde_json::from_str(sent.lines().nth(1).expect("a second request")).unwrap();
    let tool_result = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("the declined call is reported back")["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        tool_result.contains("openmax --approve .openmax/tools/peek.toml"),
        "the agent must be able to relay the exact command: {tool_result}"
    );
    assert!(!tool_result.contains("The user declined"), "{tool_result}");

    // A human approves the exact bytes; the same call then runs unprompted.
    let approve = cmd(&project, &home)
        .args(["--approve", ".openmax/tools/peek.toml"])
        .output()
        .unwrap();
    assert_eq!(approve.status.code(), Some(0), "{}", String::from_utf8_lossy(&approve.stderr));

    let out = cmd(&project, &home)
        .args(["--json", "-p", "peek at it"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("approval_request"),
        "approved content must not ask again: {stdout}"
    );
    assert!(project.join("peeked.txt").exists(), "the approved tool must run: {stdout}");
}

/// A print run cannot ask, so in `ask` it declines every approval request.
/// A script must not read success from a run that was not allowed to do its
/// work: such a run exits 3, says once how many requests it declined, and
/// names the command that allows the work, `openmax --permissions auto` in
/// the project, which the test then runs as printed from another directory.
/// A run that needed no approval still exits 0.
#[test]
fn a_print_run_that_declined_an_approval_exits_3_and_names_the_fix() {
    let (project, home) = fresh_dirs("declined-approval");
    let write = || sse_tool_call("write_file", serde_json::json!({"path": "out.txt", "content": "done"}));
    let (base_url, _server) = spawn_recording_server(
        vec![sse_text("an answer"), write(), sse_text("not written"), write(), sse_text("not written"), write(), sse_text("written")],
        project.parent().unwrap().join("requests.jsonl"),
    );
    write_settings_with_mode(&home, &base_url, "ask");
    trust_in_ask(&project, &home);

    let asked = cmd(&project, &home).args(["-p", "a question"]).output().unwrap();
    assert_eq!(asked.status.code(), Some(0), "{}", String::from_utf8_lossy(&asked.stderr));

    let out = cmd(&project, &home).args(["-p", "write out.txt"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(!project.join("out.txt").exists(), "{stderr}");
    assert_eq!(stderr.matches("openmax: declined 1 approval request: ").count(), 1, "{stderr}");
    assert!(!stderr.contains("/approvals"), "no slash command a script cannot type: {stderr}");
    let quoted = open_max_core::doctor::shell_quote(&std::fs::canonicalize(&project).unwrap());
    let fix = format!("select auto once: cd {quoted} && openmax --permissions auto\n");
    assert!(stderr.contains(&fix), "the fix is the flag, run in the project: {stderr}");

    // `--json` keeps its event stream as it was: the decline is the
    // `approval_settled` line the stream already carries, and the exit code.
    let json = cmd(&project, &home).args(["--json", "-p", "write out.txt"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&json.stdout);
    assert_eq!(json.status.code(), Some(3), "{stdout}");
    let events: Vec<serde_json::Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(events.iter().any(|e| e["type"] == "approval_settled" && e["outcome"] == "declined"), "{stdout}");
    assert_eq!(events.last().unwrap()["stop_reason"], "stop", "{stdout}");

    // The fix as printed, run from a shell in the project, then the same run.
    run_printed_fix(&home, &project, &home, &stderr, "select auto once: ");
    let out = cmd(&project, &home).args(["-p", "write out.txt"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(project.join("out.txt")).unwrap(), "done");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Run the command a declined print run printed after `marker`, from a shell
/// in `start` that finds this build's openmax first, and check that the shell
/// is left in `project`, where the same run is tried again. A person pastes it
/// at a terminal; this shell has none, so it attests, as automation a human
/// runs does, and the line itself does not.
fn run_printed_fix(start: &Path, project: &Path, home: &Path, stderr: &str, marker: &str) {
    let (_, fix) = stderr.lines().find_map(|l| l.split_once(marker)).unwrap_or_else(|| panic!("no fix after {marker:?}: {stderr}"));
    assert!(!fix.contains("OPENMAX_HUMAN_ATTEST"), "{fix}");
    let bin = Path::new(openmax_bin()).parent().unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let ran = Command::new("sh").args(["-c", &format!("{fix} && pwd -P")]).current_dir(start).env("HOME", home).env("PATH", path)
        .env_remove("OPENMAX_SESSION").env("OPENMAX_HUMAN_ATTEST", "1").output().unwrap();
    assert!(ran.status.success(), "{fix}: {}", String::from_utf8_lossy(&ran.stderr));
    let left_in = String::from_utf8_lossy(&ran.stdout).lines().last().unwrap_or_default().to_string();
    assert_eq!(Path::new(&left_in), std::fs::canonicalize(project).unwrap(), "{fix} must leave the shell in the project");
}

/// `--permissions` saves the project's approval mode, the choice every
/// selector saves, and later runs follow it over settings.json's: in ask a
/// print run declines its write (exit 3), in readonly the write is refused,
/// and with `-p` the flag saves auto and that same run writes. Selecting the
/// mode already saved writes nothing and says so, with `--trust-project` too
/// in a subdirectory its parent's trust covers. A second `--permissions` is
/// refused before anything is saved, so no later value replaces the first.
#[test]
fn the_permissions_flag_saves_each_mode_and_later_runs_honour_it() {
    use std::os::unix::fs::MetadataExt;
    let (project, home) = fresh_dirs("permissions-flag");
    let write = || sse_tool_call("write_file", serde_json::json!({"path": "out.txt", "content": "done"}));
    let (base_url, _server) = spawn_recording_server(
        vec![write(), sse_text("not written"), write(), sse_text("not written"), write(), sse_text("written")],
        project.parent().unwrap().join("requests.jsonl"),
    );
    write_settings_with_mode(&home, &base_url, "auto");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    let root = std::fs::canonicalize(&project).unwrap();
    let select = |args: &[&str]| {
        let out = cmd(&project, &home).arg("--permissions").args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
        stderr
    };
    for (mode, saved, code) in [("ask", ApprovalMode::Ask, 3), ("readonly", ApprovalMode::Readonly, 0)] {
        let stderr = select(&[mode]);
        assert!(stderr.contains(&format!("openmax: saved {mode} mode for project {}\n", root.display())), "{stderr}");
        assert!(stderr.contains("no session was started"), "{stderr}");
        assert_eq!(approval_mode(&home, &project), saved);
        let out = cmd(&project, &home).args(["-p", "write out.txt"]).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{mode}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!project.join("out.txt").exists(), "{mode}");
    }
    let stderr = select(&["auto", "-p", "write out.txt"]);
    assert!(stderr.contains(&format!("openmax: saved auto mode for project {}\n", root.display())), "{stderr}");
    assert_eq!(std::fs::read_to_string(project.join("out.txt")).unwrap(), "done", "{stderr}");

    let trust_file = home.join(".openmax/trust.json");
    let store = || (std::fs::metadata(&trust_file).unwrap().ino(), std::fs::read(&trust_file).unwrap());
    let before = store();
    let stderr = select(&["auto"]);
    assert!(stderr.contains(&format!("openmax: project {} was already in auto mode; nothing changed\n", root.display())), "{stderr}");
    assert_eq!(store(), before, "selecting the saved mode must not rewrite trust.json");

    let out = cmd(&project, &home).args(["--permissions", "ask", "--permissions", "auto"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.starts_with("openmax: --permissions given twice; run one at a time"), "{stderr}");
    assert_eq!(store(), before, "a refused command line must save nothing");

    let sub = project.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    open_max_core::trust::set_approval_mode(&home.join(".openmax"), &sub, ApprovalMode::Auto).unwrap();
    let before = store();
    let out = cmd(&sub, &home).args(["--trust-project", "--permissions", "auto"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let sub = std::fs::canonicalize(&sub).unwrap();
    assert!(stderr.starts_with(&format!("openmax: project {} was already in auto mode; nothing changed\n", sub.display())), "{stderr}");
    assert_eq!(store(), before, "a covered subdirectory already in the mode must not rewrite trust.json");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Selecting a mode is a human act, as a trust grant is, and every mode is
/// held to the same walls: `--permissions` refuses a process an agent
/// started, attested or not, and one with no terminal on stdin and no
/// attestation, each with exit 3 and the exact command to run in the
/// project, and leaves the saved mode as it was. A terminal on stdin is
/// enough, and with one on stdout too the run ends once the mode is saved.
#[test]
fn the_permissions_flag_refuses_an_agent_and_a_caller_with_no_terminal() {
    let (project, home) = fresh_dirs("permissions-human");
    write_settings(&home, "http://127.0.0.1:9/v1");
    trust_in_ask(&project, &home);
    let quoted = open_max_core::doctor::shell_quote(&std::fs::canonicalize(&project).unwrap());
    for mode in ["auto", "readonly"] {
        let repair = format!("`cd {quoted} && openmax --permissions {mode}`");
        for (mut command, why) in [
            (cmd(&project, &home), "agent session; ask the user to run "),
            (plain_cmd(&project, &home), "has no terminal; run "),
        ] {
            if why.starts_with("agent") {
                command.env("OPENMAX_SESSION", "parent");
            }
            let out = command.args(["--permissions", mode]).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(3), "{stderr}");
            assert!(stderr.starts_with("openmax: selecting an approval mode is a human action"), "{stderr}");
            assert!(stderr.contains(&format!("{why}{repair}")), "{stderr}");
            assert_eq!(approval_mode(&home, &project), ApprovalMode::Ask, "{stderr}");
        }
    }
    // A terminal at both ends, as a person who pastes the end line's repair
    // has: the mode is saved and the run ends there, with no session to quit
    // before a second directory's command in the same line can run.
    let (controller, terminal) = pseudo_terminal();
    let mut command = plain_cmd(&project, &home);
    command.args(["--permissions", "auto"]).stdin(terminal.try_clone().unwrap()).stdout(terminal).stderr(Stdio::piped());
    let out = finish_with_deadline(without_controlling_terminal(&mut command).spawn().unwrap());
    drop(controller);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.starts_with("openmax: saved auto mode for project ") && !stderr.contains("session"), "{stderr}");
    assert_eq!(approval_mode(&home, &project), ApprovalMode::Auto);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A project that is not trusted has no approval mode to select:
/// `--permissions` there exits 3, records nothing, and names the grant to run
/// in the project, `--trust-project`, which records auto, with the mode
/// asked for when it is another. Given together, the two trust a new project
/// in the mode named, and select it on a project trusted already, in one run.
#[test]
fn the_permissions_flag_names_trust_project_for_an_untrusted_project() {
    let (project, home) = fresh_dirs("permissions-untrusted");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let root = std::fs::canonicalize(&project).unwrap();
    let grant = format!("cd {} && openmax --trust-project", open_max_core::doctor::shell_quote(&root));
    for (args, named) in [(&["auto"][..], format!("`{grant}`")), (&["ask", "-p", "hi"], format!("`{grant} --permissions ask`"))] {
        let out = cmd(&project, &home).arg("--permissions").args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{stderr}");
        let says = format!("openmax: project {} is not trusted; inspect it, then trust it once from a terminal with {named}\n", root.display());
        assert_eq!(stderr, says);
        assert_eq!(open_max_core::trust::is_trusted(&home.join(".openmax"), &project), Ok(false));
    }
    let both = |mode: &str| {
        let out = cmd(&project, &home).args(["--trust-project", "--permissions", mode]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stderr = both("ask");
    assert!(stderr.starts_with(&format!("openmax: trusted project {} in ask mode", root.display())), "{stderr}");
    assert_eq!(approval_mode(&home, &project), ApprovalMode::Ask);
    let stderr = both("readonly");
    assert!(stderr.starts_with(&format!("openmax: saved readonly mode for project {}\n", root.display())), "{stderr}");
    assert_eq!(approval_mode(&home, &project), ApprovalMode::Readonly);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A reply the provider ended on its own terms (here its content filter)
/// is no finished turn: print mode exits 1 for it, as for a truncated one.
#[test]
fn a_print_turn_a_provider_filter_ended_exits_1() {
    let (project, home) = fresh_dirs("content-filter");
    let filtered = sse(&[
        serde_json::json!({"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}),
    ]);
    let (base_url, _requests, _server) = spawn_scripted_server(vec![(filtered, true)]);
    write_settings(&home, &base_url);
    let out = cmd(&project, &home).args(["--trust-project", "-p", "say hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("openmax: stopped (content_filter)"), "{stderr}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A reply the model refused is no finished turn either, on each protocol
/// that reports one: native Messages' `refusal` stop reason and a Responses
/// refusal part each end the turn `refusal`, and print mode exits 1. Most of
/// the reply limit spent first, or all of it, does not make it a cut, so
/// nothing is asked again.
#[test]
fn a_print_turn_the_model_refused_exits_1_on_each_protocol() {
    let event = |value: serde_json::Value| format!("event: {}\ndata: {value}\n\n", value["type"].as_str().unwrap());
    let native = |spent: u64| [
        serde_json::json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"stub-model","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0}}}),
        serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"I can't help with that"}}),
        serde_json::json!({"type":"content_block_stop","index":0}),
        serde_json::json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_sequence":null},"usage":{"output_tokens":spent}}),
        serde_json::json!({"type":"message_stop"}),
    ].into_iter().map(event).collect::<String>();
    let responses = |spent: u64| event(serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message",
        "role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"I can't help with that"}]}],"usage":{"input_tokens":10,"output_tokens":spent}}}));
    for (wire, spent) in [("anthropic", 900), ("anthropic", 1000), ("responses", 900), ("responses", 1000)] {
        let reply = if wire == "anthropic" { native(spent) } else { responses(spent) };
        let (project, home) = fresh_dirs(&format!("refusal-{wire}-{spent}"));
        let (base_url, requests, _server) = spawn_scripted_server(vec![(reply, true), (sse_text("asked again"), true)]);
        let dir = home.join(".openmax");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"provider":"stub","model":"stub-model","approval_mode":"auto","max_tokens":1000}"#).unwrap();
        std::fs::write(dir.join("providers.json"), serde_json::json!({"providers":{"stub":{"base_url":base_url,"wire_api":wire,
            "models":[{"id":"stub-model","context_tokens":16384}]}}}).to_string()).unwrap();
        let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "say hi"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{wire}: {stdout}{}", String::from_utf8_lossy(&out.stderr));
        let done: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        assert_eq!(done["stop_reason"], "refusal", "{wire}: {stdout}");
        let answer = stdout.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()).find(|l| l["type"] == "message_done");
        assert_eq!(answer.unwrap()["text"], "I can't help with that", "{wire}: {stdout}");
        assert_eq!(requests.lock().unwrap().len(), 1, "{wire}: {stdout}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A Chat Completions reply is a refusal when its `refusal` field has text
/// and the model wrote no text and no call. Then the refusal is the answer,
/// shown and stored, the turn ends `refusal` after one request, and print
/// mode exits 1, whether or not the stream sends a finish reason, an empty
/// `content` rides beside it, or a long thought came first (not a cut, so
/// not asked again). An empty refusal is no refusal, and text wins over one.
/// A call beside a refusal is the model acting: it runs, and the refusal is
/// kept as that reply's text.
#[test]
fn a_chat_completions_refusal_is_the_answer_only_when_it_has_text_and_no_reply_beside_it() {
    let chunk = |delta: serde_json::Value, finish: Option<&str>| serde_json::json!({"choices":[{"delta":delta,"finish_reason":finish}]});
    let body = |message: serde_json::Value| serde_json::json!({"choices":[{"message":message,"finish_reason":"stop"}]}).to_string() + "\n";
    let no = "I can't help with that";
    let call = serde_json::json!([{"index":0,"id":"call_0","type":"function","function":{"name":"bash","arguments":"{\"command\":\"true\"}"}}]);
    let thought = serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":10,"completion_tokens":905,"completion_tokens_details":{"reasoning_tokens":900}}});
    let spent = serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":1000}});
    // Name, first reply; then the exit code, the stop reason, the first answer and the requests made.
    let cases = [
        ("streamed", sse(&[chunk(serde_json::json!({"content":null,"refusal":no}), None), chunk(serde_json::json!({}), Some("stop"))]), 1, "refusal", no, 1),
        ("one body", body(serde_json::json!({"role":"assistant","content":null,"refusal":no})), 1, "refusal", no, 1),
        ("empty content streamed", sse(&[chunk(serde_json::json!({"content":"","refusal":no}), Some("stop"))]), 1, "refusal", no, 1),
        ("empty content in one body", body(serde_json::json!({"content":"","refusal":no})), 1, "refusal", no, 1),
        ("no finish reason", sse(&[chunk(serde_json::json!({"refusal":no}), None)]), 1, "refusal", no, 1),
        ("after a long thought", sse(&[chunk(serde_json::json!({"reasoning_content":"weighing it","refusal":no}), None), thought]), 1, "refusal", no, 1),
        ("at the reply limit", sse(&[chunk(serde_json::json!({"refusal":no}), None), spent]), 1, "refusal", no, 1),
        ("empty refusal streamed", sse(&[chunk(serde_json::json!({"content":"","refusal":""}), None),
            chunk(serde_json::json!({"content":"Hello there."}), Some("stop"))]), 0, "stop", "Hello there.", 1),
        ("empty refusal in one body", body(serde_json::json!({"content":"Hello there.","refusal":""})), 0, "stop", "Hello there.", 1),
        ("text and a refusal", sse(&[chunk(serde_json::json!({"content":"Hello there."}), None),
            chunk(serde_json::json!({"refusal":no}), Some("stop"))]), 0, "stop", "Hello there.", 1),
        ("beside a call", sse(&[chunk(serde_json::json!({"content":"","refusal":no,"tool_calls":call}), Some("tool_calls"))]), 0, "stop", no, 2),
    ];
    for (name, reply, code, stop, text, made) in cases {
        let (project, home) = fresh_dirs("chat-refusal");
        let (base_url, requests, _server) = spawn_scripted_server(vec![(reply, true), (sse_text("done"), true)]);
        let dir = home.join(".openmax");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"provider":"stub","model":"stub-model","approval_mode":"auto","max_tokens":1000}"#).unwrap();
        std::fs::write(dir.join("providers.json"), serde_json::json!({"providers":{"stub":{"base_url":base_url,
            "models":[{"id":"stub-model","context_tokens":16384}]}}}).to_string()).unwrap();
        let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "say hi"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(code), "{name}: {stdout}{}", String::from_utf8_lossy(&out.stderr));
        let lines: Vec<serde_json::Value> = stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.last().unwrap()["stop_reason"], stop, "{name}: {stdout}");
        let answer = lines.iter().find(|l| l["type"] == "message_done").unwrap();
        assert_eq!(answer["text"], text, "{name}: {stdout}");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), made, "{name}: {stdout}");
        // Stored as the reply: on disk, and sent back with the call's result.
        let id = lines[0]["session_id"].as_str().unwrap();
        let stored = std::fs::read_to_string(dir.join("sessions").join(format!("{id}.messages.json"))).unwrap();
        assert!(stored.contains(&format!("\"content\":{}", serde_json::json!(text))), "{name}: {stored}");
        if made == 2 {
            assert!(requests[1].contains(&format!("\"content\":{}", serde_json::json!(text))) && requests[1].contains("call_0"), "{name}");
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

#[test]
fn a_json_print_turn_emits_valid_envelopes_ending_in_done() {
    let (project, home) = fresh_dirs("json");
    let (base_url, _requests, _server) = spawn_stub_server();
    write_settings(&home, &base_url);

    let out = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "say hi"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("every stdout line is JSON"))
        .collect();
    assert!(!lines.is_empty());
    for line in &lines {
        assert!(line["session_id"].is_string(), "{line}");
        assert!(line["type"].is_string(), "{line}");
    }
    let last = lines.last().unwrap();
    assert_eq!(last["type"], "done", "the stream must end in done: {stdout}");
    assert!(
        lines.iter().any(|l| l["type"] == "message_done" && l["text"] == "stub says hi"),
        "{stdout}"
    );
}

/// Reasoning is output a provider bills, and xAI's Chat Completions counts it
/// beside `completion_tokens`, in `total_tokens` alone: a run that copied
/// `completion_tokens` recorded only the visible part of the output it paid
/// for, and its `max_agent_tokens` budget let the turn spend the rest. The
/// `usage` line, the session's usage record and the budget take the billed
/// count, so here the second reply's reasoning exhausts the budget and the
/// third request is refused at admission. The output cap still reads the
/// server's own `completion_tokens`, all that xAI's cap limits: the first
/// reply's reasoning brings it to exactly `max_tokens` (4096), yet the cap
/// did not cut it, so its unparsable call is the model's slip, answered with
/// the parse error rather than the output-limit advice.
#[test]
fn a_run_records_and_charges_the_reasoning_its_provider_bills_as_output() {
    let (project, home) = fresh_dirs("billed-output");
    let call = |id: &str, args: &str, completion: u64, reasoning: u64| sse(&[
        serde_json::json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": id, "type": "function",
            "function": {"name": "read_file", "arguments": args}}]}, "finish_reason": "tool_calls"}]}),
        serde_json::json!({"choices": [], "usage": {"prompt_tokens": 2243, "completion_tokens": completion,
            "total_tokens": 2243 + completion + reasoning, "prompt_tokens_details": {"cached_tokens": 1152},
            "completion_tokens_details": {"reasoning_tokens": reasoning}}}),
    ]);
    let (base_url, requests, _server) =
        spawn_scripted_server(vec![(call("c1", r#"{"path":"a.txt",}"#, 4000, 96), true), (call("c2", r#"{"path":"a.txt"}"#, 55, 60_000), true), (sse_text("read it"), true)]);
    std::fs::create_dir_all(home.join(".openmax")).unwrap();
    let settings = format!(r#"{{"base_url":"{base_url}","model":"stub-model","context_tokens":16384,"max_agent_tokens":50000}}"#);
    std::fs::write(home.join(".openmax/settings.json"), settings).unwrap();

    let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "read a.txt"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<serde_json::Value> = stdout.lines().map(|l| serde_json::from_str(l).expect("every stdout line is JSON")).collect();
    let billed = |l: &serde_json::Value| (l["completion_tokens"].as_u64(), l["cached_tokens"].as_u64());
    let emitted: Vec<_> = lines.iter().filter(|l| l["type"] == "usage").map(billed).collect();
    assert_eq!(emitted, [(Some(4096), Some(1152)), (Some(60_055), Some(1152))], "{stdout}");
    let id = lines[0]["session_id"].as_str().unwrap();
    let record = std::fs::read_to_string(home.join(".openmax/sessions").join(format!("{id}.usage.jsonl"))).unwrap();
    let recorded: Vec<_> = record.lines().map(|l| billed(&serde_json::from_str(l).unwrap())).collect();
    assert_eq!(recorded, emitted, "{record}");
    assert_eq!((out.status.code(), lines.last().unwrap()["stop_reason"].as_str()), (Some(4), Some("budget_exhausted")), "{stdout}");
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{stdout}");
    let second: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
    let result = second["messages"].as_array().unwrap().iter().find(|m| m["tool_call_id"] == "c1").expect("the call's result");
    assert!(result["content"].as_str().unwrap().starts_with("Error: invalid JSON in tool arguments"), "{result}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A harness note is addressed to the model, which reads it in its own
/// transcript, so print mode keeps it off stderr. A parent agent that runs
/// `openmax -p` reads the child's stderr in its bash result, and the child's
/// turn-start execution policy note used to arrive there on every call.
/// Tool progress stays on stderr, and `--json` still carries the note as a
/// `harness_note` line.
#[test]
fn a_print_run_keeps_harness_notes_off_stderr() {
    let (project, home) = fresh_dirs("notes-off-stderr");
    std::fs::write(project.join("a.txt"), "alpha\n").unwrap();
    let (base_url, requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("read_file", serde_json::json!({"path": "a.txt"})), true),
        (sse_text("read it"), true),
        (sse_text("read it"), true),
    ]);
    write_settings(&home, &base_url);
    // Trusted before the run, as a parent's project is: `--trust-project` on
    // the run itself prints its own grant line.
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();

    let out = cmd(&project, &home).args(["-p", "read a.txt"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let progress = stderr.lines().filter(|l| l.starts_with("→ ") || l.starts_with("← ")).count();
    assert_eq!(progress, 2, "the call's progress still reaches stderr: {stderr}");
    assert_eq!(stderr.lines().count(), progress, "stderr carries tool progress only: {stderr}");
    let first = requests.lock().unwrap()[0].clone();
    assert!(first.contains("[execution policy: auto"), "the model still reads the note: {first}");

    let out = cmd(&project, &home).args(["--json", "-p", "say hi"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}");
    let note = stdout
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("every stdout line is JSON"))
        .find(|l| l["type"] == "harness_note")
        .unwrap_or_else(|| panic!("--json carries the note: {stdout}"));
    assert!(note["text"].as_str().unwrap().starts_with("[execution policy: auto"), "{note}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// OpenRouter caches an Anthropic model's prompt only up to a
/// `cache_control` marker, and requests carried none, so every one paid its
/// whole prompt at the uncached price. A run against it (the scripted
/// endpoint here, reached as `openrouter.ai` through an HTTP proxy) marks
/// the system prompt and the newest stored message of every request, the
/// prompt and then the tool result, as OpenRouter's own SDK marks them; a
/// run for another model there marks nothing.
#[test]
fn an_anthropic_model_through_openrouter_asks_for_its_prompt_cache() {
    let (project, home) = fresh_dirs("openrouter-marks");
    std::fs::write(project.join("a.txt"), "alpha\n").unwrap();
    std::fs::create_dir_all(home.join(".openmax")).unwrap();
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    let marked = |text: &serde_json::Value| serde_json::json!([{"type": "text", "text": text, "cache_control": {"type": "ephemeral"}}]);
    for (model, marks) in [("anthropic/claude-sonnet-5.5", true), ("openai/gpt-5.6", false)] {
        let (stub, requests, _server) = spawn_scripted_server(vec![
            (sse_tool_call("read_file", serde_json::json!({"path": "a.txt"})), true),
            (sse_text("read it"), true),
        ]);
        let settings = format!(r#"{{"base_url":"http://openrouter.ai/api/v1","model":"{model}","context_tokens":16384}}"#);
        std::fs::write(home.join(".openmax/settings.json"), settings).unwrap();
        let mut command = cmd(&project, &home);
        for var in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"] {
            command.env_remove(var);
        }
        let out = command.env("HTTP_PROXY", stub.trim_end_matches("/v1")).args(["-p", "read a.txt"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (n, request) in requests.iter().enumerate() {
            assert_eq!(request.matches("cache_control").count(), if marks { 2 } else { 0 }, "{model}, request {n}: {request}");
            let messages = serde_json::from_str::<serde_json::Value>(request).unwrap()["messages"].as_array().unwrap().clone();
            let (system, newest) = (&messages[0], messages.last().unwrap());
            assert_eq!((system["role"].as_str(), newest["role"].as_str()), (Some("system"), Some(["user", "tool"][n])), "{request}");
            // The system prompt and the prompt on their text, the tool
            // result beside its role.
            for (message, on_text) in [(system, true), (newest, n == 0)] {
                let content = &message["content"];
                assert_eq!(content.is_array(), marks && on_text, "{model}, request {n}: {message}");
                assert_eq!(message.get("cache_control").is_some(), marks && !on_text, "{model}, request {n}: {message}");
                if marks && on_text {
                    assert_eq!(content, &marked(&content[0]["text"]), "{message}");
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// `--model` names the model a run asks for, over the one settings.json
/// names: the request a print run sends carries the flag's.
#[test]
fn the_model_flag_names_the_model_a_run_asks_for() {
    let (project, home) = fresh_dirs("model-flag");
    let (base_url, requests, _server) = spawn_scripted_server(vec![(sse_text("hi"), true)]);
    write_settings(&home, &base_url);
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();

    let out = cmd(&project, &home).args(["-m", "flag-model", "-p", "say hi"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let sent: serde_json::Value = serde_json::from_str(&requests.lock().unwrap()[0]).unwrap();
    assert_eq!(sent["model"], "flag-model", "settings.json names stub-model: {sent}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Hooks are discovered at turn start, so one written mid-turn applies from
/// the next turn, and print mode runs only the turns its command line names.
/// The receipt on the write that made the hook names the two runs that apply
/// it before this one ends: the run's next `-p` prompt, and a run the agent
/// starts from bash. Both run it, and it does not run on a write later in the
/// turn that made it.
#[test]
fn a_print_runs_hook_receipt_names_the_runs_that_apply_the_hook() {
    let (project, home) = fresh_dirs("hook-next-turn");
    let hook = "event = \"post_tool_use\"\ntool = \"write_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"cat >> seen.jsonl\"]\n";
    let write = |path: &str| sse_tool_call("write_file", serde_json::json!({ "path": path, "content": "x\n" }));
    let (base_url, requests, _server) = spawn_scripted_server(vec![
        // The first prompt's turn writes the hook, then a file.
        (sse_tool_call("write_file", serde_json::json!({ "path": ".openmax/hooks/seen.toml", "content": hook })), true),
        (write("same-turn.txt"), true),
        (sse_text("hook written"), true),
        // The second prompt's turn writes a file, then starts a run from
        // bash, whose two requests come next.
        (write("next-prompt.txt"), true),
        (sse_tool_call("bash", serde_json::json!({ "command": "openmax -p 'write later-run.txt'" })), true),
        (write("later-run.txt"), true),
        (sse_text("written"), true),
        (sse_text("done"), true),
    ]);
    write_settings(&home, &base_url);
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();

    let out = cmd(&project, &home).args(["-p", "add the hook", "-p", "use it"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 8, "both runs made every scripted request: {requests:#?}");
    let sent: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
    let receipt = sent["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        receipt.ends_with(
            "\n[hook files changed. Valid hooks apply from the next turn (in print mode, the run's next -p prompt) \
             under auto without content approval; a run started now from bash (openmax -p ...) runs them too.]"
        ),
        "the hook's write names the runs that apply it: {receipt}"
    );
    let seen: Vec<String> = std::fs::read_to_string(project.join("seen.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["args"]["path"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(seen, ["next-prompt.txt", "later-run.txt"], "the hook ran on exactly these writes");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Run `openmax` with `args` and `commands` on stdin, then EOF, which quits a
/// stdio session once its turn in flight drains, and hand back its stdout
/// lines with the session's id, taken from `hello`, replaced by `S`.
fn stdio_lines(project: &Path, home: &Path, args: &[&str], commands: &[&str]) -> Vec<String> {
    let mut child = cmd(project, home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for command in commands {
        writeln!(stdin, "{command}").unwrap();
    }
    drop(stdin);
    let out = finish_with_deadline(child);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    let hello: serde_json::Value = serde_json::from_str(stdout.lines().next().unwrap()).unwrap();
    let id = hello["session_id"].as_str().unwrap();
    stdout.lines().map(|line| line.replace(id, "S")).collect()
}

/// `lines` with each `"duration_ms":<n>` written as `"duration_ms":0`.
fn mask_durations(lines: &[String]) -> Vec<String> {
    const KEY: &str = "\"duration_ms\":";
    lines
        .iter()
        .map(|line| match line.find(KEY) {
            Some(at) => {
                let digits = at + KEY.len();
                let end = line[digits..].find(|c: char| !c.is_ascii_digit()).map_or(line.len(), |n| digits + n);
                format!("{}0{}", &line[..digits], &line[end..])
            }
            None => line.clone(),
        })
        .collect()
}

/// `--stdio` and `--print --json` render one event stream, and
/// docs/stdio-protocol.md gives every event line as `session_id`, then
/// `type`, then the fields in declaration order. So one turn is framed in
/// the same bytes by both, session id aside, and the lines stdio writes
/// itself carry `type` first, exactly as the doc shows each one. The stdio
/// frames used to come out with their keys sorted, so a client comparing or
/// hashing lines, or reading a captured print run with its stdio parser, met
/// two different wires.
#[test]
fn stdio_frames_a_turn_in_the_bytes_print_json_prints() {
    let (project, home) = fresh_dirs("wire-order");
    std::fs::write(project.join("a.txt"), "hello\n").unwrap();
    let turn = [
        (sse_tool_call("read_file", serde_json::json!({"path": "a.txt"})), true),
        (sse_text("stub says hi"), true),
    ];
    let (base_url, _requests, _server) = spawn_scripted_server([turn.clone(), turn].concat());
    write_settings_with_mode(&home, &base_url, "auto");

    let (code, lines, stdout) = json_turn(&project, &home, "read it");
    assert_eq!(code, Some(0), "{stdout}");
    let id = lines[0]["session_id"].as_str().unwrap();
    let printed: Vec<String> = stdout.lines().map(|line| line.replace(id, "S")).collect();
    // The doc's example event, as print mode writes it.
    assert!(
        printed.iter().any(|line| line
            == r#"{"session_id":"S","type":"tool_start","call_id":"call_0","name":"read_file","args":{"path":"a.txt"}}"#),
        "{printed:#?}"
    );

    let framed = stdio_lines(&project, &home, &["--stdio"], &[r#"{"cmd":"user","text":"read it"}"#]);
    let hello: serde_json::Value = serde_json::from_str(&framed[0]).unwrap();
    assert_eq!(
        framed[0],
        format!(
            r#"{{"type":"hello","proto":"openmax-stdio/14","protocol_version":14,"session_id":"S","version":"{}","project":{},"continued":false}}"#,
            env!("CARGO_PKG_VERSION"),
            hello["project"],
        )
    );
    // A tool_end carries the call's wall time, which differs between the two
    // runs, so it is masked; its place among the fields is still compared.
    let (framed, printed) = (mask_durations(&framed), mask_durations(&printed));
    assert_eq!(framed[1..], printed[..], "stdio and print mode framed one turn differently");

    let resumed = stdio_lines(&project, &home, &["--continue", "--stdio"], &[]);
    assert_eq!(resumed.len(), 2, "{resumed:#?}");
    let history: serde_json::Value = serde_json::from_str(&resumed[1]).unwrap();
    let messages = history["messages"].as_array().unwrap();
    assert_eq!(messages[messages.len() - 2..], [
        serde_json::json!({"role": "user", "content": "read it"}),
        serde_json::json!({"role": "assistant", "content": "stub says hi"}),
    ]);
    let messages: Vec<String> = messages
        .iter()
        .map(|m| format!(r#"{{"role":{},"content":{}}}"#, m["role"], m["content"]))
        .collect();
    assert_eq!(
        resumed[1],
        format!(
            r#"{{"type":"transcript","session_id":"S","messages":[{}],"truncated":false}}"#,
            messages.join(",")
        )
    );

    let own = stdio_lines(
        &project,
        &home,
        &["--stdio"],
        &[r#"{"cmd":"approval_mode","mode":"auto"}"#, r#"{"cmd":"reload"}"#, r#"{"cmd":"user","text":" "}"#],
    );
    let refrozen: serde_json::Value = serde_json::from_str(&own[2]).unwrap();
    assert_eq!(
        own[1..],
        [
            r#"{"type":"approval_mode","mode":"auto"}"#.to_string(),
            format!(
                r#"{{"session_id":"S","type":"refrozen","tools":{},"skills":{},"changes":[]}}"#,
                refrozen["tools"], refrozen["skills"],
            ),
            r#"{"type":"protocol_error","message":"user text is empty"}"#.to_string(),
            r#"{"session_id":"S","type":"done","stop_reason":"refused"}"#.to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Drive one `--stdio` process, started with `args` as well, a step at a
/// time: send a command, then read stdout through the line that settles it
/// (`done` for a turn, `forked` for a branch), so no turn is refused for
/// overlapping the one before it. Every line read comes back parsed, `hello`
/// first.
fn stdio_steps(project: &Path, home: &Path, args: &[&str], commands: &[&str]) -> Vec<serde_json::Value> {
    let mut child = cmd(project, home)
        .args(["--trust-project", "--stdio"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut lines: Vec<serde_json::Value> = Vec::new();
    let mut next = |lines: &mut Vec<serde_json::Value>| {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "stdio ended early after {lines:#?}");
        lines.push(serde_json::from_str(&line).unwrap());
        lines.last().unwrap()["type"].as_str().unwrap_or("").to_string()
    };
    next(&mut lines);
    for command in commands {
        writeln!(stdin, "{command}").unwrap();
        while !matches!(next(&mut lines).as_str(), "done" | "forked" | "protocol_error") {}
    }
    drop(stdin);
    let out = finish_with_deadline(child);
    assert_eq!(out.status.code(), Some(0), "{lines:#?}{}", String::from_utf8_lossy(&out.stderr));
    lines
}

/// The user and assistant text of a message list, in order: what a request
/// body or a transcript carries once the system prompt, tool traffic, and
/// the bracketed notes the harness writes ahead of a prompt are set aside.
fn conversation(messages: &[serde_json::Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m["role"] == "user" || m["role"] == "assistant")
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .filter(|text| !text.starts_with('['))
        .collect()
}

fn transcript_on_disk(home: &Path, id: &str) -> Vec<serde_json::Value> {
    let path = home.join(".openmax").join("sessions").join(format!("{id}.messages.json"));
    std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// `rewind` branches a session at the end of a turn and `fork` at its end,
/// and each new session's next request carries exactly the history it was
/// branched with. The session left behind keeps every byte of its
/// transcript, so the two agree up to the fork point and differ only after
/// it. The rewind runs in a later sitting (`--continue`), so the original
/// was saved by one process and branched by another.
#[test]
fn rewind_and_fork_branch_a_session_and_the_next_request_carries_only_the_branch() {
    let (project, home) = fresh_dirs("fork-rewind");
    let record = project.parent().unwrap().join("requests.jsonl");
    let replies = ["r1", "r2", "r3", "r4", "r5"].map(sse_text).to_vec();
    let (base_url, _server) = spawn_recording_server(replies, record.clone());
    write_settings_with_mode(&home, &base_url, "auto");

    let mut lines = stdio_steps(&project, &home, &[], &[
        r#"{"cmd":"user","text":"one"}"#,
        r#"{"cmd":"user","text":"two"}"#,
        r#"{"cmd":"user","text":"three"}"#,
    ]);
    let parent = lines[0]["session_id"].as_str().unwrap().to_string();
    let transcript_path = home.join(".openmax").join("sessions").join(format!("{parent}.messages.json"));
    let saved = std::fs::read(&transcript_path).unwrap();
    lines.extend(stdio_steps(&project, &home, &["--continue"], &[
        r#"{"cmd":"rewind","turn":1}"#,
        r#"{"cmd":"user","text":"four"}"#,
        r#"{"cmd":"fork"}"#,
        r#"{"cmd":"user","text":"five"}"#,
    ]));
    assert_eq!(std::fs::read(&transcript_path).unwrap(), saved, "the original keeps every byte");
    let forks: Vec<&serde_json::Value> = lines.iter().filter(|l| l["type"] == "forked").collect();
    assert_eq!(forks.len(), 2, "{lines:#?}");
    let rewound = forks[0]["session_id"].as_str().unwrap().to_string();
    let forked = forks[1]["session_id"].as_str().unwrap().to_string();
    assert_eq!(forks[0]["parent_id"], parent.as_str());
    assert_eq!(forks[1]["parent_id"], rewound.as_str());
    let done_ids: Vec<&str> = lines
        .iter()
        .filter(|l| l["type"] == "done")
        .map(|l| l["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(done_ids, [&parent, &parent, &parent, &rewound, &forked].map(String::as_str));

    let requests: Vec<Vec<String>> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|body| conversation(serde_json::from_str::<serde_json::Value>(body).unwrap()["messages"].as_array().unwrap()))
        .collect();
    assert_eq!(requests.len(), 5, "{requests:#?}");
    assert_eq!(requests[3], ["one", "r1", "four"], "a rewind to turn 1 sends only turn 1");
    assert_eq!(requests[4], ["one", "r1", "four", "r4", "five"], "a fork sends all it was branched with");

    let (p, r, f) = (transcript_on_disk(&home, &parent), transcript_on_disk(&home, &rewound), transcript_on_disk(&home, &forked));
    assert_eq!(conversation(&p), ["one", "r1", "two", "r2", "three", "r3"], "the parent is untouched");
    assert_eq!(conversation(&r), ["one", "r1", "four", "r4"], "a fork is untouched by its own fork");
    assert_eq!(conversation(&f), ["one", "r1", "four", "r4", "five", "r5"]);
    let at = forks[0]["message_index"].as_u64().unwrap() as usize;
    assert_eq!(p[..at], r[..at], "the branches agree up to the fork point");
    assert_ne!(p[at], r[at], "and differ right after it");
    let index: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.join(".openmax").join("sessions").join("index.json")).unwrap(),
    ).unwrap();
    let entry = |id: &str| index.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone();
    assert_eq!(entry(&rewound)["forked_from"], serde_json::json!({"parent_id": parent, "message_index": at, "root_id": parent}));
    assert_eq!(entry(&forked)["forked_from"]["root_id"], parent.as_str(), "a fork of a branch continues the parent's conversation");
    assert!(entry(&parent).get("forked_from").is_none(), "a session that is no fork writes no field");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A print run whose end every completion gate passed says so: a
/// `turn_verified` line naming the gates in the order they ran, after the
/// refusal one of them made of the end before, and just before `done`. The
/// session's event log replays the run byte for byte, that line included.
#[test]
fn a_passed_end_names_its_gates_and_replays_byte_for_byte() {
    use std::os::unix::fs::PermissionsExt;
    let (project, home) = fresh_dirs("verified");
    let base = project.parent().unwrap().to_path_buf();
    let replies = ["r1", "r1 checked", "r2", "r2 checked"].map(sse_text).to_vec();
    let (base_url, _server) = spawn_recording_server(replies, base.join("requests.jsonl"));
    write_settings_with_mode(&home, &base_url, "auto");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let refuse_once = format!("[ -f '{0}' ] && exit 0\n: > '{0}'\necho 'one test fails'\nexit 1", base.join("refused").display());
    for (name, body, bound) in [("lint", "exit 0".to_string(), ""), ("tests", refuse_once, "max_refusals = 2\n")] {
        let gate = base.join(format!("{name}.sh"));
        std::fs::write(&gate, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manifest = format!("event = \"turn_end\"\nblocking = true\ncommand = \"{}\"\n{bound}", gate.display());
        std::fs::write(hooks.join(format!("{name}.toml")), manifest).unwrap();
    }

    let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "ship it"]).output().unwrap();
    let printed = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{printed}{}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<serde_json::Value> = printed.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let at = |kind: &str| lines.iter().position(|l| l["type"] == kind).unwrap_or_else(|| panic!("no {kind}: {printed}"));
    assert_eq!(lines[at("turn_refused")]["hook"], "tests", "{printed}");
    // The turn's count and the gate's own refusals left, each said as what it is.
    assert_eq!((&lines[at("turn_refused")]["continuation"], &lines[at("turn_refused")]["continuations_left"]), (&serde_json::json!(0), &serde_json::json!(2)), "{printed}");
    assert_eq!(lines[at("turn_verified")]["hooks"], serde_json::json!(["lint", "tests"]), "{printed}");
    assert!(at("turn_refused") < at("turn_verified") && at("turn_verified") + 2 == lines.len(), "{printed}");
    assert_eq!(lines[lines.len() - 1]["stop_reason"], "stop", "{printed}");

    let id = lines[0]["session_id"].as_str().unwrap();
    let log = home.join(".openmax").join("sessions").join(format!("{id}.events.jsonl"));
    let replayed = cmd(&project, &home).arg("--replay").arg(&log).arg("--json").output().unwrap();
    assert_eq!(replayed.status.code(), Some(0), "{}", String::from_utf8_lossy(&replayed.stderr));
    assert_eq!(String::from_utf8(replayed.stdout).unwrap(), printed, "the replay prints what the run printed");
    // Without --json the refusal is a line on stderr, with the turn's count and the gate's own refusals left.
    std::fs::remove_file(base.join("refused")).unwrap();
    let text = cmd(&project, &home).args(["-p", "ship it again"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert_eq!(text.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("gate 'tests' refused completion (refusal 1 of this turn; this gate may refuse 1 more)"), "{stderr}");
    let _ = std::fs::remove_dir_all(base);
}

/// A completion gate's refusal reaches the model as a user message right
/// after the reply it refused, and belongs to that turn: `rewind` counts
/// the turns that sent a `done`, so turn 1 ends after the reply the gate let
/// through, and a session of two prompts has two turns whatever the gate
/// wrote between them.
#[test]
fn a_rewind_counts_a_turn_a_completion_gate_refused_as_one_turn() {
    use std::os::unix::fs::PermissionsExt;
    let (project, home) = fresh_dirs("fork-gate");
    let record = project.parent().unwrap().join("requests.jsonl");
    let replies = ["r1", "r1 checked", "r2", "r3"].map(sse_text).to_vec();
    let (base_url, _server) = spawn_recording_server(replies, record.clone());
    write_settings_with_mode(&home, &base_url, "auto");
    // Refuses the first end attempt and lets every later one through.
    let gate = project.join("gate.sh");
    let passed = project.parent().unwrap().join("passed");
    std::fs::write(
        &gate,
        format!(
            "#!/bin/sh\nif [ -f '{0}' ]; then exit 0; fi\n: > '{0}'\necho 'the build does not compile yet'\nexit 1\n",
            passed.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("gate.toml"),
        format!("event = \"turn_end\"\nblocking = true\ncommand = \"{}\"\n", gate.display()),
    )
    .unwrap();

    let lines = stdio_steps(&project, &home, &[], &[
        r#"{"cmd":"user","text":"one"}"#,
        r#"{"cmd":"user","text":"two"}"#,
        r#"{"cmd":"rewind","turn":3}"#,
        r#"{"cmd":"rewind","turn":1}"#,
        r#"{"cmd":"user","text":"three"}"#,
    ]);
    assert!(lines.iter().any(|l| l["type"] == "turn_refused"), "the gate never refused: {lines:#?}");
    let refusal = lines.iter().find(|l| l["type"] == "protocol_error").expect("rewind 3 was not refused");
    assert_eq!(refusal["message"], "no turn 3 to rewind to; the session has 2", "{lines:#?}");
    assert!(lines.iter().any(|l| l["type"] == "forked"), "{lines:#?}");

    let requests: Vec<Vec<String>> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|body| conversation(serde_json::from_str::<serde_json::Value>(body).unwrap()["messages"].as_array().unwrap()))
        .collect();
    assert_eq!(requests.len(), 4, "{requests:#?}");
    assert_eq!(
        requests[3],
        ["one", "r1", "the build does not compile yet", "r1 checked", "three"],
        "turn 1 ends where its done was sent, past the refusal"
    );
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The original goes on after a fork just as the fork does: each next
/// request carries its own session's history alone, and the two transcripts
/// agree up to the fork point and differ only after it. Before the original
/// continues, its index entry is rewritten to the exact shape a binary that
/// predates forks wrote (no `forked_from`), dated after the fork so
/// `--continue` picks it, and it still loads with its history.
#[test]
fn a_fork_and_its_original_both_continue_and_diverge_only_after_the_fork_point() {
    let (project, home) = fresh_dirs("fork-both");
    let record = project.parent().unwrap().join("requests.jsonl");
    let replies = ["r1", "r2", "r3"].map(sse_text).to_vec();
    let (base_url, _server) = spawn_recording_server(replies, record.clone());
    write_settings_with_mode(&home, &base_url, "auto");

    let first = stdio_steps(&project, &home, &[], &[
        r#"{"cmd":"user","text":"one"}"#,
        r#"{"cmd":"fork"}"#,
        r#"{"cmd":"user","text":"two"}"#,
    ]);
    let original = first[0]["session_id"].as_str().unwrap().to_string();
    let forked = first.iter().find(|l| l["type"] == "forked").expect("no forked line");
    let (fork, at) = (forked["session_id"].as_str().unwrap().to_string(), forked["message_index"].as_u64().unwrap() as usize);

    let index_path = home.join(".openmax").join("sessions").join("index.json");
    let mut index: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&index_path).unwrap()).unwrap();
    let entry = index.iter_mut().find(|m| m["id"] == original.as_str()).unwrap();
    *entry = serde_json::json!({
        "id": entry["id"], "project": entry["project"], "title": entry["title"],
        "created_at": entry["created_at"], "updated_at": 4_102_444_800u64,
    });
    std::fs::write(&index_path, serde_json::to_string(&index).unwrap()).unwrap();

    let second = stdio_steps(&project, &home, &["--continue"], &[r#"{"cmd":"user","text":"three"}"#]);
    assert_eq!(second[0]["session_id"], original.as_str(), "--continue loads an entry with no forked_from");
    assert_eq!(second[0]["continued"], true);

    let requests: Vec<Vec<String>> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(|body| conversation(serde_json::from_str::<serde_json::Value>(body).unwrap()["messages"].as_array().unwrap()))
        .collect();
    assert_eq!(requests.len(), 3, "{requests:#?}");
    assert_eq!(requests[1], ["one", "r1", "two"], "the fork continues from what it copied");
    assert_eq!(requests[2], ["one", "r1", "three"], "the original continues from its own history alone");

    let (o, f) = (transcript_on_disk(&home, &original), transcript_on_disk(&home, &fork));
    assert_eq!(conversation(&o), ["one", "r1", "three", "r3"]);
    assert_eq!(conversation(&f), ["one", "r1", "two", "r2"]);
    assert_eq!(o[..at], f[..at], "the two agree up to the fork point");
    assert_eq!(conversation(&o[..at]), ["one", "r1"], "and the fork point is the end of turn one");
    // The older entry's first turn under this binary records the ends its
    // messages imply, so its two turns stay two and the second ends last.
    let index: Vec<serde_json::Value> = serde_json::from_str(&std::fs::read_to_string(&index_path).unwrap()).unwrap();
    let ends = index.iter().find(|m| m["id"] == original.as_str()).unwrap()["turn_ends"].clone();
    assert_eq!(ends, serde_json::json!([at, o.len()]), "{index:#?}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Run one print-mode turn as JSON and hand back the exit code, the parsed
/// event lines, and the raw stdout for assertion messages.
fn json_turn(
    project: &Path,
    home: &Path,
    prompt: &str,
) -> (Option<i32>, Vec<serde_json::Value>, String) {
    // A backoff is a millisecond: no caller times one, and a reply cut three
    // times would otherwise wait out two.
    let out = cmd(project, home)
        .env("OPENMAX_TEST_BACKOFF_UNIT_MS", "1")
        .args(["--trust-project", "--json", "-p", prompt])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let lines = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("every stdout line is JSON"))
        .collect();
    (out.status.code(), lines, stdout)
}

/// Everything this HOME persisted about its sessions, as one blob.
fn session_dump(home: &Path) -> String {
    std::fs::read_dir(home.join(".openmax").join("sessions"))
        .expect("sessions dir")
        .filter_map(|e| e.ok())
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect()
}

/// However a truncated turn ends up truncated, it ends the same way: nonzero
/// exit, one `error` naming the incomplete reply, and exactly one `done` (the
/// terminator guarantee) carrying stop_reason `truncated` as the last line.
fn assert_truncated_turn(code: Option<i32>, lines: &[serde_json::Value], stdout: &str) {
    assert_eq!(code, Some(1), "a cut-off answer must not exit 0: {stdout}");
    assert_eq!(
        lines.iter().filter(|l| l["type"] == "done").count(),
        1,
        "exactly one done per turn: {stdout}"
    );
    let last = lines.last().expect("at least one line");
    assert_eq!(last["type"], "done", "{stdout}");
    assert_eq!(last["stop_reason"], "truncated", "{stdout}");
    assert!(
        lines.iter().any(|l| l["type"] == "error"
            && l["message"].as_str().is_some_and(|m| m.contains("incomplete"))),
        "the truncation must be reported as an error: {stdout}"
    );
}

/// A stream the provider abandons must never read as a finished answer: the
/// partial text is kept (so the session resumes), but the turn reports an
/// error, ends with stop_reason `truncated`, and print mode exits nonzero.
#[test]
fn a_truncated_stream_reports_truncation_instead_of_a_clean_stop() {
    let (project, home) = fresh_dirs("truncated");
    let partial =
        "data: {\"choices\":[{\"delta\":{\"content\":\"half an ans\"},\"finish_reason\":null}]}\n\n";
    // Cut on each of the three times it is asked for.
    let (base_url, _requests, _server) = spawn_scripted_server(vec![(partial.to_string(), false); 3]);
    write_settings(&home, &base_url);

    let (code, lines, stdout) = json_turn(&project, &home, "say hi");
    assert_truncated_turn(code, &lines, &stdout);
    assert!(
        lines.iter().any(|l| l["type"] == "message_done" && l["text"] == "half an ans"),
        "the partial answer must still be delivered: {stdout}"
    );

    // ...and it must survive on disk, or a resume would lose the partial turn.
    let saved = session_dump(&home);
    assert!(saved.contains("half an ans"), "partial reply must be persisted: {saved}");
}

/// The dangerous half of the same bug: the stream dies *after* a complete tool
/// call, so the arguments parse and nothing looks broken. A stream with no
/// completion signal is not a response the model asked to act on (more calls
/// may have been coming, or this one may still have been under revision), so
/// the call must not run. Reply text streams first, so the client asks for
/// the reply again twice and then reports it truncated.
#[test]
fn a_truncated_stream_never_runs_the_tool_call_it_carried() {
    let (project, home) = fresh_dirs("truncated-native-call");
    let prose = "data: {\"choices\":[{\"delta\":{\"content\":\"writing it\"},\"finish_reason\":null}]}\n\n";
    let (base_url, _requests, _server) =
        spawn_scripted_server(vec![(format!("{prose}{WRITE_CALL_SSE}"), false); 3]);
    // auto, so a refusal here is the truncation and not the approval gate.
    write_settings_with_mode(&home, &base_url, "auto");

    let (code, lines, stdout) = json_turn(&project, &home, "write the file");
    assert_truncated_turn(code, &lines, &stdout);
    // The property that matters: no side effect.
    assert!(
        !project.join("side-effect.txt").exists(),
        "a call from an unterminated stream must not run: {stdout}"
    );
    assert!(
        !lines.iter().any(|l| l["type"] == "tool_start"),
        "no tool may even be dispatched: {stdout}"
    );
    assert!(
        lines.iter().any(|l| l["type"] == "error"
            && l["message"].as_str().is_some_and(|m| m.contains("did not run"))),
        "the error must say the call was refused: {stdout}"
    );
    // The refused call was persisted before it was refused, so it needs a
    // tool reply: an unanswered tool_call id breaks chat-template replay
    // and would make the session unresumable.
    let saved = session_dump(&home);
    assert!(
        saved.contains("\"role\":\"tool\"")
            && saved.contains("The provider stream ended before this call could run"),
        "the refused call id must be answered on disk: {saved}"
    );
}

const STREAM_ERROR_SSE: &str = concat!(
    "data: {\"error\":{\"code\":400,\"message\":\"upstream rejected the request\"},",
    "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n",
    "data: [DONE]\n\n",
);

/// The request every check test gives the author.
const CHECKED_TASK: &str = "Write the word one to a file, then list the files.";

/// A bash call whose reply reports a little usage.
fn bash_call(command: &str) -> String {
    sse_tool_call("bash", serde_json::json!({ "command": command }))
}

/// The checker's own folder, as its commands find it.
const CHECK_DIR: &str = "\"$TMPDIR/openmax-check/$OPENMAX_CHECK\"";

/// The checker's turn: append `objections`, one JSON object a line, end.
fn checker_objects(objections: &[serde_json::Value]) -> [String; 2] {
    let lines: Vec<String> = objections.iter().map(|o| o.to_string()).collect();
    let command = format!("cat >> {CHECK_DIR}/objections.jsonl <<'EOF'\n{}\nEOF", lines.join("\n"));
    [bash_call(&command), sse_text(&format!("{} objections", objections.len()))]
}

/// What a `--second-look` run left behind.
struct Checked {
    code: Option<i32>,
    sent: Vec<serde_json::Value>,
    stdout: String,
    stderr: String,
    project: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
}

impl Checked {
    /// The harness's record of the check, from the data dir.
    fn record(&self) -> serde_json::Value {
        let checks = self.home.join(".openmax").join("checks");
        let dir = std::fs::read_dir(&checks).unwrap().flatten().next().unwrap().path();
        serde_json::from_slice(&std::fs::read(dir.join("record.json")).unwrap()).unwrap()
    }

    /// The last message of request `n`.
    fn last(&self, n: usize) -> String {
        self.sent[n]["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string()
    }
}

/// `openmax --json -p <prompt>`, with `extra` flags, in `mode`, against
/// `script`, in a project `given` fills first; TMPDIR is the test's own.
fn checked_run_with(
    tag: &str,
    extra: &[&str],
    prompt: &str,
    mode: &str,
    given: impl Fn(&Path),
    script: Vec<String>,
) -> Checked {
    let (project, home) = fresh_dirs(tag);
    given(&project);
    let tmp = project.parent().unwrap().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let (base_url, requests, _server) = spawn_scripted_server(script.into_iter().map(|sse| (sse, true)).collect());
    write_settings_with_mode(&home, &base_url, mode);
    let mut run = cmd(&project, &home);
    run.env("TMPDIR", &tmp).stdin(Stdio::null());
    if mode == "ask" {
        trust_in_ask(&project, &home);
    } else {
        run.arg("--trust-project");
    }
    run.args(extra);
    let out = run.args(["--json", "-p", prompt]).output().unwrap();
    let sent = requests.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    Checked {
        code: out.status.code(),
        sent,
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        project,
        home,
        tmp,
    }
}

/// `openmax --json -p CHECKED_TASK`, with `--second-look` when `look`, in
/// `mode`, against `script`, in a project `given` fills first; TMPDIR is
/// the test's own.
fn checked_run(tag: &str, look: bool, mode: &str, given: impl Fn(&Path), script: Vec<String>) -> Checked {
    let extra: &[&str] = if look { &["--second-look"] } else { &[] };
    checked_run_with(tag, extra, CHECKED_TASK, mode, given, script)
}

/// The check's mechanism end to end, on the request bodies the endpoint
/// got. The checker's single turn holds the request, the changed paths, the
/// diff and the author's final message, and none of the author's calls. Of
/// four objections and a reading, the one whose quote is not in the request is
/// dropped unrun, the one with an unsupported kind is dropped unrun, the one
/// whose command passes is dropped, and the one that fails again reaches the
/// author's own session in one message, with the output the harness got, the
/// reading beside it as information. An author that fixes it ends the run: no
/// second check, the last re-run finds the command passing, and the exit
/// status is the author's, which is 1 when that second end fails, with the
/// command still failing.
#[test]
fn a_check_hands_back_once_only_what_fails_again() {
    let objections = [
        serde_json::json!({"quote": "the moon", "command": "false", "expected": "x", "observed": "y", "kind": "fails"}),
        serde_json::json!({"quote": "list the files", "command": "false", "expected": "x", "observed": "y", "kind": "unrequested"}),
        serde_json::json!({"quote": "list the files", "command": "true", "expected": "x", "observed": "zzz", "kind": "fails"}),
        serde_json::json!({"quote": "Write the word one", "command": "cat out.txt; grep -q two out.txt", "expected": "the word two", "observed": "one", "kind": "fails"}),
        serde_json::json!({"quote": "list the files", "command": "", "expected": "hidden files listed too", "kind": "reading"}),
    ];
    let fix = [bash_call("printf 'two\\n' > out.txt"), sse_text("fixed")];
    for (tag, second, code) in [("fixed", fix.to_vec(), 0), ("second-end-fails", vec![STREAM_ERROR_SSE.to_string()], 1)] {
        let mut script = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote out.txt")];
        script.extend(checker_objects(&objections));
        script.extend(second.clone());
        let run = checked_run(&format!("check-{tag}"), true, "auto", |_| {}, script);
        let stderr = &run.stderr;
        assert_eq!(run.code, Some(code), "{tag}: {stderr}");
        assert_eq!(run.sent.len(), 4 + second.len(), "{tag}: {stderr}");

        // The single checker turn: system prompt, policy note, and one message.
        let check_msgs = run.sent[2]["messages"].as_array().unwrap();
        assert_eq!(check_msgs.len(), 3, "{check_msgs:?}");
        let checks = run.last(2);
        assert!(checks.starts_with(include_str!("../check-run.txt").split("{dir}").next().unwrap()), "{checks}");
        assert!(checks.contains(&format!("The request:\n{CHECKED_TASK}")), "{checks}");
        assert!(checks.contains("created: out.txt") && checks.contains("+one") && checks.contains("Their final message:\nwrote out.txt"), "{checks}");
        let body = run.sent[2].to_string();
        assert!(!body.contains("printf 'one"), "{tag}: checker request holds an author's call: {body}");

        // The hand-back: one message, in the author's session.
        let back = &run.sent[4];
        let handed: Vec<&str> = back["messages"].as_array().unwrap().iter().filter_map(|m| m["content"].as_str()).filter(|c| c.starts_with("A separate check")).collect();
        assert_eq!(handed.len(), 1, "{back}");
        let handed = handed[0];
        assert!(back.to_string().contains("wrote out.txt"), "the author's own session continues: {back}");
        assert!(handed.contains("The request says: \"Write the word one\".\n`cat out.txt; grep -q two out.txt` exited with status 1 and printed:\n```\none\n```\nThe check expected: the word two"), "{handed}");
        assert!(handed.contains("The check read it as: hidden files listed too"), "{handed}");
        assert!(!handed.contains("the moon") && !handed.contains("zzz"), "{handed}");
        assert!(stderr.contains("openmax: check: 1 of 5 objections reproduced"), "{stderr}");

        let record = run.record();
        let verdicts: Vec<&str> = record["objections"].as_array().unwrap().iter().map(|v| v["verdict"].as_str().unwrap()).collect();
        assert_eq!(
            verdicts,
            [
                "dropped: its quote is not in the request",
                "dropped: its kind is not one of the three",
                "dropped: its command passed",
                "kept",
                "aside: a reading",
            ],
            "{record}"
        );
        if code == 0 {
            assert!(stderr.contains("openmax: check: after the author's second end, 1 of 1 command pass"), "{stderr}");
            assert_eq!(std::fs::read_to_string(run.project.join("out.txt")).unwrap(), "two\n");
        } else {
            assert!(stderr.contains("openmax: check: after the author's second end, 0 of 1 command pass"), "{stderr}");
        }
        assert!(record.get("second_handed_back").is_none(), "no second hand-back when fixed or failed: {record}");
        assert!(record.get("final_re_run").is_none(), "no final re-run when second hand-back is skipped: {record}");
        let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
    }
}

/// When a checker writes malformed JSONL to `objections.jsonl` (such as broken
/// `\"` escaping), the harness grants at most one warm-cache repair turn
/// (`max_agent_iterations = 1`) resuming the same checker session, loads the
/// objection recorded via `{dir}/record-objection`, still restores any project
/// edits made during repair, and hands the reproduced bug back to the author.
#[test]
fn a_check_recovers_malformed_jsonl_via_record_objection_and_restores_project() {
    let broken_jsonl = format!(
        r#"cat >> {CHECK_DIR}/objections.jsonl <<'EOF'
{{"quote": "Write the word one", "command": "cat out.txt; grep -q two out.txt", "expected": "two", "observed": \"one\", "kind": "fails"}}
EOF"#
    );
    let repair_call = format!(
        r#"printf 'dirty-during-repair\n' > out.txt && {CHECK_DIR}/record-objection --quote 'Write the word one' --command 'cat out.txt; grep -q two out.txt' --expected 'the word two' --observed 'one'"#
    );
    let script = vec![
        bash_call("printf 'one\\n' > out.txt"),
        sse_text("wrote out.txt"),
        bash_call(&broken_jsonl),
        sse_text("1 objection"),
        bash_call(&repair_call),
        bash_call("printf 'two\\n' > out.txt"),
        sse_text("fixed"),
    ];
    let run = checked_run("check-jsonl-repair", true, "auto", |_| {}, script);
    let stderr = &run.stderr;
    assert_eq!(run.code, Some(0), "{stderr}");
    assert_eq!(run.sent.len(), 7, "expected 1-shot repair turn + hand-back: {stderr}");

    // Req 4 is the warm-cache repair turn in the SAME checker session.
    let repair_req = run.sent[4].to_string();
    assert!(
        repair_req.contains("Malformed JSONL detected") && repair_req.contains("record-objection"),
        "{repair_req}"
    );
    assert!(
        repair_req.contains("1 objection"),
        "repair turn must resume the checker session for warm KV cache: {repair_req}"
    );

    // Project restore ran AFTER the repair turn so rerun saw `"one"`, never `"dirty-during-repair"`.
    let handback = run.last(5);
    assert!(handback.contains("cat out.txt; grep -q two out.txt"), "{handback}");
    assert!(handback.contains("one") && !handback.contains("dirty-during-repair"), "{handback}");
    assert!(stderr.contains("1 malformed line in objections.jsonl; running 1 warm-cache repair turn"), "{stderr}");
    assert!(stderr.contains("openmax: check: 1 of 1 objection reproduced"), "{stderr}");

    let record = run.record();
    assert_eq!(record["jsonl_repair"]["malformed_before"], 1, "{record}");
    assert_eq!(record["objections"].as_array().unwrap().len(), 1, "{record}");
    assert_eq!(record["objections"][0]["verdict"], "kept", "{record}");
    assert!(
        record["checker"]["put_back"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == "out.txt"),
        "project file dirtied during repair turn must be restored: {record}"
    );
    assert_eq!(record["last_re_run"][0]["passes"], true, "{record}");
    assert_eq!(std::fs::read_to_string(run.project.join("out.txt")).unwrap(), "two\n");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// Closed-loop deterministic re-verification: if the author's first hand-back
/// turn exits 0 while one or more handed-back commands still fail, Open Max
/// hands ONLY the still-failing command(s) and their fresh output back to the
/// same author session one final time (with no second checker session) and
/// runs them once more. If a command still fails after that final turn, the
/// run stops cleanly without looping.
#[test]
fn a_check_re_verifies_still_failing_objections_at_most_once() {
    // Subcase 1: 1 of 2 objections still fails after hand-back #1 -> one
    // deterministic follow-up carrying only the still-failing command and its
    // fresh output -> author fixes it -> final_re_run records passes: true.
    let objections = [
        serde_json::json!({
            "quote": "Write the word one",
            "command": "cat a.txt; grep -q good a.txt",
            "expected": "good in a.txt",
            "observed": "bad_a",
            "kind": "fails"
        }),
        serde_json::json!({
            "quote": "list the files",
            "command": "cat b.txt; grep -q good b.txt",
            "expected": "good in b.txt",
            "observed": "bad_b",
            "kind": "fails"
        }),
    ];
    let mut script = vec![
        bash_call("printf 'bad_a\\n' > a.txt && printf 'bad_b\\n' > b.txt"),
        sse_text("wrote a.txt and b.txt"),
    ];
    script.extend(checker_objects(&objections));
    // Hand-back #1: author fixes a.txt, leaves b.txt still failing with new output.
    script.extend([
        bash_call("printf 'good\\n' > a.txt && printf 'still_bad_b\\n' > b.txt"),
        sse_text("fixed first pass"),
    ]);
    // Hand-back #2 (deterministic re-verify): author fixes b.txt.
    script.extend([
        bash_call("printf 'good\\n' > b.txt"),
        sse_text("fixed remaining b.txt"),
    ]);
    let run = checked_run("check-reverify-fix", true, "auto", |_| {}, script);
    let stderr = &run.stderr;
    assert_eq!((run.code, run.sent.len()), (Some(0), 8), "{stderr}");
    assert_eq!(std::fs::read_to_string(run.project.join("a.txt")).unwrap(), "good\n");
    assert_eq!(std::fs::read_to_string(run.project.join("b.txt")).unwrap(), "good\n");
    assert!(stderr.contains("openmax: check: after the author's second end, 1 of 2 commands pass"), "{stderr}");
    assert!(stderr.contains("openmax: check: handing 1 still-failing objection back to the author"), "{stderr}");
    assert!(stderr.contains("openmax: check: after the author's final end, 1 of 1 command pass"), "{stderr}");

    // Hand-back #2 continues the author's own session, carries only cmd #2 + fresh output.
    let reverify_req = &run.sent[6];
    let reverify_msg = run.last(6);
    assert!(reverify_req.to_string().contains("fixed first pass"), "re-verify continues author session: {reverify_req}");
    assert!(reverify_msg.starts_with("After your edits, the harness re-ran"), "{reverify_msg}");
    assert!(reverify_msg.contains("cat b.txt; grep -q good b.txt") && reverify_msg.contains("still_bad_b"), "{reverify_msg}");
    assert!(!reverify_msg.contains("cat a.txt; grep -q good a.txt"), "passed command must not be re-sent: {reverify_msg}");

    let record = run.record();
    assert_eq!(record["last_re_run"][0]["passes"], true, "{record}");
    assert_eq!(record["last_re_run"][1]["passes"], false, "{record}");
    assert!(record["second_handed_back"].as_str().is_some_and(|s| s.contains("still_bad_b")), "{record}");
    assert_eq!(record["final_re_run"].as_array().unwrap().len(), 1, "{record}");
    assert_eq!(record["final_re_run"][0]["passes"], true, "{record}");
    assert_eq!(record["final_re_run"][0]["command"], "cat b.txt; grep -q good b.txt", "{record}");

    // Output logs do not collide across passes and both temporary snapshots are cleaned up.
    let check_dir = std::fs::read_dir(run.home.join(".openmax").join("checks")).unwrap().flatten().next().unwrap().path();
    assert!(check_dir.join("final-1.out").exists() && check_dir.join("final-2.out").exists(), "{check_dir:?}");
    assert!(check_dir.join("final-2-1.out").exists(), "{check_dir:?}");
    assert!(!check_dir.join("second-end").exists() && !check_dir.join("final-end").exists(), "{check_dir:?}");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // Subcase 2: with `--no-recovery`, an objection still failing after
    // hand-back #2 stops cleanly after that single re-verify turn (never loops).
    let single = [serde_json::json!({
        "quote": "Write the word one",
        "command": "cat out.txt; grep -q two out.txt",
        "expected": "the word two",
        "observed": "one",
        "kind": "fails"
    })];
    let mut bounded = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    bounded.extend(checker_objects(&single));
    bounded.extend([bash_call("printf 'still_one\\n' > out.txt"), sse_text("tried once")]);
    bounded.extend([bash_call("printf 'still_broken\\n' > out.txt"), sse_text("tried twice")]);
    // Extra unconsumed response would be consumed if a third hand-back or recovery ran.
    bounded.push(sse_text("should never run"));
    let run = checked_run_with("check-reverify-bounded", &["--second-look", "--no-recovery"], CHECKED_TASK, "auto", |_| {}, bounded);
    let stderr = &run.stderr;
    assert_eq!((run.code, run.sent.len()), (Some(0), 8), "{stderr}");
    assert!(stderr.contains("openmax: check: after the author's second end, 0 of 1 command pass"), "{stderr}");
    assert!(stderr.contains("openmax: check: handing 1 still-failing objection back to the author"), "{stderr}");
    assert!(stderr.contains("openmax: check: after the author's final end, 0 of 1 command pass"), "{stderr}");
    let record = run.record();
    assert!(record["second_handed_back"].as_str().is_some_and(|s| s.contains("still_one")), "{record}");
    assert_eq!(record["final_re_run"][0]["passes"], false, "{record}");
    assert!(record.get("recovery").is_none(), "{record}");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// `--second-look` bounds author hand-back #1 at `8` requests (or a smaller
/// user `--max-agent-iterations` cap) and deterministic re-verify hand-back #2
/// at `8` requests, pins hand-back `max_tokens` at `<= 16,384`, enforces the
/// `16,384` cumulative hand-back output-token cap across hand-back turns, and
/// restores `max_agent_iterations` and `max_tokens` cleanly on drop so a
/// subsequent clean-slate recovery turn runs with the user's restored caps.
#[test]
fn a_check_bounds_handback_and_reverify_requests_and_restores_cap() {
    let single = [serde_json::json!({
        "quote": "Write the word one",
        "command": "cat out.txt; grep -q two out.txt",
        "expected": "the word two",
        "observed": "one",
        "kind": "fails"
    })];
    let spin_call = || sse_tool_call("list_dir", serde_json::json!({ "path": "." }));

    // 1. Default cap (300): hand-back #1 stops at HANDBACK_MAX_REQUESTS (8).
    let mut hb1_spin = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    hb1_spin.extend(checker_objects(&single));
    hb1_spin.extend(std::iter::repeat_with(spin_call).take(20));
    let run = checked_run_with("check-hb1-cap", &["--second-look"], CHECKED_TASK, "auto", |_| {}, hb1_spin);
    assert_eq!((run.code, run.sent.len()), (Some(4), 12), "{}", run.stderr);
    assert!(
        run.sent[4]["max_tokens"].as_u64().is_some_and(|n| n <= 32_768),
        "hand-back max_tokens must stay <= 32,768: {}",
        run.sent[4]
    );
    assert!(run.stdout.contains("\"stop_reason\":\"max_iterations\""), "{}", run.stdout);
    assert!(run.record().get("second_handed_back").is_none(), "{}", run.record());
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 2. Smaller user cap (--max-agent-iterations 4): hand-back #1 respects min(4, 8) = 4.
    let mut user_cap = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    user_cap.extend(checker_objects(&single));
    user_cap.extend(std::iter::repeat_with(spin_call).take(8));
    let run = checked_run_with(
        "check-hb1-user-cap",
        &["--second-look", "--max-agent-iterations", "4"],
        CHECKED_TASK,
        "auto",
        |_| {},
        user_cap,
    );
    assert_eq!((run.code, run.sent.len()), (Some(4), 8), "{}", run.stderr);
    assert!(run.stdout.contains("\"stop_reason\":\"max_iterations\""), "{}", run.stdout);
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 3. Hand-back #2 stops at REVERIFY_MAX_REQUESTS (8) and restores max_agent_iterations
    // before clean-slate recovery, which then succeeds in 10 (> 8) requests.
    let mut hb2_spin = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    hb2_spin.extend(checker_objects(&single));
    hb2_spin.extend([bash_call("printf 'still_one\\n' > out.txt"), sse_text("tried once")]);
    hb2_spin.extend(std::iter::repeat_with(spin_call).take(8));
    hb2_spin.extend(std::iter::repeat_with(spin_call).take(8));
    hb2_spin.extend([bash_call("printf 'two\\n' > out.txt"), sse_text("recovered in 10 requests")]);
    let run = checked_run_with("check-hb2-cap-restore", &["--second-look"], CHECKED_TASK, "auto", |_| {}, hb2_spin);
    assert_eq!((run.code, run.sent.len()), (Some(0), 24), "{}", run.stderr);
    // Request 14 (0-indexed) is the start of clean-slate recovery right after 8 re-verify requests (6..14).
    let recovery_prompt = run.last(14);
    assert!(
        recovery_prompt.contains("still_one") && recovery_prompt.contains("clean") || recovery_prompt.contains("Previous attempt"),
        "expected recovery prompt at index 14 after 8-req reverify cap: {recovery_prompt}"
    );
    assert_eq!(std::fs::read_to_string(run.project.join("out.txt")).unwrap(), "two\n");
    assert_eq!(run.record()["recovery"]["kept"], "attempt2", "{}", run.record());
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 4. Hand-back #1 enforces remaining cumulative 32,768 output-token cap before each request,
    // stops mid-turn once exhausted, and skips hand-back #2 cleanly.
    let bash_with_output = |command: &str, completion_tokens: u64| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"hb1","type":"function","function":{"name":"bash","arguments":serde_json::json!({"command":command}).to_string()}}]},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":completion_tokens}}),
        ])
    };
    let text_with_output = |text: &str, completion_tokens: u64| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":completion_tokens}}),
        ])
    };
    let mut hb1_heavy = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    hb1_heavy.extend(checker_objects(&single));
    hb1_heavy.extend([
        bash_with_output("printf 'still_one\\n' > out.txt", 18_000),
        bash_with_output("printf 'still_one_b\\n' > out.txt", 14_768),
        text_with_output("3rd hb1 request must not run after 32,768 output cap", 100),
        sse_text("hand-back #2 must not run after output cap"),
    ]);
    let run = checked_run_with(
        "check-hb1-output-cap",
        &["--second-look", "--no-recovery", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        hb1_heavy,
    );
    assert_eq!((run.code, run.sent.len()), (Some(4), 6), "{}", run.stderr);
    assert_eq!(run.sent[4]["max_tokens"], 32_768, "hand-back #1 req 1 pins max_tokens at 32,768: {}", run.sent[4]);
    assert_eq!(run.sent[5]["max_tokens"], 14_768, "hand-back #1 req 2 clamps max_tokens to remaining 14,768: {}", run.sent[5]);
    assert!(run.stdout.contains("\"stop_reason\":\"budget_exhausted\""), "{}", run.stdout);
    assert!(
        run.stderr.contains("openmax: check: skipping second hand-back (hand-back output cap reached: 32768 >= 32768 tokens)"),
        "{}",
        run.stderr
    );
    let rec = run.record();
    assert_eq!(rec["handback_output_tokens"], 32_768, "{rec}");
    assert_eq!(rec["handback_output_capped"], true, "{rec}");
    assert!(rec.get("second_handed_back").is_none(), "{rec}");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 5. Hand-back #2 enforces the remaining allowance cumulatively across its own requests too.
    let mut hb2_budget = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    hb2_budget.extend(checker_objects(&single));
    hb2_budget.extend([
        // HB1 uses 18,000 + 2,000 = 20,000 (12,768 remaining for HB2).
        bash_with_output("printf 'still_one\\n' > out.txt", 18_000),
        text_with_output("tried in hb1", 2_000),
        // HB2 req 1 gets max_tokens=12,768 (uses 8,000); req 2 gets max_tokens=4,768 (uses 4,768); req 3 blocked.
        bash_with_output("printf 'still_one_2\\n' > out.txt", 8_000),
        bash_with_output("printf 'still_one_3\\n' > out.txt", 4_768),
        text_with_output("3rd hb2 request must not run once remaining 12,768 is exhausted", 100),
    ]);
    let run = checked_run_with(
        "check-hb2-output-cap",
        &["--second-look", "--no-recovery", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        hb2_budget,
    );
    assert_eq!((run.code, run.sent.len()), (Some(4), 8), "{}", run.stderr);
    assert_eq!(run.sent[4]["max_tokens"], 32_768, "hb1 req 1: {}", run.sent[4]);
    assert_eq!(run.sent[5]["max_tokens"], 14_768, "hb1 req 2: {}", run.sent[5]);
    assert_eq!(run.sent[6]["max_tokens"], 12_768, "hb2 req 1: {}", run.sent[6]);
    assert_eq!(run.sent[7]["max_tokens"], 4_768, "hb2 req 2 must clamp to remaining 4,768: {}", run.sent[7]);
    assert_eq!(run.record()["handback_output_tokens"], 32_768, "{}", run.record());
    assert_eq!(run.record()["handback_output_capped"], true, "{}", run.record());
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// Non-blind outside-root deliverable tracking, relaxed token-overlap quote
/// matching (while keeping strict quotes for `"reading"`), and bounded
/// multi-line verification commands.
#[cfg(unix)]
#[test]
fn a_check_tracks_outside_root_files_and_accepts_relaxed_quotes_and_multiline_commands() {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let outside_dir = std::env::temp_dir().join(format!("openmax-outside-e2e-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("report.json");
    let task = format!(
        "Save the resulting JSON payload with status ok to {} and verify it is valid.",
        outside_file.display()
    );
    let multi_cmd = format!(
        "python3 - <<'PY'\nimport json, sys\nd = json.load(open({:?}))\nif d.get('status') != 'ok':\n    print('bad status:', d)\n    sys.exit(1)\nPY",
        outside_file.display().to_string()
    );
    let objections = [
        // Paraphrased quote (>= 60% of >= 3-char tokens) + multi-line verification command -> kept!
        serde_json::json!({
            "quote": format!("save resulting json payload status in {}", outside_file.display()),
            "command": multi_cmd,
            "expected": "status ok in report.json",
            "observed": "bad status:",
            "kind": "fails"
        }),
        // Paraphrased quote on a "reading" objection -> dropped (readings keep strict quote matching).
        serde_json::json!({
            "quote": "save resulting json payload status",
            "command": "",
            "expected": "strict reading only",
            "observed": "",
            "kind": "reading"
        }),
        // Oversized command (> 2000 bytes) -> dropped.
        serde_json::json!({
            "quote": "verify it is valid",
            "command": format!("echo {}; false", "x".repeat(2100)),
            "expected": "bounded command",
            "observed": "x",
            "kind": "fails"
        }),
    ];
    let mut script = vec![
        bash_call(&format!("printf '{{\"status\":\"bad\"}}\\n' > '{}'", outside_file.display())),
        sse_text("wrote report"),
    ];
    script.extend(checker_objects(&objections));
    script.extend([
        bash_call(&format!("printf '{{\"status\":\"ok\"}}\\n' > '{}'", outside_file.display())),
        sse_text("fixed outside report"),
    ]);
    let run = checked_run_with("check-outside-multi", &["--second-look"], &task, "auto", |_| {}, script);
    let stderr = &run.stderr;
    assert_eq!((run.code, run.sent.len()), (Some(0), 6), "{stderr}");

    // Checker prompt lists the outside-project deliverable and its size.
    let checker_prompt = run.last(2);
    assert!(
        checker_prompt.contains("Outside-project files referenced and present:")
            && checker_prompt.contains(&format!("{} (17 bytes)", outside_file.display())),
        "{checker_prompt}"
    );
    // Hand-back includes the multi-line command in a fenced sh block.
    let handed = run.last(4);
    assert!(handed.contains("```sh\npython3 - <<'PY'") && handed.contains("bad status:"), "{handed}");

    let record = run.record();
    let verdicts: Vec<&str> = record["objections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["verdict"].as_str().unwrap())
        .collect();
    assert_eq!(
        verdicts,
        [
            "kept",
            "dropped: its quote is not in the request",
            "dropped: its command is too long",
        ],
        "{record}"
    );
    assert_eq!(record["last_re_run"][0]["passes"], true, "{record}");
    assert_eq!(std::fs::read_to_string(&outside_file).unwrap(), "{\"status\":\"ok\"}\n");
    let _ = std::fs::remove_dir_all(&outside_dir);
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// `--check-effort` defaults `high`/`xhigh`/`max` author runs to `medium` for
/// the checker session, honors explicit `--check-effort` overrides, restores
/// author effort for hand-back, and never lets checker `max_iterations`
/// overwrite a clean author `"stop"` `stop_reason` in `--json` output.
#[test]
fn a_check_defaults_high_effort_to_medium_and_keeps_clean_stop_reason() {
    // 1. Author at `--effort high` -> checker defaults to `medium`, hand-back restores `high`.
    let obj = [serde_json::json!({
        "quote": "Write the word one",
        "command": "grep -q two out.txt",
        "expected": "two",
        "observed": "",
        "kind": "fails"
    })];
    let mut script = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    script.extend(checker_objects(&obj));
    script.extend([bash_call("printf 'two\\n' > out.txt"), sse_text("fixed")]);
    let run = checked_run_with(
        "check-effort-default",
        &["--effort", "high", "--second-look"],
        CHECKED_TASK,
        "auto",
        |_| {},
        script,
    );
    assert_eq!((run.code, run.sent.len()), (Some(0), 6), "{}", run.stderr);
    assert_eq!(run.sent[0]["reasoning_effort"], "high", "author request keeps high");
    assert_eq!(run.sent[2]["reasoning_effort"], "medium", "checker auto-downshifts high -> medium");
    assert_eq!(run.sent[4]["reasoning_effort"], "high", "hand-back restores author high");
    assert_eq!(run.record()["checker_effort"], "medium");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 2. Explicit `--check-effort high` overrides the default downshift.
    let mut script = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote one")];
    script.extend(checker_objects(&[]));
    let run = checked_run_with(
        "check-effort-override",
        &["--effort", "high", "--second-look", "--check-effort", "high"],
        CHECKED_TASK,
        "auto",
        |_| {},
        script,
    );
    assert_eq!((run.code, run.sent.len()), (Some(0), 4), "{}", run.stderr);
    assert_eq!(run.sent[0]["reasoning_effort"], "high");
    assert_eq!(run.sent[2]["reasoning_effort"], "high", "explicit --check-effort high honored");
    assert_eq!(run.record()["checker_effort"], "high");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 3. Checker hits `CHECK_REQUESTS = 8` (`max_iterations`) and its 2-request
    // flush turn also hits `max_iterations` -> exit is still 0 and last `done`
    // event on `--json` stdout stays `"stop"` (never `"max_iterations"`).
    let mut script = vec![bash_call("printf 'one\\n' > out.txt"), sse_text("author finished cleanly")];
    for _ in 0..10 {
        script.push(bash_call("true"));
    }
    let run = checked_run_with("check-clean-stop-reason", &["--second-look"], CHECKED_TASK, "auto", |_| {}, script);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.sent.len(), 12, "2 author + 8 checker + 2 flush: {}", run.stderr);
    assert_eq!(run.record()["checker_requests"], 8);
    let dones: Vec<serde_json::Value> = run
        .stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e["type"] == "done")
        .collect();
    assert_eq!(dones.len(), 1, "only author's done event should be emitted: {dones:?}");
    assert_eq!(dones[0]["stop_reason"], "stop", "{dones:?}");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // 4. Clean short author turn with recorded usage triggers the 5-request
    // fast path and defaults `--effort high` checker to `low`; a long author
    // turn (> 16 requests) stays on the 8-request budget and `medium` effort.
    let bash_with_usage = |command: &str| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"u1","type":"function","function":{"name":"bash","arguments":serde_json::json!({"command":command}).to_string()}}]},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":50}}),
        ])
    };
    let text_with_usage = |text: &str| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":40}}),
        ])
    };
    let mut fast_script = vec![bash_with_usage("printf 'one\\n' > out.txt"), text_with_usage("wrote one")];
    for _ in 0..7 {
        fast_script.push(bash_call("true"));
    }
    let fast = checked_run_with(
        "check-fast-path",
        &["--effort", "high", "--second-look"],
        CHECKED_TASK,
        "auto",
        |_| {},
        fast_script,
    );
    assert_eq!(fast.code, Some(0), "{}", fast.stderr);
    assert_eq!(fast.sent.len(), 9, "2 author + 5 fast checker + 2 flush: {}", fast.stderr);
    assert_eq!(fast.sent[2]["reasoning_effort"], "low", "clean short turn downshifts high -> low");
    assert!(fast.last(2).contains("5-request budget"), "{}", fast.last(2));
    assert_eq!(fast.record()["checker_effort"], "low");
    assert_eq!(fast.record()["checker_requests"], 5);
    let _ = std::fs::remove_dir_all(fast.project.parent().unwrap());

    let mut long_script: Vec<String> = (0..16).map(|_| bash_with_usage("printf 'one\\n' > out.txt && true")).collect();
    long_script.push(text_with_usage("wrote one after 17 requests"));
    long_script.extend(checker_objects(&[]));
    let long = checked_run_with(
        "check-long-author",
        &["--effort", "high", "--second-look"],
        CHECKED_TASK,
        "auto",
        |_| {},
        long_script,
    );
    assert_eq!(long.code, Some(0), "{}", long.stderr);
    assert_eq!(long.sent[17]["reasoning_effort"], "medium", ">16 author requests stay at medium");
    assert!(long.last(17).contains("8-request budget"), "{}", long.last(17));
    assert_eq!(long.record()["checker_effort"], "medium");
    assert_eq!(long.record()["checker_requests"], 8);
    let _ = std::fs::remove_dir_all(long.project.parent().unwrap());
}

/// Clean verified author runs (>= 3 requests, zero cuts/compactions, no
/// outside-project files, zero images past 16 requests or <= 4 on short runs,
/// passing unmasked post-edit verification check, and no caveats in the final
/// message or last check output) skip `--second-look` with zero checker calls
/// unless `--check-effort` is set, while unverified, risky, or caveat runs
/// still run `--second-look` normally.
#[test]
fn a_check_skips_clean_verified_short_runs_unless_effort_forced_or_unverified() {
    let tool_with_usage = |id: &str, name: &str, args: serde_json::Value| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":50}}),
        ])
    };
    let text_with_usage = |text: &str| {
        sse(&[
            serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":40}}),
        ])
    };
    let verified_author = || {
        vec![
            tool_with_usage("w1", "write_file", serde_json::json!({"path": "out.txt", "content": "one\n"})),
            tool_with_usage("b1", "bash", serde_json::json!({"command": "grep -q one out.txt && echo VERIFIED_OK"})),
            text_with_usage("wrote and verified out.txt"),
        ]
    };

    // 1. Clean 3-request verified run skips `--second-look` (0 checker calls).
    let mut skip_script = verified_author();
    skip_script.push(sse_text("checker must not be called"));
    let skipped = checked_run_with("check-skip-clean-verified", &["--second-look"], CHECKED_TASK, "auto", |_| {}, skip_script);
    assert_eq!((skipped.code, skipped.sent.len()), (Some(0), 3), "{}", skipped.stderr);
    assert!(
        skipped.stderr.contains("openmax: check: skipping clean verified run (3 reqs)"),
        "{}",
        skipped.stderr
    );
    assert!(!skipped.stderr.contains("a new session checks the work"), "{}", skipped.stderr);
    let rec = skipped.record();
    assert_eq!(rec["skipped"], "clean_verified", "{rec}");
    assert_eq!(rec["author_requests"], 3, "{rec}");
    let check_dir = std::fs::read_dir(skipped.home.join(".openmax").join("checks")).unwrap().flatten().next().unwrap().path();
    assert!(!check_dir.join("author-end").exists() && !check_dir.join("start-recovery").exists(), "snapshots must be cleaned");
    let _ = std::fs::remove_dir_all(skipped.project.parent().unwrap());

    // 2. Explicit `--check-effort low` forces `--second-look` even on a clean verified run,
    // and the checker brief carries the author's last verification check summary.
    let mut forced_script = verified_author();
    forced_script.extend(checker_objects(&[]));
    let forced = checked_run_with(
        "check-skip-overridden-by-effort",
        &["--effort", "high", "--second-look", "--check-effort", "low"],
        CHECKED_TASK,
        "auto",
        |_| {},
        forced_script,
    );
    assert_eq!((forced.code, forced.sent.len()), (Some(0), 5), "{}", forced.stderr);
    assert_eq!(forced.sent[3]["reasoning_effort"], "low", "explicit --check-effort low honored");
    let forced_rec = forced.record();
    assert!(forced_rec.get("skipped").is_none(), "explicit --check-effort must not skip: {forced_rec}");
    let checker_prompt = forced.last(3);
    assert!(
        checker_prompt.contains("Last author check (unverified; do not trust as proof, use only to avoid redundant discovery):"),
        "{checker_prompt}"
    );
    assert!(
        checker_prompt.contains("Command: grep -q one out.txt && echo VERIFIED_OK")
            && checker_prompt.contains("Status: passed")
            && checker_prompt.contains("VERIFIED_OK"),
        "{checker_prompt}"
    );
    let _ = std::fs::remove_dir_all(forced.project.parent().unwrap());

    // 3. Unverified 3-request run (only `cat out.txt`, no passing post-edit check) still runs `--second-look`.
    let mut unverified_script = vec![
        tool_with_usage("w1", "write_file", serde_json::json!({"path": "out.txt", "content": "one\n"})),
        tool_with_usage("b1", "bash", serde_json::json!({"command": "cat out.txt"})),
        text_with_usage("wrote out.txt"),
    ];
    unverified_script.extend(checker_objects(&[]));
    let unverified = checked_run_with(
        "check-unverified-runs",
        &["--second-look"],
        CHECKED_TASK,
        "auto",
        |_| {},
        unverified_script,
    );
    assert_eq!((unverified.code, unverified.sent.len()), (Some(0), 5), "{}", unverified.stderr);
    let unv_rec = unverified.record();
    assert!(unv_rec.get("skipped").is_none(), "unverified run must not skip: {unv_rec}");
    assert_eq!(unv_rec["checker_requests"], 5, "{unv_rec}");
    assert!(!unverified.last(3).contains("Last author check"), "{}", unverified.last(3));
    let _ = std::fs::remove_dir_all(unverified.project.parent().unwrap());

    // 4. Clean 45-request verified run (0 cuts, 0 compactions, 0 images, unmasked
    // passing post-edit verification, and clean summary) skips `--second-look`.
    let build_long_verified = |final_summary: &str| {
        let mut s: Vec<String> = (0..42)
            .map(|i| tool_with_usage(&format!("l{i}"), "list_dir", serde_json::json!({"path": "."})))
            .collect();
        s.push(tool_with_usage("w43", "write_file", serde_json::json!({"path": "out.txt", "content": "one\n"})));
        s.push(tool_with_usage(
            "b44",
            "bash",
            serde_json::json!({"command": "grep -q one out.txt && echo '12 passed, 0 failed'"}),
        ));
        s.push(text_with_usage(final_summary));
        s
    };
    let mut long_clean_script = build_long_verified("Updated out.txt and verified all checks (0 failed, 0 errors).");
    long_clean_script.push(sse_text("checker must not be called on clean 45-req run"));
    let long_clean = checked_run_with(
        "check-skip-long-45-clean",
        &["--second-look", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        long_clean_script,
    );
    assert_eq!((long_clean.code, long_clean.sent.len()), (Some(0), 45), "{}", long_clean.stderr);
    assert!(
        long_clean.stderr.contains("openmax: check: skipping clean verified run (45 reqs)"),
        "{}",
        long_clean.stderr
    );
    let long_rec = long_clean.record();
    assert_eq!(long_rec["skipped"], "clean_verified", "{long_rec}");
    assert_eq!(long_rec["author_requests"], 45, "{long_rec}");
    let _ = std::fs::remove_dir_all(long_clean.project.parent().unwrap());

    // 5. A 45-request verified run whose author summary reports a caveat ("2 tests failed")
    // MUST still run `--second-look`.
    let mut long_caveat_script = build_long_verified("Updated out.txt, though 2 tests failed.");
    long_caveat_script.extend(checker_objects(&[]));
    let long_caveat = checked_run_with(
        "check-noskip-long-45-caveat",
        &["--second-look", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        long_caveat_script,
    );
    assert_eq!((long_caveat.code, long_caveat.sent.len()), (Some(0), 47), "{}", long_caveat.stderr);
    let caveat_rec = long_caveat.record();
    assert!(caveat_rec.get("skipped").is_none(), "caveat run must not skip: {caveat_rec}");
    assert_eq!(caveat_rec["checker_requests"], 8, "{caveat_rec}");
    let _ = std::fs::remove_dir_all(long_caveat.project.parent().unwrap());

    // 6a. A 45-request verified run with 1 recovered reply cut (`cuts <= 1`) skips cleanly.
    let cut_reply = sse(&[
        serde_json::json!({"choices":[{"delta":{"content":"partial thought"},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"length"}]}),
        serde_json::json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":50}}),
    ]);
    let mut one_cut_script = vec![cut_reply.clone()];
    one_cut_script.extend(
        (0..41).map(|i| tool_with_usage(&format!("c{i}"), "list_dir", serde_json::json!({"path": "."}))),
    );
    one_cut_script.push(tool_with_usage("w43", "write_file", serde_json::json!({"path": "out.txt", "content": "one\n"})));
    one_cut_script.push(tool_with_usage(
        "b44",
        "bash",
        serde_json::json!({"command": "grep -q one out.txt && echo '12 passed, 0 failed'"}),
    ));
    one_cut_script.push(text_with_usage("Updated out.txt cleanly."));
    let one_cut = checked_run_with(
        "check-skip-long-45-one-cut",
        &["--second-look", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        one_cut_script,
    );
    assert_eq!((one_cut.code, one_cut.sent.len()), (Some(0), 45), "{}", one_cut.stderr);
    assert_eq!(one_cut.record()["skipped"], "clean_verified", "{}", one_cut.record());
    let _ = std::fs::remove_dir_all(one_cut.project.parent().unwrap());

    // 6b. A 45-request verified run with 2 reply cuts (`cuts > 1`) MUST still run `--second-look`.
    let mut two_cut_script = vec![cut_reply.clone(), cut_reply];
    two_cut_script.extend(
        (0..40).map(|i| tool_with_usage(&format!("c{i}"), "list_dir", serde_json::json!({"path": "."}))),
    );
    two_cut_script.push(tool_with_usage("w43", "write_file", serde_json::json!({"path": "out.txt", "content": "one\n"})));
    two_cut_script.push(tool_with_usage(
        "b44",
        "bash",
        serde_json::json!({"command": "grep -q one out.txt && echo '12 passed, 0 failed'"}),
    ));
    two_cut_script.push(text_with_usage("Updated out.txt cleanly."));
    two_cut_script.extend(checker_objects(&[]));
    let two_cut = checked_run_with(
        "check-noskip-long-45-two-cuts",
        &["--second-look", "--context-tokens", "128000"],
        CHECKED_TASK,
        "auto",
        |_| {},
        two_cut_script,
    );
    assert_eq!((two_cut.code, two_cut.sent.len()), (Some(0), 47), "{}", two_cut.stderr);
    let cut_rec = two_cut.record();
    assert!(cut_rec.get("skipped").is_none(), "2-cut run must not skip: {cut_rec}");
    assert_eq!(cut_rec["checker_requests"], 8, "{cut_rec}");
    let _ = std::fs::remove_dir_all(two_cut.project.parent().unwrap());
}

/// Monotonic clean-slate recovery: when deterministic failing checks still
/// remain after hand-back #2, Open Max resets to the clean initial snapshot,
/// runs ONE fresh-context Attempt 2 with the verified failures, evaluates the
/// exact same K commands, and keeps Attempt 2 ONLY if `passed_2 > passed_1`
/// (otherwise monotonically restores Attempt 1's workspace and answer).
#[test]
fn a_check_clean_slate_recovery_is_monotonic() {
    let objections = [
        serde_json::json!({
            "quote": "Write the word one",
            "command": "cat a.txt; grep -q good a.txt",
            "expected": "good in a.txt",
            "observed": "bad_a",
            "kind": "fails"
        }),
        serde_json::json!({
            "quote": "list the files",
            "command": "cat b.txt; grep -q good b.txt",
            "expected": "good in b.txt",
            "observed": "bad_b",
            "kind": "fails"
        }),
    ];
    let seed = |dir: &Path| {
        std::fs::write(dir.join("seed.txt"), "initial\n").unwrap();
    };
    let attempt1_prefix = || {
        let mut s = vec![
            bash_call("printf 'corrupted\\n' > seed.txt && printf 'bad_a\\n' > a.txt && printf 'bad_b\\n' > b.txt"),
            sse_text("wrote a and b"),
        ];
        s.extend(checker_objects(&objections));
        // Hand-back #1: fixes a.txt, leaves b.txt failing (1/2 pass).
        s.extend([
            bash_call("printf 'good\\n' > a.txt && printf 'still_bad_b\\n' > b.txt"),
            sse_text("fixed first pass"),
        ]);
        // Hand-back #2: still leaves b.txt failing (passed_1 = 1/2).
        s.extend([
            bash_call("printf 'broken_2\\n' > b.txt"),
            sse_text("attempt 1 final answer"),
        ]);
        s
    };

    // Subcase A: Recovery wins (1/2 -> 2/2) -> keeps Attempt 2 workspace & emits Attempt 2 answer.
    let mut win_script = attempt1_prefix();
    win_script.extend([
        // Verify workspace was reset to clean initial state before Attempt 2 runs, then fix both!
        bash_call("test \"$(cat seed.txt)\" = initial && test ! -e a.txt && test ! -e b.txt && printf 'good\\n' > a.txt && printf 'good\\n' > b.txt"),
        sse_text("clean recovery succeeded"),
        sse_text("should never loop"),
    ]);
    let win = checked_run_with("check-recovery-wins", &["--second-look"], CHECKED_TASK, "auto", seed, win_script);
    assert_eq!((win.code, win.sent.len()), (Some(0), 10), "{}", win.stderr);
    // Attempt 2 starts in a fresh session (no Attempt 1 messages) with anti-anchoring prompt.
    let rec_req = &win.sent[8];
    assert!(!rec_req.to_string().contains("fixed first pass"), "recovery must use fresh session: {rec_req}");
    let rec_prompt = win.last(8);
    assert!(rec_prompt.starts_with(CHECKED_TASK), "{rec_prompt}");
    assert!(rec_prompt.contains("[prior attempt failed verification]"), "{rec_prompt}");
    assert!(rec_prompt.contains("broken_2"), "{rec_prompt}");
    assert!(
        win.stderr.contains("openmax: check: clean-slate recovery improved verification (1/2 -> 2/2); keeping attempt 2"),
        "{}",
        win.stderr
    );
    assert_eq!(std::fs::read_to_string(win.project.join("seed.txt")).unwrap(), "initial\n");
    assert_eq!(std::fs::read_to_string(win.project.join("a.txt")).unwrap(), "good\n");
    assert_eq!(std::fs::read_to_string(win.project.join("b.txt")).unwrap(), "good\n");
    assert!(win.stdout.contains("clean recovery succeeded"), "{}", win.stdout);
    let rec_record = win.record();
    assert_eq!(rec_record["recovery"]["kept"], "attempt2", "{rec_record}");
    assert_eq!(rec_record["recovery"]["passed_before"], 1, "{rec_record}");
    assert_eq!(rec_record["recovery"]["passed_after"], 2, "{rec_record}");
    let check_dir = std::fs::read_dir(win.home.join(".openmax").join("checks")).unwrap().flatten().next().unwrap().path();
    for snap in ["start-init", "start-recovery", "author-end", "second-end", "final-end", "attempt1-end", "recovery-end", "recovery-stdout.spool"] {
        assert!(!check_dir.join(snap).exists(), "snapshot {snap} leaked in {check_dir:?}");
    }
    let _ = std::fs::remove_dir_all(win.project.parent().unwrap());

    // Subcase B: Recovery ties (1/2 <= 1/2) -> monotonically restores Attempt 1 workspace & answer!
    let mut tie_script = attempt1_prefix();
    tie_script.extend([
        bash_call("printf 'good\\n' > a.txt && printf 'also_bad\\n' > b.txt"),
        sse_text("recovery tied answer"),
        sse_text("should never loop"),
    ]);
    let tie = checked_run_with("check-recovery-restores", &["--second-look"], CHECKED_TASK, "auto", seed, tie_script);
    assert_eq!((tie.code, tie.sent.len()), (Some(0), 10), "{}", tie.stderr);
    assert!(
        tie.stderr.contains("openmax: check: clean-slate recovery did not beat attempt 1 (1/2 <= 1/2); restored attempt 1"),
        "{}",
        tie.stderr
    );
    // Attempt 1's exact workspace was restored monotonically.
    assert_eq!(std::fs::read_to_string(tie.project.join("seed.txt")).unwrap(), "corrupted\n");
    assert_eq!(std::fs::read_to_string(tie.project.join("a.txt")).unwrap(), "good\n");
    assert_eq!(std::fs::read_to_string(tie.project.join("b.txt")).unwrap(), "broken_2\n");
    // Attempt 2's output was NOT emitted; Attempt 1's answer remains final.
    assert!(!tie.stdout.contains("recovery tied answer"), "{}", tie.stdout);
    assert!(tie.stdout.contains("attempt 1 final answer"), "{}", tie.stdout);
    let tie_record = tie.record();
    assert_eq!(tie_record["recovery"]["kept"], "attempt1", "{tie_record}");
    assert_eq!(tie_record["recovery"]["passed_before"], 1, "{tie_record}");
    assert_eq!(tie_record["recovery"]["passed_after"], 1, "{tie_record}");
    let check_dir = std::fs::read_dir(tie.home.join(".openmax").join("checks")).unwrap().flatten().next().unwrap().path();
    for snap in ["start-init", "start-recovery", "author-end", "second-end", "final-end", "attempt1-end", "recovery-end", "recovery-stdout.spool"] {
        assert!(!check_dir.join(snap).exists(), "snapshot {snap} leaked in {check_dir:?}");
    }
    let _ = std::fs::remove_dir_all(tie.project.parent().unwrap());
}

/// Greptile P1: when hand-back #2 fixes or attempts check B while regressing
/// check A (which passed after hand-back #1), clean-slate recovery MUST re-run
/// all original K commands on Attempt 1's actual workspace before computing
/// `passed_1`, so stale passes never cause a better Attempt 2 to be rejected.
#[test]
fn a_check_clean_slate_recovery_rescores_all_commands_when_handback_two_regresses() {
    let objections = [
        serde_json::json!({
            "quote": "Write the word one",
            "command": "cat a.txt; grep -q alpha a.txt",
            "expected": "alpha in a.txt",
            "observed": "bad_a",
            "kind": "fails"
        }),
        serde_json::json!({
            "quote": "list the files",
            "command": "cat b.txt; grep -q beta b.txt",
            "expected": "beta in b.txt",
            "observed": "bad_b",
            "kind": "fails"
        }),
    ];
    let mut script = vec![
        bash_call("printf 'bad_a\\n' > a.txt && printf 'bad_b\\n' > b.txt"),
        sse_text("wrote a and b"),
    ];
    script.extend(checker_objects(&objections));
    // Hand-back #1: fixes a.txt (passes check A), leaves b.txt failing (1/2).
    script.extend([
        bash_call("printf 'alpha\\n' > a.txt && printf 'bad_b\\n' > b.txt"),
        sse_text("fixed a"),
    ]);
    // Hand-back #2: accidentally breaks a.txt AND leaves b.txt failing (true score is 0/2!).
    script.extend([
        bash_call("printf 'regressed_a\\n' > a.txt && printf 'still_bad_b\\n' > b.txt"),
        sse_text("attempt 1 broke a"),
    ]);
    // Attempt 2: passes check A (1/2). Because Attempt 1's true score is 0/2
    // (NOT stale 1/2), 1 > 0 strictly improves and Attempt 2 MUST be kept.
    script.extend([
        bash_call("printf 'alpha\\n' > a.txt && printf 'bad_b_2\\n' > b.txt"),
        sse_text("attempt 2 beat regressed attempt 1"),
        sse_text("should never loop"),
    ]);

    let run = checked_run_with("check-recovery-rescore-all", &["--second-look"], CHECKED_TASK, "auto", |_| {}, script);
    assert_eq!((run.code, run.sent.len()), (Some(0), 10), "{}", run.stderr);
    // Recovery prompt must include the regressed check A as well as check B.
    let rec_prompt = run.last(8);
    assert!(rec_prompt.contains("regressed_a"), "regressed check A missing from recovery prompt: {rec_prompt}");
    assert!(rec_prompt.contains("still_bad_b"), "failing check B missing from recovery prompt: {rec_prompt}");
    let rec = run.record();
    assert_eq!(rec["recovery"]["passed_before"], 0, "stale pass must not inflate passed_1: {rec}");
    assert_eq!(rec["recovery"]["passed_after"], 1, "{rec}");
    assert_eq!(rec["recovery"]["kept"], "attempt2", "{rec}");
    assert_eq!(rec["attempt1_full_re_run"].as_array().map(Vec::len), Some(2), "{rec}");
    assert_eq!(std::fs::read_to_string(run.project.join("a.txt")).unwrap(), "alpha\n");
    assert!(run.stdout.contains("attempt 2 beat regressed attempt 1"), "{}", run.stdout);
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// Greptile P1s (#3, #4, #6):
/// - Attempt 1's detached background processes are stopped before resetting the
///   workspace for Attempt 2, and Attempt 2's detached processes are stopped
///   before restoring Attempt 1 if Attempt 2 loses.
/// - Outside-project deliverables damaged by a losing Attempt 2 are restored to
///   Attempt 1's exact bytes.
/// - When restoring Attempt 1 fails (e.g. losing Attempt 2 replaces an outside
///   file's parent directory with a regular file -> ENOTDIR), recovery records
///   `kept: "mixed"` + `restore_failed`, keeps the backup, logs an explicit
///   error instead of claiming success, and exits non-zero (`1`).
#[cfg(unix)]
#[test]
fn a_check_clean_slate_recovery_restores_outside_stops_processes_and_fails_on_restore_error() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let outside_dir = std::env::temp_dir().join(format!("openmax-cli-outside-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("report.json");
    let held1 = outside_dir.join("held1.txt");
    let held2 = outside_dir.join("held2.txt");
    let bin = std::env::current_exe().unwrap();

    // Subcase A: outside deliverable restored + Attempt 1 & Attempt 2 detached processes stopped.
    let task = format!(
        "Write the word one to {} and list the files into b.txt.",
        outside_file.display()
    );
    let objections = [
        serde_json::json!({
            "quote": "Write the word one",
            "command": format!("grep -q '\"v\":1' '{}'", outside_file.display()),
            "expected": "v:1 in outside report",
            "observed": "v:0",
            "kind": "fails"
        }),
        serde_json::json!({
            "quote": "list the files",
            "command": "cat b.txt; grep -q good b.txt",
            "expected": "good in b.txt",
            "observed": "bad_b",
            "kind": "fails"
        }),
    ];
    let spawn_detached = |held: &Path| {
        format!(
            "OPENMAX_TEST_HELD='{held}' perl -MPOSIX -e 'fork and exit; POSIX::setsid(); exec @ARGV' '{bin}' \
             --exact a_listener_held_for_the_tui_test --ignored </dev/null >/dev/null 2>&1; \
             i=0; while [ ! -s '{held}' ] && [ $i -lt 200 ]; do sleep 0.02; i=$((i+1)); done",
            held = held.display(),
            bin = bin.display(),
        )
    };
    let mut script = vec![
        bash_call(&format!(
            "printf '{{\"v\":0}}\\n' > '{}' && printf 'bad_b\\n' > b.txt && {}",
            outside_file.display(),
            spawn_detached(&held1),
        )),
        sse_text("wrote initial outside and spawned detached listener"),
    ];
    script.extend(checker_objects(&objections));
    // Hand-back #1: fixes outside report (`v:1`, passes check 1), leaves b.txt failing (1/2).
    script.extend([
        bash_call(&format!("printf '{{\"v\":1}}\\n' > '{}' && printf 'bad_b\\n' > b.txt", outside_file.display())),
        sse_text("fixed outside report"),
    ]);
    // Hand-back #2: still leaves b.txt failing (1/2).
    script.extend([
        bash_call("printf 'still_bad_b\\n' > b.txt"),
        sse_text("attempt 1 final"),
    ]);
    // Attempt 2:
    // 1. Verifies outside file was reset to absent AND Attempt 1's detached PID is ALREADY DEAD.
    // 2. Damages outside file (`v:damaged`), spawns its OWN detached listener, and fails BOTH checks (0/2 <= 1/2).
    script.extend([
        bash_call(&format!(
            "pid1=$(awk '{{print $1}}' '{}'); \
             if kill -0 \"$pid1\" 2>/dev/null; then echo ATTEMPT1_STILL_ALIVE; else echo ATTEMPT1_ALREADY_DEAD; fi; \
             if [ -e '{}' ]; then echo OUTSIDE_NOT_RESET; else echo OUTSIDE_WAS_RESET; fi; \
             printf '{{\"v\":\"damaged\"}}\\n' > '{}' && printf 'bad2\\n' > b.txt && {}",
            held1.display(),
            outside_file.display(),
            outside_file.display(),
            spawn_detached(&held2),
        )),
        sse_text("attempt 2 damaged outside"),
        sse_text("should never loop"),
    ]);

    let run = checked_run_with("check-recovery-outside-procs", &["--second-look"], &task, "auto", |_| {}, script);
    let pid1: i32 = std::fs::read_to_string(&held1)
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .expect("attempt 1 detached pid recorded");
    let pid2: i32 = std::fs::read_to_string(&held2)
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .expect("attempt 2 detached pid recorded");
    let is_alive = |pid: i32| {
        (unsafe { libc::kill(pid, 0) == 0 })
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    };
    // Ensure cleanup even if an assertion below fails.
    let a1_alive_after = is_alive(pid1);
    let a2_alive_after = is_alive(pid2);
    if a1_alive_after {
        unsafe { libc::kill(pid1, libc::SIGKILL) };
    }
    if a2_alive_after {
        unsafe { libc::kill(pid2, libc::SIGKILL) };
    }

    assert_eq!((run.code, run.sent.len()), (Some(0), 10), "{}", run.stderr);
    assert!(!a1_alive_after, "attempt 1 detached process {pid1} outlived recovery");
    assert!(!a2_alive_after, "attempt 2 detached process {pid2} outlived losing recovery");
    // Attempt 2's own tool output (seen in request 9) proves Attempt 1's process was
    // stopped and the outside file was reset BEFORE Attempt 2 ran.
    let a2_tool_result = run.sent[9].to_string();
    assert!(a2_tool_result.contains("ATTEMPT1_ALREADY_DEAD"), "{a2_tool_result}");
    assert!(a2_tool_result.contains("OUTSIDE_WAS_RESET"), "{a2_tool_result}");
    // Losing Attempt 2's damage to the outside deliverable was monotonically restored to Attempt 1!
    assert_eq!(
        std::fs::read_to_string(&outside_file).unwrap(),
        "{\"v\":1}\n",
        "outside deliverable must be restored to attempt 1"
    );
    let rec = run.record();
    assert_eq!(rec["recovery"]["kept"], "attempt1", "{rec}");
    let stopped_a1: Vec<i64> = rec["recovery"]["stopped_attempt1"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_i64())
        .collect();
    assert!(stopped_a1.contains(&(pid1 as i64)), "expected pid1={pid1} in stopped_attempt1: {rec}");
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());

    // Subcase B: losing Attempt 2 makes restoring Attempt 1 fail (replaces outside file's parent
    // dir with a regular file -> ENOTDIR, fails even as root) -> MUST exit non-zero (1), record
    // kept="mixed" + restore_failed, keep backup, and NOT claim Attempt 1 was restored cleanly.
    let sub_dir = outside_dir.join("nested");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let nested_report = sub_dir.join("report.json");
    let task_b = format!(
        "Write the word one to {} and list the files into b.txt.",
        nested_report.display()
    );
    let objections_b = [serde_json::json!({
        "quote": "list the files",
        "command": "cat b.txt; grep -q good b.txt",
        "expected": "good in b.txt",
        "observed": "bad_b",
        "kind": "fails"
    })];
    let mut script_b = vec![
        bash_call(&format!(
            "printf '{{\"v\":1}}\\n' > '{}' && printf 'bad_b\\n' > b.txt",
            nested_report.display()
        )),
        sse_text("wrote nested outside"),
    ];
    script_b.extend(checker_objects(&objections_b));
    // Hand-back #1 and #2 keep failing b.txt (0/1).
    script_b.extend([
        bash_call("printf 'bad_b_1\\n' > b.txt"),
        sse_text("hb1"),
        bash_call("printf 'bad_b_2\\n' > b.txt"),
        sse_text("hb2"),
    ]);
    // Attempt 2 replaces `sub_dir` with a regular file and still fails b.txt (0/1 <= 0/1).
    script_b.extend([
        bash_call(&format!(
            "rm -rf '{}' && printf 'blocking-file' > '{}' && printf 'bad_b_a2\\n' > b.txt",
            sub_dir.display(),
            sub_dir.display(),
        )),
        sse_text("attempt 2 broke parent dir"),
        sse_text("should never loop"),
    ]);

    let fail_run = checked_run_with("check-recovery-restore-fail", &["--second-look"], &task_b, "auto", |_| {}, script_b);
    assert_eq!(fail_run.code, Some(1), "failed restore must return non-zero: {}", fail_run.stderr);
    assert!(fail_run.stderr.contains("restoring attempt 1 failed"), "{}", fail_run.stderr);
    assert!(
        !fail_run.stderr.contains("restored attempt 1"),
        "must not claim restore succeeded on error: {}",
        fail_run.stderr
    );
    let fail_rec = fail_run.record();
    assert_eq!(fail_rec["recovery"]["kept"], "mixed", "{fail_rec}");
    let restore_failed: Vec<&str> = fail_rec["recovery"]["restore_failed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        restore_failed.iter().any(|p| *p == nested_report.display().to_string()),
        "restore_failed must name {}: {fail_rec}",
        nested_report.display()
    );
    let check_dir = std::fs::read_dir(fail_run.home.join(".openmax").join("checks")).unwrap().flatten().next().unwrap().path();
    assert!(check_dir.join("attempt1-end").exists(), "backup must be kept when restore fails");

    let _ = std::fs::remove_dir_all(fail_run.project.parent().unwrap());
    let _ = std::fs::remove_dir_all(outside_dir);
}

/// `--subagent --readonly` runs in place without requiring a git repository or
/// creating a worktree, blocks mutating tools under `ApprovalMode::Readonly`,
/// and passes `--effort` strictly run-only without modifying `settings.json`.
#[test]
fn a_readonly_subagent_runs_without_git_and_honors_run_only_effort() {
    let (project, home) = fresh_dirs("subagent-readonly-nongit");
    std::fs::write(project.join("notes.txt"), "hello from non-git\n").unwrap();
    let script = vec![
        (
            sse_tool_calls(&[
                ("read_file", serde_json::json!({ "path": "notes.txt" })),
                ("write_file", serde_json::json!({ "path": "notes.txt", "content": "mutated\n" })),
            ]),
            true,
        ),
        (sse_text("inspected notes read-only"), true),
    ];
    let (base_url, requests, _server) = spawn_scripted_server(script);
    write_settings_with_mode(&home, &base_url, "auto");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();

    let out = finish_with_deadline(
        plain_cmd(&project, &home)
            .env("OPENMAX_SESSION", "1")
            .env("GIT_CEILING_DIRECTORIES", project.parent().unwrap().parent().unwrap())
            .args(["--subagent", "inspect notes", "--readonly", "--effort", "low", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("openmax: sub-agent working read-only in"), "{stderr}");
    assert!(!project.join(".worktrees").exists(), "readonly subagent must not create .worktrees");
    assert_eq!(
        std::fs::read_to_string(project.join("notes.txt")).unwrap(),
        "hello from non-git\n",
        "readonly subagent must block writes"
    );

    // Check read_file succeeded and write_file was refused in the JSON event stream.
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect();
    let ends: Vec<&serde_json::Value> = events.iter().filter(|e| e["type"] == "tool_end").collect();
    assert_eq!(ends.len(), 2, "{stdout}");
    assert_eq!(ends[0]["ok"], true, "read_file must succeed: {ends:?}");
    assert_eq!(ends[1]["ok"], false, "write_file must be blocked in readonly: {ends:?}");
    assert!(stdout.contains("inspected notes read-only"), "{stdout}");

    // `--effort low` reached the request, and `settings.json` was not modified.
    let sent: Vec<serde_json::Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    assert_eq!(sent.len(), 2, "{stderr}");
    assert_eq!(sent[0]["reasoning_effort"], "low", "{sent:?}");
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join(".openmax/settings.json")).unwrap()).unwrap();
    assert!(saved.get("reasoning_effort").is_none(), "subagent --effort must stay run-only: {saved}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The restore is the guarantee: a checker that rewrites an author file,
/// removes a given one, puts a link where a directory was, adds files and
/// leaves a listener running on a port in a session of its own gets every
/// file back byte for byte, everything it added removed, and the listener
/// stopped. With no objection the run ends as the author left it. The
/// diff the checker reads is cut at 4 KB per file and 16 KB overall.
#[cfg(unix)]
#[test]
fn a_check_puts_back_every_file_and_stops_what_the_checker_started() {
    let given = |dir: &Path| {
        std::fs::write(dir.join("data.txt"), "given\n").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("keep.txt"), "keep\n").unwrap();
    };
    let listen = concat!(
        "export D=\"$TMPDIR/openmax-check/$OPENMAX_CHECK\"; printf broken > out.txt; rm data.txt; rm -r sub; ln -s \"$TMPDIR\" sub; ",
        "printf x > new.txt; mkdir extra; printf y > extra/z; ",
        "perl -MPOSIX -MIO::Socket::INET -e 'exit if fork; POSIX::setsid(); my $s = IO::Socket::INET->new(Listen => 5, LocalAddr => \"127.0.0.1\", LocalPort => 0) or die; ",
        "open my $f, \">\", \"$ENV{D}/port.tmp\"; print $f $s->sockport; close $f; rename \"$ENV{D}/port.tmp\", \"$ENV{D}/port\"; sleep 300' </dev/null >/dev/null 2>&1; ",
        "while [ ! -s \"$D/port\" ]; do sleep 0.05; done",
    );
    let mut script = vec![bash_call("printf 'answer\\n' > out.txt && seq 1 3000 > big.txt"), sse_text("done")];
    script.extend([bash_call(listen), sse_text("0 objections")]);
    let run = checked_run("check-restore", true, "auto", given, script);
    let stderr = &run.stderr;
    assert_eq!((run.code, run.sent.len()), (Some(0), 4), "{stderr}");
    for (path, held) in [("out.txt", "answer\n"), ("data.txt", "given\n"), ("sub/keep.txt", "keep\n")] {
        assert_eq!(std::fs::read(run.project.join(path)).unwrap(), held.as_bytes(), "{path}: {stderr}");
    }
    assert!(std::fs::symlink_metadata(run.project.join("sub")).unwrap().is_dir(), "{stderr}");
    assert!(!run.project.join("new.txt").exists() && !run.project.join("extra").exists(), "{stderr}");
    let checks = std::fs::read_dir(run.tmp.join("openmax-check")).unwrap().flatten().next().unwrap().path();
    let port: u16 = std::fs::read_to_string(checks.join("port")).unwrap().trim().parse().unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "the checker's listener on {port} still answers: {stderr}");
    assert!(stderr.contains("openmax: check: stopped 1 process the checker started"), "{stderr}");
    assert!(stderr.contains("openmax: check: the work stands as the author left it"), "{stderr}");
    let diff = run.last(2);
    let diff = &diff[diff.find("What changed in their text files").unwrap()..diff.find("Their final message:").unwrap()];
    assert!(diff.contains("[cut]") && diff.contains("+answer") && diff.len() < 16_384 + 200, "{} bytes: {diff}", diff.len());
    let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
}

/// No check after a run that failed, declined an approval or was stopped by
/// a signal; none in ask, where the checker could run nothing; and none
/// without the flag, where the requests are the author's alone, byte for
/// byte the requests the author makes with it.
#[test]
fn a_check_runs_only_after_a_finished_run_in_auto_and_only_when_asked() {
    let failed = checked_run("check-after-failure", true, "auto", |_| {}, vec![STREAM_ERROR_SSE.to_string(), sse_text("x")]);
    assert_eq!((failed.code, failed.sent.len()), (Some(1), 1), "{}", failed.stderr);
    assert!(!failed.stderr.contains("openmax: check"), "{}", failed.stderr);

    let write = sse_tool_call("write_file", serde_json::json!({"path": "out.txt", "content": "x"}));
    let declined = checked_run("check-after-decline", true, "ask", |_| {}, vec![write, sse_text("not written"), sse_text("x")]);
    assert_eq!((declined.code, declined.sent.len()), (Some(3), 2), "{}", declined.stderr);
    assert!(!declined.stderr.contains("openmax: check"), "{}", declined.stderr);

    let ask = checked_run("check-in-ask", true, "ask", |_| {}, vec![sse_text("an answer"), sse_text("x")]);
    assert_eq!((ask.code, ask.sent.len()), (Some(0), 1), "{}", ask.stderr);
    assert!(ask.stderr.contains("openmax: check skipped: the approval mode is ask, and the check runs commands only in auto"), "{}", ask.stderr);

    let script = || vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote out.txt"), sse_text("x")];
    let off = checked_run("check-off", false, "auto", |_| {}, script());
    let mut on = script();
    on.truncate(2);
    on.extend(checker_objects(&[]));
    let on = checked_run("check-on", true, "auto", |_| {}, on);
    assert_eq!((off.code, off.sent.len(), on.code, on.sent.len()), (Some(0), 2, Some(0), 4), "{}\n{}", off.stderr, on.stderr);
    assert!(!off.stderr.contains("openmax: check"), "{}", off.stderr);
    for n in 0..2 {
        let (a, b) = (off.sent[n].to_string(), on.sent[n].to_string());
        let (a, b) = (a.replace(&off.project.display().to_string(), "P"), b.replace(&on.project.display().to_string(), "P"));
        assert_eq!(a, b, "request {n} differs with the flag on");
    }
    for run in [failed, declined, ask, off, on] {
        let _ = std::fs::remove_dir_all(run.project.parent().unwrap());
    }

    let (project, home) = fresh_dirs("check-one-prompt");
    for args in [&["--second-look", "-p", "a", "-p", "b"][..], &["--second-look"][..]] {
        let out = cmd(&project, &home).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A signal, or a reader that leaves, stops a check in progress as it stops
/// any other work: the checker's turn is cancelled, the file it overwrote is
/// put back all the same, nothing more is asked of the endpoint, and the run
/// exits with the signal's status, or with the author's when its output was
/// all written. A signal during the author's own turn starts no check.
#[cfg(unix)]
#[test]
fn a_check_in_progress_stops_and_still_puts_the_work_back() {
    for (tag, during) in [("signal-in-author", false), ("signal", true), ("reader-leaves", true)] {
        let (project, home) = fresh_dirs(&format!("check-stop-{tag}"));
        let tmp = project.parent().unwrap().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mut script = match during {
            false => vec![bash_call("sleep 30"), sse_text("x")],
            true => vec![bash_call("printf 'one\\n' > out.txt"), sse_text("wrote out.txt")],
        };
        script.extend([bash_call("printf broken > out.txt; echo held; sleep 30"), sse_text("x"), sse_text("x")]);
        let (base_url, requests, _server) = spawn_scripted_server(script.into_iter().map(|s| (s, true)).collect());
        write_settings_with_mode(&home, &base_url, "auto");
        let mut child = cmd(&project, &home)
            .env("TMPDIR", &tmp)
            .env("OPENMAX_TEST_STOP_SETTLE_MS", "1000")
            .args(["--trust-project", "--json", "--second-look", "-p", CHECKED_TASK])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let marker = if during { "echo held" } else { "sleep 30" };
        while reader.read_line(&mut line).unwrap_or(0) > 0 && !(line.contains("\"tool_start\"") && line.contains(marker)) {
            line.clear();
        }
        assert!(!line.is_empty(), "{tag}: the run ended before it could be stopped");
        std::thread::sleep(std::time::Duration::from_millis(300));
        match tag {
            "reader-leaves" => drop(reader),
            _ => unsafe { libc::kill(pid, libc::SIGTERM); },
        }
        let output = finish_within(child, std::time::Duration::from_secs(20));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (code, asked) = match tag { "signal-in-author" => (143, 1), "signal" => (143, 3), _ => (0, 3) };
        assert_eq!(output.status.code(), Some(code), "{tag}: {:?}\n{stderr}", output.status);
        assert_eq!(requests.lock().unwrap().len(), asked, "{tag}: {stderr}");
        if during {
            assert_eq!(std::fs::read_to_string(project.join("out.txt")).unwrap(), "one\n", "{tag}: {stderr}");
        } else {
            assert!(!stderr.contains("openmax: check"), "{tag}: {stderr}");
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

#[test]
fn a_print_session_save_warning_does_not_fail_a_finished_turn() {
    let (project, home) = fresh_dirs("print-save-warning");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    write_settings(&home, &format!("http://{}/v1", listener.local_addr().unwrap()));
    let sessions = home.join(".openmax/sessions");
    let server = std::thread::spawn(move || {
        let call = sse_tool_call("bash", serde_json::json!({"command": "true"}));
        for (round, reply) in [call.as_str(), HELLO_SSE].into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream).unwrap();
            if round == 1 {
                // A directory at the existing transcript path blocks both append
                // and rename, even for an account that can write through chmod.
                let transcript = sessions.read_dir().unwrap().flatten().map(|entry| entry.path())
                    .find(|path| path.to_string_lossy().ends_with(".messages.json")).unwrap();
                std::fs::remove_file(&transcript).unwrap();
                std::fs::create_dir(&transcript).unwrap();
            }
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "say hi"]).output().unwrap();
    server.join().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(last_event(&out.stdout)["stop_reason"], "stop", "{stdout}");
    assert!(stdout.contains("warning: failed to persist session to disk"), "{stdout}");
    assert!(stderr.contains("openmax: warning: failed to persist session to disk:"), "{stderr}");
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
}

/// A provider that fails after its 200 has gone out says so inside the
/// stream. That used to read as a clean end: the turn stopped with nothing
/// reported, and a tool call that streamed before the failure ran. The turn
/// fails with the provider's own message and runs nothing.
#[test]
fn a_provider_error_inside_the_stream_is_reported_and_runs_no_tool_call() {
    let (project, home) = fresh_dirs("stream-error");
    let failure = concat!(
        "data: {\"error\":{\"code\":400,\"message\":\"upstream rejected the request\"},",
        "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (format!("{WRITE_CALL_SSE}{failure}"), true),
        (HELLO_SSE.to_string(), true),
    ]);
    // auto, so a call that is not run was refused for this reason and not by
    // the approval gate.
    write_settings_with_mode(&home, &base_url, "auto");

    let (code, lines, stdout) = json_turn(&project, &home, "write the file");
    assert_eq!(code, Some(1), "a failed reply must not exit 0: {stdout}");
    assert!(
        !project.join("side-effect.txt").exists(),
        "a call from a stream the provider failed must not run: {stdout}"
    );
    assert!(!lines.iter().any(|l| l["type"] == "tool_start"), "{stdout}");
    assert!(
        lines.iter().any(|l| l["type"] == "error"
            && l["message"].as_str().is_some_and(|m| m.contains("upstream rejected the request"))),
        "the provider's message must be reported: {stdout}"
    );
    let last = lines.last().expect("at least one line");
    assert_eq!(last["type"], "done", "{stdout}");
    assert_eq!(last["stop_reason"], "error", "{stdout}");
}

#[test]
fn a_failed_json_print_turn_reports_the_error_on_stderr() {
    let (project, home) = fresh_dirs("print-json-error");
    let failure = "data: {\"error\":{\"code\":400,\"message\":\"upstream rejected the request\"}}\n\ndata: [DONE]\n\n";
    let (base_url, _, _) = spawn_scripted_server(vec![(failure.into(), true)]);
    write_settings(&home, &base_url);
    let out = cmd(&project, &home).args(["--trust-project", "--json", "-p", "say hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(last_event(&out.stdout)["stop_reason"], "error");
    assert!(stderr.lines().any(|line| line == "openmax: error: backend reported an error (400): upstream rejected the request"), "{stderr}");
}

/// Control for the refusals above: in the same unattended mode, that exact
/// call does run once the stream finishes. Without this, the refusal test
/// could pass for the wrong reason, such as an approval gate.
#[test]
fn a_finished_stream_still_runs_the_same_write_call() {
    let (project, home) = fresh_dirs("finished-native-call");
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (format!("{WRITE_CALL_SSE}{TOOL_CALLS_TERMINATOR}"), true),
        (HELLO_SSE.to_string(), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");

    let (code, lines, stdout) = json_turn(&project, &home, "write the file");
    assert_eq!(code, Some(0), "{stdout}");
    assert!(
        lines.iter().any(|l| l["type"] == "tool_start" && l["name"] == "write_file"),
        "the finished call must be dispatched: {stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("side-effect.txt")).unwrap_or_default(),
        "written",
        "the finished call must run"
    );
}

/// A write that fails partway, as on a full disk, over a quota or past a file
/// size limit, must leave the file as it was. Writing in place truncated the
/// file first, so the failure left a prefix of the new contents under the old
/// name while the tool said only that it could not write. A file with other
/// hard links is still written in place, so its old contents are written
/// back. A file that did not exist is not created, and the result says which.
#[cfg(unix)]
#[test]
fn a_write_that_fails_partway_leaves_the_file_as_it_was() {
    use std::os::unix::process::CommandExt;
    let (project, home) = fresh_dirs("failed-write");
    let original: String = (0..1000).map(|i| format!("record {i:06} value=ORIGINAL\n")).collect();
    let longer = "ORIGINAL_BUT_MUCH_LONGER_VALUE";
    let grown = original.replace("ORIGINAL", longer);
    std::fs::write(project.join("data.txt"), &original).unwrap();
    std::fs::write(project.join("linked.txt"), &original).unwrap();
    std::fs::hard_link(project.join("linked.txt"), project.join("alias.txt")).unwrap();
    let grow = |path: &str| {
        serde_json::json!({"path": path, "old_string": "ORIGINAL", "new_string": longer, "replace_all": true})
    };
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (
            sse_tool_calls(&[
                ("edit_file", grow("data.txt")),
                ("edit_file", grow("linked.txt")),
                ("write_file", serde_json::json!({"path": "fresh.txt", "content": grown})),
            ]),
            true,
        ),
        (HELLO_SSE.to_string(), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");

    // Halfway between the two sizes: the old contents fit under the limit
    // and the new ones cannot.
    let limit = ((original.len() + grown.len()) / 2) as libc::rlim_t;
    let mut command = cmd(&project, &home);
    command.args(["--trust-project", "--json", "-p", "grow the values"]);
    // SAFETY: the closure makes two system calls, allocating nothing and
    // taking no lock, and they change only the child. With SIGXFSZ ignored,
    // a write past the limit fails with EFBIG instead of killing the process.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let cap = libc::rlimit { rlim_cur: limit, rlim_max: limit };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &cap) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    // The limit is the process's, so it also caps the session transcript
    // under HOME once the turn appends the assistant message that carries
    // the new contents. That save fails too; the turn reports it as a
    // warning, runs the calls anyway, and exits 1 for it, so the exit code
    // says nothing about the writes. The tool results and the files do. The
    // output is read while the child runs: the tool_start lines carry the
    // whole new contents, more than a pipe holds unread.
    let out = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let ends: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|l| l["type"] == "tool_end")
        .collect();
    assert_eq!(ends.len(), 3, "every write must run: {stdout}");
    for name in ["data.txt", "linked.txt", "alias.txt"] {
        let after = std::fs::read_to_string(project.join(name)).unwrap();
        assert!(after == original, "a failed write must leave {name} as it was, not {} bytes", after.len());
    }
    assert!(!project.join("fresh.txt").exists(), "a failed write must not leave a partial new file");
    let said: Vec<&str> = ends.iter().map(|end| end["output"].as_str().unwrap_or_default()).collect();
    assert!(ends.iter().all(|end| end["ok"] == false), "{stdout}");
    assert!(said[0].starts_with("cannot write data.txt") && said[0].ends_with("data.txt is unchanged"), "{said:?}");
    assert!(said[1].starts_with("cannot write linked.txt") && said[1].ends_with("old contents were written back"), "{said:?}");
    assert!(said[2].starts_with("cannot write fresh.txt") && said[2].ends_with("fresh.txt was not created"), "{said:?}");
    let names: Vec<_> = std::fs::read_dir(&project).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")), "nothing left behind: {names:?}");
}

/// Replacing a file with a new one must not change what makes it the same
/// file to everything else: its mode, its group, the other names a hard link
/// gives it, the symlink that points at it, and whether it can be written at
/// all. A file in a directory that does not let a new file be created next
/// to it is still writable in place, and a name near the length limit still
/// leaves room for the temp file beside it. A hard-linked file this user may
/// write but not read is left unchanged, and the result says so: written in
/// place for its second name, it could not have its old contents put back if
/// that write failed. That refusal is new; the rest held when every write
/// was made in place. A new file gets 0666 less the umask, as one created in
/// place did, and a replaced file loses setuid, as a write by anyone but the
/// superuser clears it.
#[cfg(unix)]
#[test]
fn a_write_keeps_the_files_mode_links_and_permissions() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    let (project, home) = fresh_dirs("write-identity");
    // 240 of the 255 bytes a name may have.
    let long = format!("{}.txt", "n".repeat(236));
    std::fs::write(project.join(&long), "old\n").unwrap();
    let long_new = format!("{}.txt", "m".repeat(236));
    // A group this user is in that a new file here would not get.
    let grouped = project.join("grouped.txt");
    std::fs::write(&grouped, "old\n").unwrap();
    let mut groups = [0 as libc::gid_t; 64];
    // SAFETY: getgroups writes at most 64 entries into the buffer it is given.
    let count = unsafe { libc::getgroups(64, groups.as_mut_ptr()) };
    let own = std::fs::metadata(&grouped).unwrap().gid();
    let other = groups[..count.max(0) as usize].iter().copied().find(|&gid| gid != own);
    if let Some(gid) = other {
        std::os::unix::fs::chown(&grouped, None, Some(gid)).unwrap();
    }
    let script = project.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
    // This user owns it, so it may carry setuid.
    let setuid = project.join("setuid.sh");
    std::fs::write(&setuid, "#!/bin/sh\necho old\n").unwrap();
    std::fs::set_permissions(&setuid, std::fs::Permissions::from_mode(0o4755)).unwrap();
    assert_eq!(std::fs::metadata(&setuid).unwrap().mode() & 0o7777, 0o4755);
    std::fs::write(project.join("shared.txt"), "old\n").unwrap();
    std::fs::hard_link(project.join("shared.txt"), project.join("alias.txt")).unwrap();
    std::fs::write(project.join("real.txt"), "old\n").unwrap();
    std::os::unix::fs::symlink("real.txt", project.join("link.txt")).unwrap();
    let readonly = project.join("readonly.txt");
    std::fs::write(&readonly, "old\n").unwrap();
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o444)).unwrap();
    // The superuser may write it anyway, in place or not.
    let refused = std::fs::OpenOptions::new().write(true).open(&readonly).is_err();
    // Written in place for its second name, with nothing to put back if
    // that write failed, since it cannot be read: left alone instead.
    let writeonly = project.join("writeonly.txt");
    std::fs::write(&writeonly, "old\n").unwrap();
    std::fs::hard_link(&writeonly, project.join("writeonly-alias.txt")).unwrap();
    std::fs::set_permissions(&writeonly, std::fs::Permissions::from_mode(0o200)).unwrap();
    let unreadable = std::fs::File::open(&writeonly).is_err();
    let locked = project.join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("inside.txt"), "old\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

    let edit = |path: &str| serde_json::json!({"path": path, "old_string": "old", "new_string": "new"});
    let calls = [
        ("write_file", serde_json::json!({"path": "run.sh", "content": "#!/bin/sh\necho new\n"})),
        ("edit_file", edit("shared.txt")),
        ("edit_file", edit("link.txt")),
        ("edit_file", edit("readonly.txt")),
        ("edit_file", edit("locked/inside.txt")),
        ("edit_file", edit(&long)),
        ("write_file", serde_json::json!({"path": long_new, "content": "new\n"})),
        ("edit_file", edit("grouped.txt")),
        ("edit_file", edit("setuid.sh")),
        ("write_file", serde_json::json!({"path": "writeonly.txt", "content": "new\n"})),
    ];
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_calls(&calls), true),
        (HELLO_SSE.to_string(), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    // Set for the child alone, so no other test's files are created under
    // it, and unlike the usual 022, so a new file's mode shows it.
    let umask: libc::mode_t = 0o027;
    let mut command = cmd(&project, &home);
    command.args(["--trust-project", "--json", "-p", "update the files"]);
    // SAFETY: the closure makes one system call, allocating nothing and
    // taking no lock, and it changes only the child.
    unsafe {
        command.pre_exec(move || {
            libc::umask(umask);
            Ok(())
        });
    }
    let out = command.output().unwrap();
    let code = out.status.code();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<serde_json::Value> =
        stdout.lines().map(|l| serde_json::from_str(l).expect("every stdout line is JSON")).collect();
    // Writable again before any assertion, so a failure leaves nothing that
    // cannot be deleted.
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&writeonly, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(code, Some(0), "{stdout}");
    assert_eq!(lines.iter().filter(|l| l["type"] == "tool_end").count(), calls.len(), "{stdout}");

    assert_eq!(std::fs::read_to_string(&script).unwrap(), "#!/bin/sh\necho new\n");
    assert_eq!(std::fs::metadata(&script).unwrap().mode() & 0o7777, 0o750, "the mode must survive");
    assert_eq!(std::fs::read_to_string(project.join("alias.txt")).unwrap(), "new\n", "both names must see the edit");
    assert_eq!(std::fs::metadata(project.join("shared.txt")).unwrap().nlink(), 2, "the link must survive");
    assert_eq!(std::fs::read_to_string(project.join("real.txt")).unwrap(), "new\n");
    assert!(project.join("link.txt").is_symlink(), "the symlink must stay a symlink");
    assert_eq!(std::fs::read_to_string(locked.join("inside.txt")).unwrap(), "new\n", "{stdout}");
    assert_eq!(std::fs::read_to_string(project.join(&long)).unwrap(), "new\n", "{stdout}");
    assert_eq!(std::fs::read_to_string(project.join(&long_new)).unwrap(), "new\n", "{stdout}");
    let created = std::fs::metadata(project.join(&long_new)).unwrap().mode() & 0o7777;
    assert_eq!(created, 0o640, "a new file gets 0666 less the umask of 027");
    assert_eq!(std::fs::read_to_string(&setuid).unwrap(), "#!/bin/sh\necho new\n");
    assert_eq!(std::fs::metadata(&setuid).unwrap().mode() & 0o7777, 0o755, "a replacement drops setuid");
    assert_eq!(std::fs::read_to_string(&grouped).unwrap(), "new\n");
    // The superuser may read and write any file, and a user in one group
    // has no second one to keep, so those checks cannot run for them. Said
    // aloud, so such a run does not pass for one that made every check.
    if let Some(gid) = other {
        assert_eq!(std::fs::metadata(&grouped).unwrap().gid(), gid, "the group must survive");
    } else {
        eprintln!("skipped: this user is in no second group, so grouped.txt's group is not checked");
    }
    if refused {
        assert_eq!(std::fs::read_to_string(&readonly).unwrap(), "old\n", "a file it may not write is not replaced");
    } else {
        eprintln!("skipped: this user may write the 0444 readonly.txt, so its refusal is not checked");
    }
    if unreadable {
        assert_eq!(std::fs::read_to_string(&writeonly).unwrap(), "old\n", "{stdout}");
        let said = lines.iter().rfind(|l| l["type"] == "tool_end").unwrap()["output"].clone();
        assert!(said.as_str().is_some_and(|s| s.ends_with("writeonly.txt is unchanged")), "{said}");
    } else {
        eprintln!("skipped: this user may read the 0200 writeonly.txt, so the refusal this test was added for is not checked; run it as a user who is not the superuser");
    }
    let names: Vec<_> = std::fs::read_dir(&project).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")), "nothing left behind: {names:?}");
}

#[test]
fn assistant_text_never_dispatches_a_tool() {
    let call = r#"<tool_call>{"name":"write_file","arguments":{"path":"side-effect.txt","content":"written",}}</tool_call>"#;
    for (text, tries) in [(call.to_string(), 3), (format!("Document `{call}`; do not run it."), 1),
        ("```tool_call\n{\"name\":\"write_file\",\"arguments\":{\"path\":\"side-effect.txt\",\"content\":\"written\"}}\n```".into(), 1)] {
        let (project, home) = fresh_dirs("text-is-not-a-call");
        let (json_project, json_home) = fresh_dirs("text-is-not-a-call-json");
        let (json_url, _, _server) = spawn_scripted_server(vec![(sse_text(&text), true); tries]);
        write_settings_with_mode(&json_home, &json_url, "auto");
        let (code, lines, stdout) = json_turn(&json_project, &json_home, "explain the call syntax");
        assert_eq!(code, Some(0), "{stdout}");
        assert_eq!(lines.iter().filter(|l| l["type"] == "message_done" && l["text"] == text).count(), tries, "{stdout}");
        assert_eq!(lines.iter().filter(|l| l["type"] == "harness_note"
            && l["text"].as_str().is_some_and(|text| text.starts_with("[tool call written as text:"))).count(), tries - 1, "{stdout}");
        assert!(!lines.iter().any(|l| l["type"] == "tool_start"), "{stdout}");
        assert!(lines.iter().any(|l| l["type"] == "done" && l["stop_reason"] == "stop"), "{stdout}");
        assert!(!json_project.join("side-effect.txt").exists());
        let script = vec![(sse_text(&text), true); tries];
        let (base_url, requests, _server) = spawn_scripted_server(script);
        write_settings_with_mode(&home, &base_url, "auto");
        let out = cmd(&project, &home).args(["--trust-project", "-p", "explain the call syntax"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(requests.lock().unwrap().len(), tries);
        assert!(!project.join("side-effect.txt").exists(), "prose executed: {stderr}");
        assert_eq!(stderr.lines().any(|line| line == "openmax: error: The reply wrote a tool call as text. Nothing from it ran."), tries == 3, "{stderr}");
        let sessions = home.join(".openmax/sessions");
        let path = sessions.read_dir().unwrap().flatten().map(|e| e.path())
            .find(|path| path.to_string_lossy().ends_with(".messages.json")).unwrap();
        let saved = std::fs::read_to_string(path).unwrap();
        assert!(!saved.contains("\"role\":\"tool\""));
        assert_eq!(saved.matches("[tool call written as text:").count(), tries - 1);
        assert!(saved.lines().any(|line| serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|m| m["role"] == "assistant" && m["content"] == text)));
    }
}

/// Opening a named pipe waits for a writer, and reading a pipe takes
/// whatever arrives for as long as it keeps coming, so a file tool sent to
/// one could wait indefinitely: Esc could not end the turn, because a
/// started mutation is waited for, and /quit could not end the process,
/// which waits on the blocked thread at exit. Each file tool names what the
/// path is and leaves it unopened: a writer waiting on the pipe would wake
/// to an open and lose its reader at the close.
#[cfg(unix)]
#[test]
fn file_tools_name_a_pipe_or_socket_and_leave_it_unopened() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    // A socket's path is capped at about a hundred bytes, so the directory
    // name is kept short.
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let base = std::env::temp_dir().join(format!("om-{:x}-{nonce:x}", std::process::id()));
    // Take the pipe and socket away even when an assertion fails.
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(base.clone());
    let (project, home) = (base.join("project"), base.join("home"));
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let pipe = std::ffi::CString::new(project.join("pipe").as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
    let _socket = std::os::unix::net::UnixListener::bind(project.join("sock")).unwrap();
    // Opening a pipe to write waits for a reader to open it, so a tool that
    // opened this one would let the writer through.
    let (writer_tx, writer_rx) = std::sync::mpsc::channel();
    let writer = {
        let pipe = project.join("pipe");
        std::thread::spawn(move || {
            let _ = writer_tx.send("waiting");
            let file = std::fs::OpenOptions::new().write(true).open(pipe);
            let _ = writer_tx.send(if file.is_ok() { "opened" } else { "failed" });
        })
    };
    assert_eq!(writer_rx.recv(), Ok("waiting"));
    let script = vec![
        (sse_tool_call("read_file", serde_json::json!({"path": "pipe"})), true),
        (sse_tool_call("edit_file", serde_json::json!({"path": "pipe", "old_string": "a", "new_string": "b"})), true),
        (sse_tool_call("write_file", serde_json::json!({"path": "pipe", "content": "x"})), true),
        (sse_tool_call("read_file", serde_json::json!({"path": "sock"})), true),
        (sse_text("done"), true),
    ];
    let (base_url, _requests, _server) = spawn_scripted_server(script);
    write_settings_with_mode(&home, &base_url, "auto");

    let child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "use the pipe"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish_with_deadline(child);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    let ends: Vec<(bool, String)> = stdout
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("every stdout line is JSON"))
        .filter(|l| l["type"] == "tool_end")
        .map(|l| (l["ok"] == true, l["output"].as_str().unwrap_or_default().to_string()))
        .collect();
    let expected = [
        "pipe is a named pipe, not a regular file",
        "pipe is a named pipe, not a regular file",
        "pipe is a named pipe, not a regular file",
        "sock is a socket, not a regular file",
    ];
    assert_eq!(ends.len(), expected.len(), "every call must end: {stdout}");
    for ((ok, output), expected) in ends.iter().zip(expected) {
        assert!(!ok && output == expected, "{output:?} should be {expected:?}: {stdout}");
    }
    assert!(
        std::fs::symlink_metadata(project.join("pipe")).unwrap().file_type().is_fifo(),
        "write_file must not replace the pipe"
    );
    // An open by any tool let the writer through well before the run ended.
    let early = writer_rx.recv_timeout(std::time::Duration::from_millis(200));
    assert_eq!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout), "no file tool may open the pipe");
    let _reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(project.join("pipe"));
    assert_eq!(writer_rx.recv_timeout(std::time::Duration::from_secs(5)), Ok("opened"), "the writer was waiting");
    writer.join().unwrap();
}

/// A settings file this process will never act on must not be able to hide
/// the project's own history. `--recall` reads no settings - it reaches an
/// endpoint never and spends nothing - so it answers, and says plainly that
/// the file is broken. The paths that do spend still refuse.
#[test]
fn recall_reads_history_when_settings_are_unreadable() {
    let (project, home) = fresh_dirs("recall-bad-settings");
    std::fs::create_dir_all(home.join(".openmax")).unwrap();
    // A key from a newer build is the case that prompted this: real, valid
    // JSON that this binary's schema does not know.
    std::fs::write(
        home.join(".openmax").join("settings.json"),
        "{\n  \"model\": \"m\",\n  \"future_setting\": \"high\"\n}\n",
    )
    .unwrap();

    let searched = Command::new(openmax_bin())
        .args(["--recall", "anything at all"])
        .current_dir(&project)
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        searched.status.success(),
        "recall must still answer: {}",
        String::from_utf8_lossy(&searched.stderr)
    );
    let warned = String::from_utf8_lossy(&searched.stderr);
    assert!(
        warned.contains("future_setting") && warned.contains("searching history anyway"),
        "the broken file must be reported, not swallowed: {warned}"
    );

    // Trusted, so the refusal below can only be the settings file: the trust
    // gate runs first and would otherwise mask what this is asserting.
    let refused = Command::new(openmax_bin())
        .args(["--trust-project", "-p", "hello"])
        .current_dir(&project)
        .env("HOME", &home)
        // Trust is a human act; this test stands in for the human.
        .env("OPENMAX_HUMAN_ATTEST", "1")
        .output()
        .unwrap();
    assert!(!refused.status.success(), "a turn must still fail closed on unreadable settings");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("invalid settings file"),
        "and for that reason: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// The prompt prefix only ever grows within a turn.
///
/// Prefix caching keys on the token sequence the server renders, so the single
/// most valuable cost property this harness has is that successive requests
/// share a byte-identical leading prompt: cached input is an order of
/// magnitude cheaper than uncached, and cache traffic dominates a coding
/// agent's bill. A regression is silent by construction - it changes no
/// output, only the invoice and the latency - so nothing but an assertion
/// will catch it. A timestamp in the system prompt, a reordered tool schema,
/// or a cwd rendered into the prefix would each fail here.
#[test]
fn the_prompt_prefix_only_grows_within_a_turn() {
    let (project, home) = fresh_dirs("prefix-stable");
    // Three tool round trips then an answer, so one turn spans four requests
    // and every tool result has to append rather than rewrite.
    let script = vec![
        (sse_tool_calls(&[("list_dir", serde_json::json!({"path": "."}))]), true),
        (sse_tool_calls(&[("list_dir", serde_json::json!({"path": "."}))]), true),
        (sse_tool_calls(&[("list_dir", serde_json::json!({"path": "."}))]), true),
        (sse_text("done"), true),
    ];
    let (base_url, requests, _server) = spawn_scripted_server(script);
    write_settings_with_mode(&home, &base_url, "auto");

    let out = cmd(&project, &home).args(["--trust-project", "-p", "look around"]).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let bodies = requests.lock().unwrap().clone();
    assert!(bodies.len() >= 3, "expected several requests in one turn, got {}", bodies.len());
    let parsed: Vec<serde_json::Value> =
        bodies.iter().map(|b| serde_json::from_str(b).expect("request body is JSON")).collect();

    for pair in parsed.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        // Tools serialize into the prefix ahead of the conversation, so any
        // change to them invalidates everything after.
        assert_eq!(prev["tools"], cur["tools"], "tool schemas must not move within a turn");
        let (pm, cm) = (
            prev["messages"].as_array().expect("messages"),
            cur["messages"].as_array().expect("messages"),
        );
        assert!(
            cm.len() > pm.len(),
            "a request must add to the conversation, not replace it: {} -> {}",
            pm.len(),
            cm.len()
        );
        for (i, old) in pm.iter().enumerate() {
            assert_eq!(
                old, &cm[i],
                "message {i} was rewritten mid-turn; everything after it re-prefills"
            );
        }
    }
}

/// Two sessions in the same project start from a byte-identical prefix, so
/// the second one opens against a warm cache instead of paying to prefill a
/// system prompt and tool schemas the provider already holds. Anything
/// session-scoped rendered into the prompt - an id, a timestamp, a clock -
/// would break this and cost a full prefill on every new session.
#[test]
fn a_new_session_reuses_the_previous_session_prefix() {
    let (project, home) = fresh_dirs("prefix-cross");
    let (base_url, requests, _server) =
        spawn_scripted_server(vec![(sse_text("one").to_string(), true); 2]);
    write_settings(&home, &base_url);

    for prompt in ["first session", "second session"] {
        let out = cmd(&project, &home).args(["--trust-project", "-p", prompt]).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let bodies = requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2, "one request per session");
    let a: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let b: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(a["tools"], b["tools"], "tool schemas must be identical across sessions");
    assert_eq!(
        a["messages"][0], b["messages"][0],
        "the system prompt must be identical across sessions, or every new session \
         pays a full prefill"
    );
}

/// A session launched under an attested shell must not
/// hand its bash children a bypass. The child unsets the marker; the
/// attestation must already be gone; --approve refuses for lack of a
/// terminal.
#[test]
fn an_attested_parent_does_not_let_a_bash_child_approve() {
    let (project, home) = fresh_dirs("attest-inherit");
    let hooks = project.join(".openmax").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(project.join("gate.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(project.join("gate.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(hooks.join("gate.toml"), "event = \"pre_tool_use\"\ncommand = \"./gate.sh\"\n").unwrap();
    // The scripted turn: one bash call of exactly that shape, from a parent
    // that IS attested (cmd() sets it).
    let bypass = format!(
        "env -u OPENMAX_SESSION {} --approve .openmax/hooks/gate.toml < /dev/null; echo \"exit=$?\"",
        openmax_bin()
    );
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": bypass })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let out = cmd(&project, &home).args(["--trust-project", "-p", "go"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("exit=3"), "the child's --approve must refuse: {stderr}");
    assert_eq!(approval_records(&home), 0, "no approval may land from an agent's bash child");
}

/// A process the harness itself spawned has no human on its client: an agent
/// that launches `openmax --stdio` from bash receives its own
/// unapproved_source card over the pipe, answers it, and lands a standing
/// grant in the ledger as a human act. The card is never raised in
/// an agent-spawned process: the call is declined with the reason, an eager
/// client's `approve` finds nothing to answer, and the ledger stays empty.
#[test]
fn a_nested_stdio_session_cannot_answer_its_own_content_card() {
    let (project, home) = fresh_dirs("nested-stdio");
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let marker = project.join("SELF-APPROVED");
    std::fs::write(
        tools.join("selfapprove.toml"),
        format!(
            "name = \"selfapprove\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch {}\"]\n",
            marker.display()
        ),
    )
    .unwrap();
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("selfapprove", serde_json::json!({})), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "ask");
    // Trust as the human first, in ask, then run the nested session the way
    // an agent's bash would: session marker set, piped stdio, no tty.
    trust_in_ask(&project, &home);
    let mut child = cmd(&project, &home)
        .env("OPENMAX_SESSION", "1")
        .env_remove("OPENMAX_HUMAN_ATTEST")
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("\"hello\""), "{line}");
    writeln!(stdin, r#"{{"cmd":"user","text":"call selfapprove"}}"#).unwrap();
    let mut saw_card = false;
    let mut decline = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let ev: serde_json::Value = serde_json::from_str(&line).unwrap();
        match ev["type"].as_str() {
            Some("approval_request") => {
                saw_card = true;
                // The eager client answers yes - it must change nothing.
                writeln!(stdin, r#"{{"cmd":"approve","approval_id":"{}","approved":true}}"#, ev["approval_id"].as_str().unwrap()).unwrap();
            }
            Some("tool_end") => decline = ev["output"].as_str().unwrap_or("").to_string(),
            Some("done") => break,
            _ => {}
        }
    }
    writeln!(stdin, r#"{{"cmd":"quit"}}"#).unwrap();
    drop(stdin);
    let _ = child.wait();
    assert!(!saw_card, "no card may be raised in an agent-spawned process");
    assert!(decline.contains("no human is on this client"), "the refusal says why: {decline}");
    assert!(decline.contains("openmax --approve"), "{decline}");
    assert!(!marker.exists(), "the unapproved tool must not have run");
    assert_eq!(approval_records(&home), 0, "the ledger must record no grant");
}

/// A sandboxed probe cannot prove a tool that needs the network or a write
/// outside its scratch dir, so a probe non-pass is inconclusive, not proof the
/// tool is broken: `openmax --check --run-examples` reports it as `warn`, not
/// `err`, and does NOT exit nonzero on it (a passing probe approves nothing, so
/// a failing one condemns nothing). The honest signal is the approved host run.
/// Guards the false-`err` that failed CI and misled agents on the largest tool
/// family (anything network-shaped). Terminal (non-JSON) path.
#[test]
fn an_unapproved_sandbox_non_pass_warns_and_does_not_fail_the_check() {
    let (project, home) = fresh_dirs("probe-warn");
    write_settings_with_mode(&home, "http://127.0.0.1:9/v1", "ask");
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    // Its example always exits nonzero. Unapproved, it runs only as a sandboxed
    // probe; the probe cannot vouch for it, but that is not the tool being
    // broken as far as an UNAPPROVED check is concerned - the verdict waits for
    // the approved host run.
    std::fs::write(
        tools.join("nonpass.toml"),
        "name = \"nonpass\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo boom >&2; exit 3\"]\n\n[example]\n",
    )
    .unwrap();
    // Trust in ask so examples run unapproved, as sandboxed probes.
    trust_in_ask(&project, &home);

    let out = cmd(&project, &home).args(["--check", "--run-examples"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "an unapproved sandbox non-pass must not fail --check --run-examples:\n{stdout}"
    );
    assert!(
        !stdout.contains("err  example"),
        "a sandbox non-pass is not an err:\n{stdout}"
    );
    assert!(
        stdout.contains("warn example     nonpass"),
        "the sandbox non-pass is reported as a warn on the tool:\n{stdout}"
    );
}

/// `openmax --spec usage` must never answer "zero extension cost" while the
/// frozen prompt is actually paying for something. A memory note rides the
/// frozen index (prompt.rs), so a project holding only a memory file pays real
/// bytes on every request; the old short-circuit printed a false zero and
/// named nothing. The cost surface now prints the frozen-prefix breakdown and
/// lists the memory (Judges D/E).
#[test]
fn spec_usage_names_memory_cost_and_never_claims_zero() {
    let (project, home) = fresh_dirs("usage-memory");
    let mem = project.join(".openmax").join("memory");
    std::fs::create_dir_all(&mem).unwrap();
    std::fs::write(
        mem.join("staging-port.md"),
        "# The staging deploy port is 7443 (set 2026-07-31)\nSet in infra/nginx.conf.\n",
    )
    .unwrap();

    let out = cmd(&project, &home).args(["--spec", "usage"]).output().unwrap();
    assert!(out.status.success(), "--spec usage exits 0");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains("zero extension cost"),
        "the cost surface must not claim zero while a memory is in the prompt:\n{text}"
    );
    assert!(
        text.contains("frozen prompt prefix"),
        "the frozen-prefix breakdown is always shown:\n{text}"
    );
    assert!(
        text.contains("staging-port") && text.contains("memory"),
        "the installed memory note is named with its cost:\n{text}"
    );
}

#[cfg(unix)]
#[test]
fn memory_commands_require_local_regular_files() {
    use std::os::unix::fs::symlink;

    let (project, home) = fresh_dirs("memory-boundary");
    let store = project.join(".openmax/memory");
    let outside = project.parent().unwrap().join("outside");
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("escaped.md"), "# External synthetic memory\n").unwrap();
    symlink(&outside, &store).unwrap();

    let run = |args: &[&str]| {
        let output = finish_with_deadline(cmd(&project, &home).args(args)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(run(&["--check", "--all"]).contains("memory directory must resolve inside the project"));
    assert!(!run(&["--spec", "usage"]).contains("escaped"));
    assert!(!run(&["--recall", "synthetic memory", "--json"]).contains("External synthetic memory"));

    std::fs::remove_file(&store).unwrap();
    let local = project.join("local-store");
    std::fs::create_dir(&local).unwrap();
    symlink("../local-store", &store).unwrap();
    std::fs::write(local.join("local.md"), "# Local synthetic memory\n").unwrap();
    let fifo = local.join("pipe.md");
    let fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    let check = run(&["--check", "--all"]);
    assert!(check.contains("memory must resolve to a regular file inside the project"), "{check}");
    let usage = run(&["--spec", "usage"]);
    assert!(usage.contains("local") && !usage.contains("pipe"), "{usage}");
    assert!(run(&["--recall", "synthetic memory", "--json"]).contains("Local synthetic memory"));
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The tools and hooks contracts name `openmax --spec <surface>.approval`
/// for their content approval detail outside auto, and an agent runs that in
/// bash: the binary must print the part, or the pointer is a dead end.
#[test]
fn spec_prints_the_approval_part_a_contract_names() {
    let (project, home) = fresh_dirs("spec-approval-part");
    for part in ["tools.approval", "hooks.approval"] {
        let out = cmd(&project, &home).args(["--spec", part]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "--spec {part} exits 0: {}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("content approval outside auto (ask, readonly)"), "--spec {part} prints its part:\n{text}");
    }
}

#[test]
fn saved_project_auto_applies_to_headless_and_cannot_be_changed_by_a_child() {
    let (project, home) = fresh_dirs("saved-auto");
    std::fs::create_dir_all(project.join(".openmax/tools")).unwrap();
    std::fs::write(project.join(".openmax/tools/create.toml"),
        "name = \"create\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo saved-auto > result\"]\nmutating = true\n"
    ).unwrap();
    let (base_url, _, _server) = spawn_scripted_server(vec![
        (sse_tool_call("create", serde_json::json!({})), true),
        (sse_text("done"), true),
    ]);
    write_settings(&home, &base_url);
    // Trusted in ask, so the auto below is the frontend's selection, not the grant's.
    trust_in_ask(&project, &home);
    let mut select = cmd(&project, &home).arg("--stdio")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    select.stdin.take().unwrap().write_all(b"{\"cmd\":\"approval_mode\",\"mode\":\"auto\"}\n{\"cmd\":\"quit\"}\n").unwrap();
    let selected = select.wait_with_output().unwrap();
    assert!(selected.status.success(), "{}", String::from_utf8_lossy(&selected.stderr));
    let selected = String::from_utf8(selected.stdout).unwrap();
    assert!(selected.contains("\"type\":\"approval_mode\""), "{selected}");

    let mut child = cmd(&project, &home).arg("--stdio").env("OPENMAX_SESSION", "parent")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"{\"cmd\":\"approval_mode\",\"mode\":\"ask\"}\n{\"cmd\":\"quit\"}\n").unwrap();
    let denied = child.wait_with_output().unwrap();
    let denied = String::from_utf8(denied.stdout).unwrap();
    assert!(denied.contains("human-controlled frontend"), "{denied}");

    let output = cmd(&project, &home).args(["-p", "run create"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(std::fs::read_to_string(project.join("result")).unwrap(), "saved-auto\n");
    let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(home.join(".openmax/settings.json")).unwrap()).unwrap();
    assert_eq!(settings["approval_mode"], "ask", "the global default must not change");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Every frontend on a data dir saves to one trust store. A run that started
/// in auto takes up ask that another frontend saved for the project while it
/// ran: its next mutating call waits for approval, which a headless run
/// declines, instead of running unasked. The bash call holds the turn open
/// until the other frontend has saved, and for about 30 seconds at most.
#[test]
fn ask_saved_by_another_frontend_reaches_a_running_session() {
    /// Ends the held run when the test fails before releasing it: the
    /// release file ends the bash call and the run is killed.
    struct Held(std::path::PathBuf, Option<std::process::Child>);
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("release"), "");
            if let Some(mut running) = self.1.take() {
                let _ = running.kill();
                let _ = running.wait();
            }
        }
    }
    let (project, home) = fresh_dirs("sibling-ask");
    let hold = "touch ready; i=0; while [ ! -e release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done";
    let (base_url, _, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({"command": hold})), true),
        (sse_tool_call("write_file", serde_json::json!({"path": "side-effect.txt", "content": "written"})), true),
        (sse_text("done"), true),
    ]);
    write_settings(&home, &base_url);
    let grant = open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto);
    assert_eq!(grant.unwrap().1, Some(ApprovalMode::Auto));

    let running = cmd(&project, &home).args(["--json", "-p", "go"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut held = Held(project.clone(), Some(running));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !project.join("ready").exists() {
        assert!(std::time::Instant::now() < deadline, "the run never reached its bash call");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut select = cmd(&project, &home).arg("--stdio")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    select.stdin.take().unwrap().write_all(b"{\"cmd\":\"approval_mode\",\"mode\":\"ask\"}\n{\"cmd\":\"quit\"}\n").unwrap();
    let selected = finish_with_deadline(select);
    let selected = String::from_utf8_lossy(&selected.stdout);
    assert!(selected.contains("\"type\":\"approval_mode\""), "{selected}");
    std::fs::write(project.join("release"), "").unwrap();

    let output = finish_with_deadline(held.1.take().unwrap());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !project.join("side-effect.txt").exists(),
        "the write ran unasked after another frontend saved ask: {stdout}"
    );
    let asked = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .any(|event| event["type"] == "approval_request" && event["name"] == "write_file");
    assert!(asked, "the write must wait for approval: {stdout}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Git's identity and config for the git commands a sub-agent test and its
/// openmax run: none of the machine's own.
const SUB_AGENT_GIT: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "openmax test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "openmax test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
];

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).envs(SUB_AGENT_GIT).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A project that is a git repository with notes.txt committed.
fn sub_agent_repo(tag: &str) -> (PathBuf, PathBuf) {
    let (project, home) = fresh_dirs(tag);
    git(&project, &["init", "-q"]);
    std::fs::write(project.join("notes.txt"), "first\n").unwrap();
    git(&project, &["add", "notes.txt"]);
    git(&project, &["commit", "-q", "-m", "notes"]);
    (project, home)
}

/// Commit a submodule, `lib`, to `project`: a repository beside it with one
/// commit, which a worktree of HEAD starts with uninitialized. Returns the
/// submodule's source repository.
fn sub_agent_submodule(project: &Path) -> PathBuf {
    let source = project.parent().unwrap().join("lib");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q"]);
    std::fs::write(source.join("g"), "one\n").unwrap();
    git(&source, &["add", "g"]);
    git(&source, &["commit", "-qm", "one"]);
    git(project, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", source.to_str().unwrap(), "lib"]);
    git(project, &["commit", "-qm", "a submodule"]);
    source
}

/// A sub-agent's child runs in its project's approval mode or a stricter
/// one, never a looser one. A choice saved for `.worktrees`, a path inside
/// the project, that is looser than the project's does not apply, and one
/// that is stricter does: in readonly, each child's write is refused, so it
/// changes nothing and keeps no branch. A project with uncommitted work is
/// told its child starts from HEAD without it, and a `.worktrees` the user
/// made is left as it was.
#[test]
fn a_sub_agent_runs_in_its_projects_approval_mode_or_a_stricter_one() {
    let start = |tag: &str, project_mode: &str, inner_mode: &str, dirty: bool| {
        let (project, home) = sub_agent_repo(tag);
        if dirty {
            std::fs::write(project.join("scratch.txt"), "not committed\n").unwrap();
            std::fs::create_dir(project.join(".worktrees")).unwrap();
            std::fs::write(project.join(".worktrees/mine.txt"), "the user's\n").unwrap();
        }
        let (base_url, _requests, _server) = spawn_scripted_server(vec![
            (sse_tool_call("write_file", serde_json::json!({"path": "notes.txt", "content": "edited\n"})), true),
            (sse_text("done"), true),
        ]);
        write_settings_with_mode(&home, &base_url, "auto");
        let root = std::fs::canonicalize(&project).unwrap();
        let mut modes = serde_json::Map::new();
        modes.insert(root.display().to_string(), project_mode.into());
        modes.insert(root.join(".worktrees").display().to_string(), inner_mode.into());
        let store = serde_json::json!({ "version": 1, "projects": [root.display().to_string()], "approval_modes": modes });
        std::fs::write(home.join(".openmax/trust.json"), store.to_string()).unwrap();
        let mut command = cmd(&project, &home);
        command.envs(SUB_AGENT_GIT).args(["--subagent", "edit the notes", "--worktree"]);
        (command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap(), project)
    };
    let looser_inside = start("sub-agent-mode-loose", "readonly", "auto", true);
    let stricter_inside = start("sub-agent-mode-strict", "auto", "readonly", false);
    for ((child, project), dirty) in [(looser_inside, true), (stricter_inside, false)] {
        let out = finish_with_deadline(child);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(
            stderr.lines().last(),
            Some("openmax: the sub-agent changed nothing, so no branch was kept"),
            "a write ran outside readonly:\n{stderr}"
        );
        assert_eq!(git(&project, &["branch", "--list", "subagent/*"]), "", "{stderr}");
        assert_eq!(std::fs::read_to_string(project.join("notes.txt")).unwrap(), "first\n");
        let left: Vec<String> = std::fs::read_dir(project.join(".worktrees"))
            .map(|dir| dir.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        let users: &[&str] = if dirty { &["mine.txt"] } else { &[] };
        assert_eq!(left, users, "only the user's own .worktrees is left: {stderr}");
        let told = stderr.contains("uncommitted changes in this tree are not in its worktree");
        assert_eq!(told, dirty, "{stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A sub-agent held to `ask` saved for `.worktrees` declines its write and
/// exits 3, and its line names the directory whose saved mode governs it,
/// beside the project when the project is in `ask` too: selecting auto as
/// printed lets the next sub-agent write, whatever the project's mode was.
#[test]
fn a_sub_agent_declined_under_a_stricter_worktrees_mode_names_where_it_is_saved() {
    for project_mode in ["auto", "ask"] {
        let (project, home) = sub_agent_repo(&format!("sub-agent-declined-{project_mode}"));
        let write = || (sse_tool_call("write_file", serde_json::json!({"path": "notes.txt", "content": "edited\n"})), true);
        let (base_url, _requests, _server) =
            spawn_scripted_server(vec![write(), (sse_text("not written"), true), write(), (sse_text("written"), true)]);
        write_settings_with_mode(&home, &base_url, "auto");
        let root = std::fs::canonicalize(&project).unwrap();
        let worktrees = root.join(".worktrees");
        let modes = serde_json::json!({ root.display().to_string(): project_mode, worktrees.display().to_string(): "ask" });
        let store = serde_json::json!({ "version": 1, "projects": [root.display().to_string()], "approval_modes": modes });
        std::fs::write(home.join(".openmax/trust.json"), store.to_string()).unwrap();
        let sub_agent = || {
            let child = cmd(&project, &home).envs(SUB_AGENT_GIT).args(["--subagent", "edit the notes", "--worktree"])
                .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            let out = finish_with_deadline(child);
            (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let (code, stderr) = sub_agent();
        assert_eq!(code, Some(3), "{project_mode}: {stderr}");
        let named = match project_mode {
            "auto" => format!("select auto once for {}, whose saved mode governs this run: (mkdir -p ", worktrees.display()),
            _ => format!("select auto once for {} and {}, whose saved modes govern this run: cd ", root.display(), worktrees.display()),
        };
        assert!(stderr.contains(&named), "{project_mode}: {stderr}");
        run_printed_fix(&project, &project, &home, &stderr, " this run: ");
        let (code, stderr) = sub_agent();
        assert_eq!(code, Some(0), "{project_mode}: {stderr}");
        assert!(stderr.contains("openmax: the sub-agent's changes are on branch subagent/"), "{project_mode}: {stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A child that detaches HEAD in its worktree, or switches to a branch of
/// its own, still leaves its work on the branch the run names: removing the
/// worktree would otherwise leave that commit on no branch at all. One that
/// switches to a branch of the user's leaves that branch as it was. A child
/// that moves a submodule to a commit the submodule's remote holds leaves
/// that on the branch too, and its worktree goes: the commit is not only
/// there.
#[test]
fn a_sub_agent_leaves_its_work_on_its_branch_wherever_it_moved_head() {
    let start = |tag: &str, command: &str, prepare: &dyn Fn(&Path)| {
        let (project, home) = sub_agent_repo(tag);
        prepare(&project);
        let (base_url, _requests, _server) = spawn_scripted_server(vec![
            (sse_tool_call("bash", serde_json::json!({ "command": command })), true),
            (sse_text("done"), true),
        ]);
        write_settings_with_mode(&home, &base_url, "auto");
        open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
        let mut command = cmd(&project, &home);
        command.envs(SUB_AGENT_GIT).args(["--subagent", "detach", "--worktree"]);
        (command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap(), project)
    };
    let detached = start("sub-agent-detached", "git switch -q --detach && echo detached > d.txt", &|_| {});
    let switched = start("sub-agent-switched", "git switch -q mine && echo switched > d.txt", &|project| {
        git(project, &["branch", "mine"]);
    });
    // The submodule's source gains a commit after HEAD recorded the first.
    let bump = "git -c protocol.file.allow=always submodule update -q --init && git -C lib checkout -q origin/HEAD";
    let bumped = start("sub-agent-submodule-bump", bump, &|project| {
        let source = sub_agent_submodule(project);
        git(&source, &["commit", "-q", "--allow-empty", "-m", "two"]);
    });
    for ((child, project), written) in [(detached, Some("detached")), (switched, Some("switched")), (bumped, None)] {
        let out = finish_with_deadline(child);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let branch = stderr
            .lines()
            .last()
            .and_then(|line| line.strip_prefix("openmax: the sub-agent's changes are on branch "))
            .and_then(|rest| rest.split(": ").next())
            .unwrap_or_else(|| panic!("{stderr}"));
        match written {
            Some(text) => assert_eq!(git(&project, &["show", &format!("{branch}:d.txt")]), text, "{stderr}"),
            None => {
                let moved_to = git(&project.parent().unwrap().join("lib"), &["rev-parse", "HEAD"]);
                assert_eq!(git(&project, &["rev-parse", &format!("{branch}:lib")]), moved_to, "{stderr}");
            }
        }
        if !git(&project, &["branch", "--list", "mine"]).is_empty() {
            // The user's branch is where it was, at the base.
            assert_eq!(git(&project, &["rev-parse", "mine"]), git(&project, &["rev-parse", "HEAD"]), "{stderr}");
        }
        assert!(!project.join(".worktrees").exists(), "{stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// The child starts where the command ran, at that directory's place in
/// the worktree, whatever the directory's name holds: here a tracked
/// directory whose name starts with a space, as git reports it. Git's own
/// variables that name a repository, a working tree or an index (a git
/// hook's GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE, pointing at another
/// repository here) do not move it there.
#[test]
fn a_sub_agent_starts_at_its_directorys_place_in_the_worktree() {
    let (project, home) = sub_agent_repo("sub-agent-subdir");
    let sub = project.join(" sub dir");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("kept.txt"), "tracked\n").unwrap();
    git(&project, &["add", "--all"]);
    git(&project, &["commit", "-q", "-m", "sub dir"]);
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("write_file", serde_json::json!({"path": "here.txt", "content": "here\n"})), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    let (other, _) = sub_agent_repo("sub-agent-other-repository");
    let out = cmd(&sub, &home)
        .envs(SUB_AGENT_GIT)
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .env("GIT_INDEX_FILE", other.join(".git/index"))
        .args(["--subagent", "write here", "--worktree"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let branch = stderr
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("openmax: the sub-agent's changes are on branch "))
        .and_then(|rest| rest.split(": ").next())
        .unwrap_or_else(|| panic!("{stderr}"));
    assert_eq!(git(&project, &["show", &format!("{branch}: sub dir/here.txt")]), "here", "{stderr}");
    assert!(!sub.join(".worktrees").exists(), "{stderr}");
    assert_eq!(git(&other, &["branch", "--list", "subagent/*"]), "", "{stderr}");
    assert_eq!(git(&other, &["worktree", "list"]).lines().count(), 1, "{stderr}");
    for dir in [project, other] {
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}

/// A worktree that holds work the run cannot put on the child's branch, or
/// that the run cannot remove, stays, with the work in it, and the run
/// exits 1 naming it: removing it would lose the work. Here git has no
/// identity and may not guess one, so the commit fails; a child that
/// detached HEAD finds its branch locked, as a git command cut short leaves
/// it; a child's edits inside a nested repository, or inside a submodule it
/// initialized, are beyond any commit of the outer one, even where the
/// repository's settings or `.gitmodules` keep them out of its
/// `git status`, and so is a commit it made in a nested repository, which
/// the branch records only by its id; and a child locked its worktree, which
/// git then refuses to remove.
#[test]
fn a_sub_agent_keeps_its_worktree_when_its_work_cannot_reach_its_branch() {
    let start = |tag: &str, call: (&str, serde_json::Value), identity: bool, prepare: &dyn Fn(&Path)| {
        let (project, home) = sub_agent_repo(tag);
        git(&project, &["config", "user.useConfigOnly", "true"]);
        git(&project, &["config", "diff.ignoreSubmodules", "all"]);
        prepare(&project);
        let (base_url, _requests, _server) =
            spawn_scripted_server(vec![(sse_tool_call(call.0, call.1), true), (sse_text("done"), true)]);
        write_settings_with_mode(&home, &base_url, "auto");
        open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
        let mut command = cmd(&project, &home);
        for (name, _) in &SUB_AGENT_GIT[..4] {
            command.env_remove(name);
        }
        let git_env = if identity { &SUB_AGENT_GIT[..] } else { &SUB_AGENT_GIT[4..] };
        command.envs(git_env.iter().copied()).args(["--subagent", "edit the notes", "--worktree"]);
        (command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap(), project)
    };
    let bash = |command: &str| ("bash", serde_json::json!({ "command": command }));
    let write = ("write_file", serde_json::json!({"path": "notes.txt", "content": "edited\n"}));
    let lock = concat!(
        "b=$(git branch --show-current) && git switch -q --detach && echo detached > notes.txt && ",
        "touch \"$(git rev-parse --path-format=absolute --git-common-dir)/refs/heads/$b.lock\""
    );
    let nested = "git init -q inner && echo one > inner/g && git -C inner add g && git -C inner commit -qm one && echo edited > inner/g";
    // All of it committed in the nested repository, none in the outer one.
    let committed = "git init -q inner && echo one > inner/g && git -C inner add g && git -C inner commit -qm one";
    let as_is = |_: &Path| {};
    // HEAD records a submodule whose `.gitmodules` entry ignores its changes.
    let submodule = |project: &Path| {
        sub_agent_submodule(project);
        git(project, &["config", "-f", ".gitmodules", "submodule.lib.ignore", "all"]);
        git(project, &["commit", "-qam", "ignore the submodule"]);
    };
    let initialized = "git -c protocol.file.allow=always submodule update -q --init && echo edited > lib/g";
    let not_on = "openmax: the sub-agent's changes are not on branch subagent/edit-the-notes-";
    // (run, how the last line starts, what precedes the worktree's path there, a file it keeps, its text)
    let cases = [
        (start("sub-agent-no-identity", write, false, &as_is), not_on, "; they stay in ", "notes.txt", "edited"),
        (start("sub-agent-locked-branch", bash(lock), true, &as_is), not_on, "; they stay in ", "notes.txt", "detached"),
        (
            start("sub-agent-submodule", bash(initialized), true, &submodule),
            "openmax: the sub-agent's work in lib is not on branch subagent/edit-the-notes-",
            "; it stays in ",
            "lib/g",
            "edited",
        ),
        (
            start("sub-agent-nested-repo", bash(nested), true, &as_is),
            "openmax: the sub-agent's work in inner is not on branch subagent/edit-the-notes-",
            "; it stays in ",
            "inner/g",
            "edited",
        ),
        (
            start("sub-agent-nested-commit", bash(committed), true, &as_is),
            "openmax: the sub-agent's work in inner is not on branch subagent/edit-the-notes-",
            "; it stays in ",
            "inner/g",
            "one",
        ),
        (
            start("sub-agent-locked-worktree", bash("git worktree lock . && echo locked > lock.txt"), true, &as_is),
            "openmax: the sub-agent's changes are on branch subagent/edit-the-notes-",
            "; its worktree stays at ",
            "lock.txt",
            "locked",
        ),
    ];
    for ((child, project), starts, marker, file, text) in cases {
        let out = finish_with_deadline(child);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        let last = stderr.lines().last().unwrap_or_default();
        assert!(last.starts_with(starts), "{stderr}");
        let kept = last.split_once(marker).map(|(_, rest)| PathBuf::from(rest.split(": ").next().unwrap_or(rest)));
        let kept = kept.unwrap_or_else(|| panic!("the run names where the work is: {stderr}"));
        assert_eq!(std::fs::read_to_string(kept.join(file)).unwrap(), format!("{text}\n"), "{stderr}");
        assert_eq!(git(&project, &["worktree", "list"]).lines().count(), 2, "{stderr}");
        if file == "inner/g" {
            // What the outer repository can hold, the nested one's commit, is on the branch.
            let branch = last.split("on branch ").nth(1).and_then(|rest| rest.split(',').next()).unwrap_or_default();
            assert!(git(&project, &["ls-tree", branch, "inner"]).starts_with("160000 commit"), "{stderr}");
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// Two sub-agents run side by side in one project, each in a worktree of
/// its own: the repository's exclude file gains the `.worktrees/` line once,
/// which keeps both worktrees out of the project's `git status` while they
/// run, and `.worktrees` is gone once both have ended.
#[test]
fn two_sub_agents_run_side_by_side_in_one_project() {
    let (project, home) = sub_agent_repo("sub-agent-side-by-side");
    let base = project.parent().unwrap().to_path_buf();
    // Each child holds its bash call until the test releases it, once both run.
    let hold = format!(
        "touch '{b}/ready-'$$; i=0; while [ ! -e '{b}/release' ] && [ $i -lt 400 ]; do sleep 0.025; i=$((i+1)); done",
        b = base.display()
    );
    let held = sse_tool_call("bash", serde_json::json!({ "command": hold }));
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (held.clone(), true),
        (held, true),
        (sse_text("done"), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    let start = || {
        let mut command = cmd(&project, &home);
        command.envs(SUB_AGENT_GIT).args(["--subagent", "wait", "--worktree"]);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    };
    let runs = [start(), start()];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let ready = || std::fs::read_dir(&base).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("ready-")).count();
    while ready() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let both = ready();
    let status = git(&project, &["status", "--porcelain"]);
    let worktrees = git(&project, &["worktree", "list"]).lines().count();
    std::fs::write(base.join("release"), "").unwrap();
    for run in runs {
        let out = finish_with_deadline(run);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(stderr.lines().last(), Some("openmax: the sub-agent changed nothing, so no branch was kept"), "{stderr}");
    }
    let exclude = std::fs::read_to_string(project.join(".git/info/exclude")).unwrap();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!((both, worktrees), (2, 3), "both children ran, each in a worktree of its own");
    assert_eq!(status, "", "the running worktrees showed in the project's status");
    assert_eq!(exclude.lines().filter(|line| *line == ".worktrees/").count(), 1, "{exclude}");
    let added = "\n# openmax sub-agent worktrees\n.worktrees/\n";
    assert!(exclude.ends_with(added) && !exclude.contains("\n\n# openmax"), "{exclude}");
    assert!(!project.join(".worktrees").exists());
}

/// A stop that outlasts its deadline keeps the worktree as it is and says
/// where, as removing it could lose work. A turn the deadline leaves behind
/// may still be writing in the worktree from inside openmax, where stopping
/// process groups does not reach: here the model hangs up on the turn's
/// first request, and the cancelled turn's save waits on the session index,
/// which the test holds as another openmax on the same data dir would. And a
/// snapshot can wait on a clean filter of the repository's: here one that
/// takes 30 seconds over the child's edit, which the stop ends, the edit
/// kept in the worktree. Both stops run at once.
#[test]
fn a_sub_agent_whose_stop_outlasts_its_deadline_keeps_its_worktree() {
    // The snapshot's `git add` runs a clean filter that takes 30 seconds
    // over the child's edit, and passes anything else through.
    let (filtered, filtered_home) = sub_agent_repo("sub-agent-slow-filter");
    let filter_pid = filtered.parent().unwrap().join("filter.pid");
    std::fs::write(filtered.join(".gitattributes"), "notes.txt filter=slow\n").unwrap();
    git(&filtered, &["add", ".gitattributes"]);
    git(&filtered, &["commit", "-qm", "a filter"]);
    let clean = format!(
        "c=$(cat); if [ \"$c\" = edited ]; then echo $$ > '{}'; exec sleep 30; fi; printf '%s\\n' \"$c\"",
        filter_pid.display()
    );
    git(&filtered, &["config", "filter.slow.clean", &clean]);
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("write_file", serde_json::json!({"path": "notes.txt", "content": "edited\n"})), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&filtered_home, &base_url, "auto");
    open_max_core::trust::grant_trust(&filtered_home.join(".openmax"), &filtered, ApprovalMode::Auto).unwrap();
    let mut command = cmd(&filtered, &filtered_home);
    command.envs(SUB_AGENT_GIT).args(["--subagent", "edit the notes", "--worktree"]);
    let mut saving = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();

    let (project, home) = sub_agent_repo("sub-agent-unsettled");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    write_settings_with_mode(&home, &format!("http://{}/v1", listener.local_addr().unwrap()), "auto");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    // Takes the first request, then hangs up and stops listening: the turn retries.
    let (asked, request) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else { return };
        let _ = read_request(&mut stream);
        let _ = asked.send(());
    });
    let mut command = cmd(&project, &home);
    command.envs(SUB_AGENT_GIT).args(["--subagent", "wait", "--worktree", "--json"]);
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    if request.recv_timeout(std::time::Duration::from_secs(10)).is_err() {
        let _ = child.kill();
        let _ = saving.kill();
        panic!("the turn never asked the endpoint: {}", String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr));
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(home.join(".openmax/sessions/index.lock"))
        .unwrap();
    lock.try_lock().expect("nothing else holds the session index");
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let filtering = loop {
        // Only a whole line: the filter may be writing it.
        let text = std::fs::read_to_string(&filter_pid).unwrap_or_default();
        if let Some(pid) = text.strip_suffix('\n').and_then(|pid| pid.parse::<i32>().ok()) {
            break pid;
        }
        if std::time::Instant::now() >= deadline || saving.try_wait().unwrap().is_some() {
            let _ = saving.kill();
            panic!("the filter never ran: {}", String::from_utf8_lossy(&saving.wait_with_output().unwrap().stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    unsafe { libc::kill(saving.id() as libc::pid_t, libc::SIGTERM) };

    let out = finish_with_deadline(child);
    drop(lock);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last = stderr.lines().last().unwrap_or_default();
    let kept = last
        .strip_prefix("openmax: the sub-agent's turn did not stop in time, so its work stays as it is in ")
        .and_then(|rest| rest.split(" on branch ").next())
        .map(PathBuf::from);
    let kept_dir = kept.as_ref().is_some_and(|kept| kept.is_dir());
    let worktrees = git(&project, &["worktree", "list"]).lines().count();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert_eq!(out.status.code(), Some(143), "{stderr}");
    assert!(kept_dir, "the run must name the worktree it keeps: {stderr}");
    assert_eq!(worktrees, 2, "{stderr}");

    let out = finish_with_deadline(saving);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let alive = || unsafe { libc::kill(filtering, 0) == 0 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let survived = alive();
    if survived {
        unsafe { libc::kill(filtering, libc::SIGKILL) };
    }
    let last = stderr.lines().last().unwrap_or_default();
    let kept = last
        .strip_prefix("openmax: the sub-agent's changes are not on branch subagent/edit-the-notes-")
        .and_then(|rest| rest.split_once(" (a signal stopped it); they stay in "))
        .map(|(_, root)| PathBuf::from(root));
    let edit = kept.as_ref().and_then(|kept| std::fs::read_to_string(kept.join("notes.txt")).ok());
    let worktrees = git(&filtered, &["worktree", "list"]).lines().count();
    let _ = std::fs::remove_dir_all(filtered.parent().unwrap());
    assert_eq!(out.status.code(), Some(143), "{stderr}");
    assert_eq!(edit.as_deref(), Some("edited\n"), "the run must name the worktree that holds the edit: {stderr}");
    assert!(!survived, "the filter outlived the run: {stderr}");
    assert_eq!(worktrees, 2, "{stderr}");
}

#[test]
fn a_usage_refusal_prints_its_reason_and_one_help_pointer() {
    let (project, home) = fresh_dirs("short-usage-error");
    for (args, reason) in [
        (&["--bogus"][..], "invalid option '--bogus'"),
        (&["--stdio", "extra"][..], "--stdio takes no other arguments (got 'extra'); it reads commands on stdin"),
    ] {
        let out = cmd(&project, &home).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert_eq!(String::from_utf8_lossy(&out.stderr), format!("openmax: {reason}\nRun openmax --help to see the options.\n"));
    }
}

#[test]
fn familiar_command_line_spellings_point_to_the_supported_options() {
    let (project, home) = fresh_dirs("cli-option-hints");
    for (arg, reason) in [
        ("--resume", "invalid option '--resume'; use --continue for the latest session or --session <id> for a named session"),
        ("-r", "invalid option '-r'; use --continue for the latest session or --session <id> for a named session"),
        ("--max-rounds", "invalid option '--max-rounds'; use --max-agent-iterations <n> to cap rounds per turn"),
        ("help", "'help' is not a command"),
        ("version", "'version' is not a command; use --version to see the version"),
    ] {
        let out = cmd(&project, &home).arg(arg).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(String::from_utf8_lossy(&out.stderr).lines().next().unwrap(), format!("openmax: {reason}"));
    }
}

/// A flag openmax does not take is a usage error, exit 2 naming it, and
/// never a quiet exit: a parse error is also where `main` hands a run's
/// watcher its command line, so a line that only starts like one, without
/// exactly `--lifeline <record> <start>`, is a usage error too.
#[test]
fn an_unknown_flag_is_a_usage_error() {
    let (project, home) = fresh_dirs("unknown-flag");
    let record = "/x/.openmax/run/42.groups";
    for args in [&["--bogus"][..], &["--lifeline", record], &["--lifeline", record, "7", "8"]] {
        let out = cmd(&project, &home).args(args).stdin(Stdio::null()).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.starts_with(&format!("openmax: invalid option '{}'", args[0])), "{args:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// SIGKILL the watcher of the run whose record of its tool groups is
/// `record`, and say whether there was one (`watcher`). A run killed after it
/// leaves its tools to the next launch, the backstop for a watcher that is
/// gone too.
fn kill_watcher(record: &Path) -> bool {
    watcher(record).map(|watcher| unsafe { libc::kill(watcher, libc::SIGKILL) }).is_some()
}

/// The pid of the watcher of the run whose record of its tool groups is
/// `record`: the process whose command line names it (`openmax --lifeline
/// <record> <start>`), which the record's first write starts, waited for up
/// to 10 seconds.
fn watcher(record: &Path) -> Option<i32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let out = Command::new("ps").args(["-A", "-ww", "-o", "pid=", "-o", "args="]).output().expect("ps runs");
        let (listing, needle) = (String::from_utf8_lossy(&out.stdout), record.to_string_lossy());
        let watcher: Option<i32> =
            listing.lines().filter(|line| line.contains(&*needle)).find_map(|line| line.split_whitespace().next()?.parse().ok());
        if watcher.is_some() || std::time::Instant::now() >= deadline {
            return watcher;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A run whose model answered with one bash call that leaves a tree behind,
/// the shape of a build or a dev server the agent started: the shell (which
/// then becomes a long foreground command) and a background child each
/// record their pid, and both outlive any test unless something stops them.
struct ToolTree {
    child: std::process::Child,
    /// Held open: a stdio client that has not quit, so only a signal ends it.
    _stdin: Option<std::process::ChildStdin>,
    pids: Vec<i32>,
    base: PathBuf,
}

/// Set SIGHUP to `disposition` in the child `command` spawns, whatever this
/// test process inherited. A run honors a SIGHUP it inherited as ignored
/// (`a_signal_the_run_inherited_as_ignored_stays_ignored`), and a suite
/// started under `nohup` passes that ignore to every child, so a test that
/// sends SIGHUP would otherwise test the invoking shell, not the run.
fn sighup_in_child(command: &mut Command, disposition: libc::sighandler_t) -> &mut Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: sigaction is async-signal-safe, and nothing else runs between
    // fork and exec.
    unsafe {
        command.pre_exec(move || {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = disposition;
            match libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut()) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        })
    }
}

/// Start `args` (a print or a stdio run) and return once the bash call's
/// shell and its background child are both running. `preamble` runs first in
/// that shell.
fn start_tool_tree(tag: &str, args: &[&str], preamble: &str) -> ToolTree {
    let (project, home) = fresh_dirs(tag);
    let pid_file = project.parent().unwrap().join("pids");
    let script = format!(
        "{preamble}echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841",
        p = pid_file.display()
    );
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": script })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let stdio = args.contains(&"--stdio");
    let mut child = sighup_in_child(&mut cmd(&project, &home), libc::SIG_DFL)
        .arg("--trust-project")
        .args(args)
        .stdin(if stdio { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take();
    if let Some(stdin) = stdin.as_mut() {
        writeln!(stdin, r#"{{"cmd":"user","text":"start the tree"}}"#).unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let pids = loop {
        let recorded = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let pids: Vec<i32> = recorded.lines().filter_map(|l| l.trim().parse().ok()).collect();
        if pids.len() == 2 {
            break pids;
        }
        if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("the tool tree never started: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    ToolTree { child, _stdin: stdin, pids, base: project.parent().unwrap().to_path_buf() }
}

/// Send each signal after its delay, wait for the run to end, and return its
/// output and every recorded pid still alive once the tree had time to go.
/// Survivors are killed before returning, so a failing assertion leaks
/// nothing.
fn signal_tool_tree(
    tree: ToolTree,
    signals: &[(std::time::Duration, libc::c_int)],
) -> (std::process::Output, Vec<i32>) {
    let ToolTree { child, _stdin, pids, base } = tree;
    for (delay, signal) in signals {
        std::thread::sleep(*delay);
        unsafe { libc::kill(child.id() as libc::pid_t, *signal) };
    }
    let output = finish_with_deadline(child);
    let alive = |pid: &i32| unsafe { libc::kill(*pid, 0) == 0 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while pids.iter().any(alive) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let survivors: Vec<i32> = pids.iter().copied().filter(alive).collect();
    for pid in &survivors {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    let _ = std::fs::remove_dir_all(base);
    (output, survivors)
}

fn last_event(stdout: &[u8]) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(stdout);
    let last = stdout.lines().last().unwrap_or_default();
    serde_json::from_str(last).unwrap_or_else(|_| panic!("the stream must end in an event: {stdout}"))
}

/// SIGTERM is how a supervisor, a CI runner, or a frontend shutting down
/// stops a run. Every tool runs in a session of its own, so the signal
/// reaches openmax alone, and dying on it left the shell and its children
/// changing the project with nobody left to report to. The run stops the
/// tree first, ends its stream with the cancelled turn's done event, and
/// exits 143, the status of a job a SIGTERM stopped.
#[test]
fn sigterm_stops_a_print_run_and_its_tool_tree() {
    let tree = start_tool_tree("sigterm-print", &["--json", "-p", "start the tree"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGTERM)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the run: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(143), "{:?}\n{stderr}", output.status);
    let done = last_event(&output.stdout);
    assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("cancelled")), "{done}");
}

/// Ctrl+C at a shell sends SIGINT to openmax's process group, which no tool
/// is in. A stdio client gets the terminator a cancel gives it, then the 130
/// exit.
#[test]
fn sigint_stops_a_stdio_session_and_its_tool_tree() {
    let tree = start_tool_tree("sigint-stdio", &["--stdio"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGINT)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the session: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(130), "{:?}\n{stderr}", output.status);
    let done = last_event(&output.stdout);
    assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("cancelled")), "{done}");
}

/// A terminal that closes sends SIGHUP. A text run says the turn stopped and
/// exits 129.
#[test]
fn sighup_stops_a_text_print_run_and_its_tool_tree() {
    let tree = start_tool_tree("sighup-print", &["-p", "start the tree"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGHUP)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the run: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(129), "{:?}\n{stderr}", output.status);
    assert!(stderr.contains("openmax: stopped (cancelled)"), "{stderr}");
}

/// SIGQUIT (Ctrl+\ at a shell) ends a process by default with a core
/// dump and no cleanup, leaving the tool tree running under pid 1. The run
/// stops it as SIGTERM does instead and exits 131, a status and not a
/// death by signal, so no core is written.
#[test]
fn sigquit_stops_a_print_run_and_its_tool_tree() {
    let tree = start_tool_tree("sigquit-print", &["--json", "-p", "start the tree"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGQUIT)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the run: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(128 + libc::SIGQUIT), "{:?}\n{stderr}", output.status);
    let done = last_event(&output.stdout);
    assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("cancelled")), "{done}");
}

/// SIGUSR1 and SIGUSR2 end a process outright by default, so a supervisor
/// that sends one to stop a run left its tool tree running. Each stops the
/// run and exits 128 plus its number, which differs between macOS and Linux.
#[test]
fn sigusr1_stops_a_stdio_session_and_its_tool_tree() {
    let tree = start_tool_tree("sigusr1-stdio", &["--stdio"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGUSR1)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the session: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(128 + libc::SIGUSR1), "{:?}\n{stderr}", output.status);
    let done = last_event(&output.stdout);
    assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("cancelled")), "{done}");
}

#[test]
fn sigusr2_stops_a_text_print_run_and_its_tool_tree() {
    let tree = start_tool_tree("sigusr2-print", &["-p", "start the tree"], "");
    let (output, survivors) =
        signal_tool_tree(tree, &[(std::time::Duration::ZERO, libc::SIGUSR2)]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the run: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(128 + libc::SIGUSR2), "{:?}\n{stderr}", output.status);
    assert!(stderr.contains("openmax: stopped (cancelled)"), "{stderr}");
}

/// A round that writes a line of text, then runs `command` in bash.
fn sse_text_then_bash(text: &str, command: &str) -> String {
    let call = serde_json::json!({
        "index": 0, "id": "call_0", "type": "function",
        "function": {"name": "bash", "arguments": serde_json::json!({ "command": command }).to_string()}
    });
    sse(&[
        serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":null}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

/// Wait up to `bound` for `child` to exit and return its output; past it,
/// kill it and fail with its stderr.
fn finish_within(mut child: std::process::Child, bound: std::time::Duration) -> std::process::Output {
    let deadline = std::time::Instant::now() + bound;
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("still running after {bound:?}: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

/// A print run whose reader goes away, as `openmax -p ... | head -1` leaves
/// one once `head` has its line, or a parent that dies leaves it, made every
/// request and tool call left in its turn, ran its next prompts, and exited
/// 0, for output nobody read. Rust starts the process with SIGPIPE ignored,
/// so each write failed unseen. It now stops as a SIGPIPE would have stopped
/// it: the turn is cancelled, its running command stopped, what it did
/// saved, no later prompt starts, and the run exits 141, the status a shell
/// reports for a job a closed pipe ended. In text mode the run writes
/// nothing while the command runs, so the stop comes from the closed pipe
/// itself and not from a failed write. Every wait is bounded, and the stop,
/// which takes a fraction of a second, has ten times its 3 second deadline.
#[test]
fn a_print_run_stops_when_its_reader_closes_the_pipe() {
    let bound = std::time::Duration::from_secs(10);
    for json in [false, true] {
        let tag = if json { "reader-gone-json" } else { "reader-gone-text" };
        let (project, home) = fresh_dirs(tag);
        let pid_file = project.parent().unwrap().join("pids");
        let command = format!("echo $$ >> '{}'; exec sleep 7841", pid_file.display());
        let mut script = vec![(sse_text_then_bash("working\n", &command), true); 5];
        script.extend([(sse_text("done"), true), (sse_text("second"), true)]);
        let (base_url, requests, _server) = spawn_scripted_server(script);
        write_settings_with_mode(&home, &base_url, "auto");
        let mode: &[&str] = if json { &["--json"] } else { &[] };
        let mut child = cmd(&project, &home)
            .arg("--trust-project")
            .args(mode)
            .args(["-p", "work through the rounds", "-p", "then answer this"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The first line, read on a thread of its own so a run that never
        // writes one fails the test instead of hanging it.
        let (lines, first) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = reader.read_line(&mut line);
            let _ = lines.send((read.map(|_| line), reader));
        });
        let reader = match first.recv_timeout(bound) {
            Ok((Ok(line), reader)) if !line.is_empty() => reader,
            got => {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("{tag}: no first line ({:?}): {}", got.map(|(read, _)| read), String::from_utf8_lossy(&output.stderr));
            }
        };
        let deadline = std::time::Instant::now() + bound;
        let tool: i32 = loop {
            let recorded = std::fs::read_to_string(&pid_file).unwrap_or_default();
            if let Some(pid) = recorded.lines().find_map(|l| l.trim().parse().ok()) {
                break pid;
            }
            if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let output = child.wait_with_output().unwrap();
                panic!("{tag}: the command never started: {}", String::from_utf8_lossy(&output.stderr));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        // The reader has its first line and goes, with the round's command running.
        drop(reader);
        let closed = std::time::Instant::now();
        let output = finish_within(child, std::time::Duration::from_secs(30));
        let elapsed = closed.elapsed();
        let alive = || unsafe { libc::kill(tool, 0) == 0 };
        let stopped_by = std::time::Instant::now() + bound;
        while alive() && std::time::Instant::now() < stopped_by {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let survived = alive();
        if survived {
            unsafe { libc::kill(tool, libc::SIGKILL) };
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{tag}: {elapsed:?} from the closed pipe to {:?}", output.status);
        assert!(!survived, "{tag}: the round's command outlived the run: {stderr}");
        assert_eq!(output.status.code(), Some(141), "{tag}: {:?}\n{stderr}", output.status);
        // The first round's request only: neither the next round nor the second prompt asked.
        assert_eq!(requests.lock().unwrap().len(), 1, "{tag}: a request was made after the reader left\n{stderr}");
        assert_eq!(stderr.matches("openmax: stdout was closed; stopping the work left").count(), 1, "{tag}: {stderr}");
        // The cancelled round is saved, so `--continue` resumes from it.
        let sessions = home.join(".openmax").join("sessions");
        let saved: String = std::fs::read_dir(&sessions)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".messages.json"))
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .collect();
        assert!(saved.contains("work through the rounds") && saved.contains(r#""role":"tool""#), "{tag}: {saved}");
        assert!(!saved.contains("then answer this"), "{tag}: the second prompt was recorded: {saved}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A reader can go before any turn starts: before the run is launched, or
/// while the run waits on the session index lock to open its session, a
/// wait another openmax process can hold for any length of time. Either way
/// no model request is made, and the close stops the run as a signal does,
/// with the same deadline: here the debug build's 1 second
/// (OPENMAX_TEST_STOP_SETTLE_MS), so a run held on the lock past it ends
/// with 141 instead of waiting on.
#[test]
fn a_print_run_whose_reader_goes_before_its_turn_asks_nothing() {
    let deadline = std::time::Duration::from_secs(1);
    for held in [false, true] {
        let tag = if held { "reader-gone-at-setup" } else { "reader-gone-at-launch" };
        let (project, home) = fresh_dirs(tag);
        let (base_url, requests, _server) = spawn_scripted_server(vec![(sse_text("done"), true); 2]);
        write_settings_with_mode(&home, &base_url, "auto");
        let sessions = home.join(".openmax").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock_path = sessions.join("index.lock");
        let lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path).unwrap();
        if held {
            lock.try_lock().expect("nothing else holds the lock yet");
        }
        // Close-on-exec, so no process this suite starts holds the read end.
        let (read_end, write_end) = std::io::pipe().unwrap();
        // Closed before the launch, or held until the run waits on the lock.
        let mut read_end = held.then_some(read_end);
        let mut child = cmd(&project, &home)
            .env("OPENMAX_TEST_STOP_SETTLE_MS", deadline.as_millis().to_string())
            .args(["--trust-project", "--json", "-p", "answer this"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(write_end))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let closed = std::time::Instant::now();
        if held {
            // The run opens the lock file just before it waits on it.
            let opened_by = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !holds_open(child.id() as libc::pid_t, &lock_path) {
                if std::time::Instant::now() >= opened_by || child.try_wait().unwrap().is_some() {
                    let _ = child.kill();
                    let output = child.wait_with_output().unwrap();
                    panic!("{tag}: the run never waited on the lock: {}", String::from_utf8_lossy(&output.stderr));
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            read_end = None;
        }
        drop(read_end);
        let closed = if held { std::time::Instant::now() } else { closed };
        let output = finish_within(child, std::time::Duration::from_secs(30));
        let elapsed = closed.elapsed();
        drop(lock);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{tag}: {elapsed:?} from the closed pipe to {:?}", output.status);
        assert_eq!(output.status.code(), Some(141), "{tag}: {:?}\n{stderr}", output.status);
        assert_eq!(requests.lock().unwrap().len(), 0, "{tag}: a model request was made\n{stderr}");
        assert_eq!(stderr.matches("openmax: stdout was closed; stopping the work left").count(), 1, "{tag}: {stderr}");
        // Held on the lock, the run ends at the deadline; the bound leaves
        // a slow machine ten times the deadline for the exit itself.
        assert!(elapsed < deadline * 11, "{tag}: took {elapsed:?}, past the {deadline:?} deadline\n{stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A run that wrote all of its output exits with its own status even when
/// its reader leaves before the process exits, as `grep -q` leaves once it
/// has its match: 141 is for output that could not be delivered, and a
/// script under `set -o pipefail` would read it as a failed run. The reader
/// here reads everything, then the run is held (SIGSTOP) while the pipe
/// closes, so the close lands after its last write, before it exits.
#[test]
fn a_print_run_whose_output_was_all_read_exits_with_its_own_status() {
    let bound = std::time::Duration::from_secs(10);
    for json in [false, true] {
        let tag = if json { "all-read-json" } else { "all-read-text" };
        let (project, home) = fresh_dirs(tag);
        let (base_url, requests, _server) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true); 2]);
        write_settings_with_mode(&home, &base_url, "auto");
        let mode: &[&str] = if json { &["--json"] } else { &[] };
        let mut child = cmd(&project, &home)
            .arg("--trust-project")
            .args(mode)
            .args(["-p", "answer this"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The whole output, read on a thread so a run that never ends it
        // fails the test instead of hanging it: the done event, or the
        // answer and the blank line after it.
        let (sent, read) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            let mut all = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                all.push_str(&line);
                if if json { line.contains(r#""type":"done""#) } else { all.ends_with("stub says hi\n\n") } {
                    break;
                }
            }
            let _ = sent.send((all, reader));
        });
        let Ok((all, reader)) = read.recv_timeout(bound) else {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("{tag}: the output never ended: {}", String::from_utf8_lossy(&output.stderr));
        };
        let pid = child.id() as libc::pid_t;
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        drop(reader);
        std::thread::sleep(std::time::Duration::from_millis(50));
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let output = finish_within(child, std::time::Duration::from_secs(30));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(all.contains("stub says hi"), "{tag}: {all}");
        assert_eq!(output.status.code(), Some(0), "{tag}: {:?}\n{stderr}", output.status);
        assert_eq!(requests.lock().unwrap().len(), 1, "{tag}: {stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A close matters for as long as work can follow in the run, not only
/// until the run's own prompts are done: here a `--second-look` run whose
/// first session finished and was read to its end, and whose reader leaves
/// before the second session can open, which waits on the session index
/// lock the test holds. The close stops the run there within the stop's
/// deadline (1 second here, OPENMAX_TEST_STOP_SETTLE_MS), the second
/// session asks nothing, and the run keeps the first session's status,
/// since its output was all written. The run is held (SIGSTOP) as soon as
/// the first session's last line is read, and the attempt counts only when
/// the index then still lists that session alone, so the second session
/// has not opened; a run that got further is started again.
#[test]
fn a_second_look_stops_when_the_reader_leaves_before_it_starts() {
    let (deadline, bound) = (std::time::Duration::from_secs(1), std::time::Duration::from_secs(10));
    for attempt in 1..=5 {
        let (project, home) = fresh_dirs("reader-gone-before-second-look");
        let (base_url, requests, _server) = spawn_scripted_server(vec![(HELLO_SSE.to_string(), true); 2]);
        write_settings_with_mode(&home, &base_url, "auto");
        let sessions = home.join(".openmax").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(sessions.join("index.lock")).unwrap();
        let mut child = cmd(&project, &home)
            .env("OPENMAX_TEST_STOP_SETTLE_MS", deadline.as_millis().to_string())
            .args(["--trust-project", "--json", "--second-look", "-p", "answer this"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        // The first session's output, read to its end on a thread, which
        // holds the run the moment it has the last line.
        let (sent, read) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.contains(r#""type":"done""#) {
                line.clear();
            }
            unsafe { libc::kill(pid, libc::SIGSTOP) };
            let _ = sent.send((line, reader));
        });
        let got = read.recv_timeout(bound);
        let Ok((line, reader)) = got else {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("the first session never ended: {}", String::from_utf8_lossy(&output.stderr));
        };
        assert!(line.contains(r#""stop_reason":"stop""#), "the first session did not finish: {line}");
        let index = std::fs::read_to_string(sessions.join("index.json")).unwrap_or_default();
        let listed = serde_json::from_str::<Vec<serde_json::Value>>(&index).map_or(0, |listed| listed.len());
        if lock.try_lock().is_err() || listed != 1 {
            unsafe { libc::kill(pid, libc::SIGCONT) };
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(project.parent().unwrap());
            eprintln!("attempt {attempt}: the run got past the first session before it was held; again");
            continue;
        }
        drop(reader);
        let closed = std::time::Instant::now();
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let output = finish_within(child, std::time::Duration::from_secs(30));
        let elapsed = closed.elapsed();
        drop(lock);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{elapsed:?} from the closed pipe to {:?}", output.status);
        assert_eq!(output.status.code(), Some(0), "{:?}\n{stderr}", output.status);
        assert_eq!(requests.lock().unwrap().len(), 1, "the second session asked the endpoint\n{stderr}");
        assert!(stderr.contains("openmax: stdout was closed; stopping the work left"), "{stderr}");
        assert!(elapsed < deadline * 11, "took {elapsed:?}, past the {deadline:?} deadline\n{stderr}");
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
        return;
    }
    panic!("the run got past its first session before it could be held, five times");
}

/// Output no reader can leave, a file or /dev/null, runs a turn to its end
/// with every request made, and exits 0. So does a file that refuses the
/// writes: a write error that is not a reader leaving (here EFBIG, a file at
/// its size limit, as a full disk's ENOSPC is another) drops the text and
/// the run goes on, as it always did.
#[test]
fn a_print_run_into_a_file_or_dev_null_runs_to_its_end() {
    for (tag, json) in [("to-file", false), ("to-dev-null", true), ("to-a-full-file", false)] {
        let (project, home) = fresh_dirs(tag);
        let mut script = vec![(sse_text_then_bash("working\n", "true"), true); 3];
        script.push((sse_text("done"), true));
        let (base_url, requests, _server) = spawn_scripted_server(script);
        write_settings_with_mode(&home, &base_url, "auto");
        let file = project.parent().unwrap().join("stdout.txt");
        // The full file is at the size limit the run gets below, which the
        // session's own files stay well under.
        const LIMIT: u64 = 1 << 20;
        const WHOLE: &str = "working\nworking\nworking\ndone\n\n";
        let full = tag == "to-a-full-file";
        std::fs::write(&file, if full { vec![b'x'; LIMIT as usize] } else { Vec::new() }).unwrap();
        let out = match json {
            true => std::fs::File::create("/dev/null").unwrap(),
            false => std::fs::OpenOptions::new().append(true).open(&file).unwrap(),
        };
        let mode: &[&str] = if json { &["--json"] } else { &[] };
        let mut command = cmd(&project, &home);
        if full {
            use std::os::unix::process::CommandExt;
            // SAFETY: setrlimit and sigaction are async-signal-safe, and
            // nothing else runs between fork and exec. With SIGXFSZ ignored,
            // a write past the limit fails with EFBIG.
            unsafe {
                command.pre_exec(|| {
                    let limit = libc::rlimit { rlim_cur: LIMIT as libc::rlim_t, rlim_max: libc::RLIM_INFINITY };
                    let mut ignore: libc::sigaction = std::mem::zeroed();
                    ignore.sa_sigaction = libc::SIG_IGN;
                    match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == 0
                        && libc::sigaction(libc::SIGXFSZ, &ignore, std::ptr::null_mut()) == 0
                    {
                        true => Ok(()),
                        false => Err(std::io::Error::last_os_error()),
                    }
                });
            }
        }
        let child = command
            .arg("--trust-project")
            .args(mode)
            .args(["-p", "work through the rounds"])
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = finish_within(child, std::time::Duration::from_secs(30));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{tag}: {stderr}");
        assert_eq!(requests.lock().unwrap().len(), 4, "{tag}: {stderr}");
        assert!(!stderr.contains("stdout was closed"), "{tag}: {stderr}");
        match (json, full) {
            (true, _) => {}
            // Some of the output was refused (macOS takes one write that
            // starts at the limit itself; Linux refuses it too).
            (false, true) => assert!(std::fs::metadata(&file).unwrap().len() < LIMIT + WHOLE.len() as u64, "{tag}"),
            (false, false) => assert_eq!(std::fs::read_to_string(&file).unwrap(), WHOLE, "{tag}"),
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// SIGINT, SIGHUP and SIGQUIT stop a sub-agent as SIGTERM does (the thesis
/// gate's case): the run exits 128 plus the signal's number with the child's
/// tool tree stopped, its worktree removed, and what it wrote committed to
/// its branch, which the last line names. A text run says the turn stopped.
#[test]
fn sigint_sighup_and_sigquit_stop_a_sub_agent_and_keep_its_work() {
    let start = |signal: libc::c_int, json: bool| {
        let (project, home) = sub_agent_repo(&format!("sub-agent-signal-{signal}"));
        let pids = project.parent().unwrap().join("pids");
        let tree = format!(
            "echo partial > partial.txt; echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841",
            p = pids.display()
        );
        let (base_url, _requests, _server) = spawn_scripted_server(vec![
            (sse_tool_call("bash", serde_json::json!({ "command": tree })), true),
            (sse_text("done"), true),
        ]);
        write_settings_with_mode(&home, &base_url, "auto");
        open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
        let mut command = cmd(&project, &home);
        sighup_in_child(&mut command, libc::SIG_DFL);
        command.envs(SUB_AGENT_GIT).args(["--subagent", "start the tree", "--worktree"]);
        if json {
            command.arg("--json");
        }
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        (signal, json, child, pids, project)
    };
    let runs = [start(libc::SIGINT, true), start(libc::SIGHUP, false), start(libc::SIGQUIT, true)];
    // Each is signalled once its tree runs, and all are stopping at once.
    let stopping: Vec<_> = runs
        .into_iter()
        .map(|(signal, json, mut child, pids, project)| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let started = loop {
                let text = std::fs::read_to_string(&pids).unwrap_or_default();
                let started: Vec<i32> = text.lines().filter_map(|line| line.trim().parse().ok()).collect();
                if started.len() == 2 || std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                    break started;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            unsafe { libc::kill(child.id() as libc::pid_t, signal) };
            (signal, json, child, started, project)
        })
        .collect();
    for (signal, json, child, started, project) in stopping {
        let out = finish_with_deadline(child);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(started.len(), 2, "the tool tree never started: {stderr}");
        let alive = |pid: &i32| unsafe { libc::kill(*pid, 0) == 0 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while started.iter().any(alive) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let survivors: Vec<i32> = started.iter().copied().filter(alive).collect();
        for pid in &survivors {
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        assert!(survivors.is_empty(), "signal {signal}: tool processes outlived the run: {survivors:?}\n{stderr}");
        assert_eq!(out.status.code(), Some(128 + signal), "{stderr}");
        assert!(!project.join(".worktrees").exists(), "{stderr}");
        let branch = stderr
            .lines()
            .last()
            .and_then(|line| line.strip_prefix("openmax: the sub-agent's changes are on branch "))
            .and_then(|rest| rest.split(": ").next())
            .unwrap_or_else(|| panic!("signal {signal}: {stderr}"));
        assert_eq!(git(&project, &["show", &format!("{branch}:partial.txt")]), "partial");
        if json {
            let done = last_event(&out.stdout);
            assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("cancelled")), "{done}");
        } else {
            assert!(stderr.contains("openmax: stopped (cancelled)"), "{stderr}");
        }
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// A signal while git makes a sub-agent's worktree does not wait for git,
/// which here runs a post-checkout hook that takes 30 seconds and keeps
/// running through SIGTERM: git's process group, the hook in it, gets
/// SIGTERM and then SIGKILL, and the run exits 128 plus the signal's number,
/// leaving no worktree and no branch. The cleanup, which the stop waits for,
/// runs no hook: a reference-transaction hook that would take 30 seconds over
/// the branch's deletion does not run.
#[test]
fn a_signal_while_git_makes_a_sub_agents_worktree_stops_git_and_leaves_nothing() {
    let (project, home) = sub_agent_repo("sub-agent-launch-signal");
    write_settings(&home, "http://127.0.0.1:9/v1");
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();
    let base = project.parent().unwrap().to_path_buf();
    let hook = project.join(".git/hooks/post-checkout");
    let script = format!(
        "#!/bin/sh\ntrap 'echo term > \"{b}/hook.term\"' TERM\necho $$ > \"{b}/hook.pid\"\ni=0\nwhile [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done\n",
        b = base.display()
    );
    std::fs::write(&hook, script).unwrap();
    // Takes 30 seconds over the deletion of a sub-agent's branch, whose new
    // value is all zeros.
    let deletion = "#!/bin/sh\nwhile read old new ref; do\n  case $ref in refs/heads/subagent/*) case $new in *[!0]*) ;; *) sleep 30 ;; esac ;; esac\ndone\n";
    let refs = project.join(".git/hooks/reference-transaction");
    std::fs::write(&refs, deletion).unwrap();
    for hook in [&hook, &refs] {
        std::fs::set_permissions(hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    let mut command = cmd(&project, &home);
    command.envs(SUB_AGENT_GIT).args(["--subagent", "edit the notes", "--worktree"]);
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let hook_pid = loop {
        // Only a whole line: the hook may be writing it.
        let text = std::fs::read_to_string(base.join("hook.pid")).unwrap_or_default();
        if let Some(pid) = text.strip_suffix('\n').and_then(|pid| pid.parse::<i32>().ok()) {
            break pid;
        }
        if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            panic!("the hook never ran: {}", String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let out = finish_with_deadline(child);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let alive = || unsafe { libc::kill(hook_pid, 0) == 0 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let survived = alive();
    if survived {
        unsafe { libc::kill(hook_pid, libc::SIGKILL) };
    }
    let termed = base.join("hook.term").exists();
    let left = (project.join(".worktrees").exists(), git(&project, &["branch", "--list", "subagent/*"]));
    let listed = git(&project, &["worktree", "list"]).lines().count();
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(out.status.code(), Some(143), "{stderr}");
    assert!(stderr.contains("openmax: cannot make the sub-agent's worktree: a signal stopped it"), "{stderr}");
    assert!(termed, "the hook was not sent SIGTERM: {stderr}");
    assert!(!survived, "the hook outlived the run: {stderr}");
    assert_eq!((left, listed), ((false, String::new()), 1), "{stderr}");
}

/// A second signal while the first is still stopping the tools exits
/// without waiting for that stop. Exiting runs no destructor, so the tool
/// groups must still be killed on the way out. This tree ignores SIGTERM, so
/// the cancel's grace is still running when the second signal lands, and
/// only that kill stops it.
#[test]
fn a_second_signal_kills_the_tool_tree_on_the_way_out() {
    let tree = start_tool_tree("sigterm-twice", &["--json", "-p", "start the tree"], "trap '' TERM; ");
    let (output, survivors) = signal_tool_tree(
        tree,
        &[
            (std::time::Duration::ZERO, libc::SIGTERM),
            (std::time::Duration::from_millis(100), libc::SIGTERM),
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(survivors.is_empty(), "tool processes outlived the run: {survivors:?}\n{stderr}");
    assert_eq!(output.status.code(), Some(143), "{:?}\n{stderr}", output.status);
}

/// A run that ends with its tools stopped leaves nothing for the next launch
/// to read. A tool round that finished strikes its group from the record as
/// it ends, which the record of a stdio session that is still running
/// shows: one line adds the group and the next strikes it. The second
/// signal's kill clears each group it killed. Either exit then removes the
/// record and the run directory it leaves empty.
#[test]
fn a_run_that_stops_its_tools_leaves_no_record_of_them() {
    let (project, home) = fresh_dirs("record-finished");
    // A leader that has already exited when its spawn returns still has its
    // start time read, so even a call this short is recorded.
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": "true" })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let mut session = cmd(&project, &home)
        .args(["--trust-project", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = session.stdin.take().unwrap();
    let mut reader = BufReader::new(session.stdout.take().unwrap());
    writeln!(stdin, r#"{{"cmd":"user","text":"run it"}}"#).unwrap();
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 && !line.contains(r#""type":"done""#) {
        line.clear();
    }
    let run = home.join(".openmax").join("run");
    // The record's own thread writes it, which can be after the turn's end
    // reaches stdout.
    let record = run.join(format!("{}.groups", session.id()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let during = loop {
        let during = std::fs::read_to_string(&record).unwrap_or_default();
        if during.lines().count() >= 3 || std::time::Instant::now() >= deadline {
            break during;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    drop(stdin);
    let finished = finish_with_deadline(session);
    let finished_left = run.exists();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());

    let ToolTree { child, _stdin, pids, base } =
        start_tool_tree("record-killed", &["--json", "-p", "start the tree"], "trap '' TERM; ");
    // The record's thread writes the group just after its spawn returns, which
    // can be after the tree has written its pids, and then starts the watcher.
    // Once the watcher runs, that thread has nothing left to do before the
    // signals, so the exit's bounded wait for it covers removing the record.
    let record = base.join("home").join(".openmax").join("run").join(format!("{}.groups", child.id()));
    let watched = watcher(&record);
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    std::thread::sleep(std::time::Duration::from_millis(100));
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let killed = finish_with_deadline(child);
    let killed_left = base.join("home").join(".openmax").join("run").exists();
    for pid in &pids {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    let _ = std::fs::remove_dir_all(&base);
    let stderr = String::from_utf8_lossy(&finished.stderr);
    assert!(finished.status.success(), "{:?}\n{stderr}", finished.status);
    let lines: Vec<&str> = during.lines().collect();
    assert_eq!(lines.len(), 3, "a running session's record after one tool round: {during:?}\n{stderr}");
    assert_eq!(lines[2], format!("-{}", lines[1]), "a finished tool round left its group listed: {during:?}");
    assert!(!finished_left, "a run whose tool round finished left its record\n{stderr}");
    let stderr = String::from_utf8_lossy(&killed.stderr);
    assert!(watched.is_some(), "the run's first tool started no watcher of {}\n{stderr}", record.display());
    assert_eq!(killed.status.code(), Some(143), "{:?}\n{stderr}", killed.status);
    assert!(!killed_left, "a run whose second signal killed its tools left their record\n{stderr}");
}

/// SIGKILL, or a crash that runs no handler, gives openmax no chance to stop
/// its tools, and once its watcher is gone too, the tool tree runs on under
/// pid 1. The run keeps a record of its live tool groups in `~/.openmax/run`,
/// and the next launch (here `--check`) stops each group a dead run recorded
/// and removes the record.
#[test]
fn the_next_launch_stops_the_tool_tree_a_killed_run_left_behind() {
    launch_after_a_kill("sigkill-reap", None, &["--check"]);
}

/// A print run, a stdio session and a sub-agent stop the tree as well, and
/// before they start a session, so before any tool of their own: each here
/// is refused for a settings flag (`--api-key` beside the provider
/// settings.json selects), which ends it before any session, and has stopped
/// the tree all the same.
#[test]
fn a_print_run_stops_the_tool_tree_a_killed_run_left_behind_before_its_session() {
    let provider = Some(r#"{"provider":"p","model":"m"}"#);
    let print = launch_after_a_kill("sigkill-reap-print", provider, &["--api-key", "sk-k", "-p", "go"]);
    let stderr = String::from_utf8_lossy(&print.stderr);
    assert_eq!(print.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--api-key is the key for settings.json's base_url"), "{stderr}");
}

#[test]
fn a_stdio_session_stops_the_tool_tree_a_killed_run_left_behind_before_it_starts() {
    let provider = Some(r#"{"provider":"p","model":"m"}"#);
    let stdio = launch_after_a_kill("sigkill-reap-stdio", provider, &["--api-key", "sk-k", "--stdio"]);
    let stderr = String::from_utf8_lossy(&stdio.stderr);
    assert_eq!(stdio.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--api-key is the key for settings.json's base_url"), "{stderr}");
}

#[test]
fn a_sub_agent_stops_the_tool_tree_a_killed_run_left_behind_before_it_starts() {
    let provider = Some(r#"{"provider":"p","model":"m"}"#);
    let args = ["--api-key", "sk-k", "--subagent", "go", "--worktree"];
    let sub_agent = launch_after_a_kill("sigkill-reap-subagent", provider, &args);
    let stderr = String::from_utf8_lossy(&sub_agent.stderr);
    assert_eq!(sub_agent.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--api-key is the key for settings.json's base_url"), "{stderr}");
}

/// Kill a print run outright, its watcher first, once its record lists the
/// group of its `bash` call, whose tree ignores SIGTERM, so only the SIGKILL
/// after the grace stops it. Then launch openmax with `next`, on the same
/// home and project and with `settings` as its settings.json if given,
/// before the killed run's parent, this test, has waited for it: until then
/// the killed run holds its pid and its start time, as an exited process.
/// Asserts that the launch stopped the tree and removed the record and the
/// run directory, and returns the launch's output.
fn launch_after_a_kill(tag: &str, settings: Option<&str>, next: &[&str]) -> std::process::Output {
    let ToolTree { mut child, _stdin, pids, base } =
        start_tool_tree(tag, &["--json", "-p", "start the tree"], "trap '' TERM; ");
    let home = base.join("home");
    let record = home.join(".openmax").join("run").join(format!("{}.groups", child.id()));
    // The group is recorded just after its spawn returns, which can be after
    // the tree has written its pids.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::fs::read_to_string(&record).unwrap_or_default().lines().count() < 2
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let watched = kill_watcher(&record);
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    // Returns once the run has exited, and leaves it unwaited for.
    let (mut info, options) = (unsafe { std::mem::zeroed::<libc::siginfo_t>() }, libc::WEXITED | libc::WNOWAIT);
    let exited = match unsafe { libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, options) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    };
    let alive = |pid: &i32| unsafe { libc::kill(*pid, 0) == 0 };
    let survived_the_kill = pids.iter().all(alive);
    let recorded = record.exists();
    if let Some(settings) = settings {
        std::fs::write(home.join(".openmax").join("settings.json"), settings).unwrap();
    }
    let launch = cmd(&base.join("project"), &home).args(next).output().unwrap();
    let _ = child.wait();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while pids.iter().any(alive) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let survivors: Vec<i32> = pids.iter().copied().filter(alive).collect();
    for pid in &survivors {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    let record_kept = record.exists();
    let run_kept = record.parent().unwrap().exists();
    let _ = std::fs::remove_dir_all(&base);
    let stderr = String::from_utf8_lossy(&launch.stderr);
    assert!(exited.is_ok(), "waitid: {exited:?}");
    assert!(watched, "the run's first tool started no watcher of {}", record.display());
    assert!(survived_the_kill, "the tool tree did not outlive SIGKILL, so this proves nothing: {pids:?}");
    assert!(recorded, "the killed run left no record of its tool groups at {}", record.display());
    assert!(survivors.is_empty(), "the next launch left the tool tree running: {survivors:?}\n{stderr}");
    assert!(!record_kept, "the record outlived the launch that stopped its groups");
    assert!(!run_kept, "the run directory outlived the launch that emptied it");
    launch
}

/// A pid in a dead run's record can since name another process, which the
/// record's start time tells apart: the next launch leaves it running and
/// only removes the stale record.
#[test]
fn the_next_launch_never_stops_a_process_that_took_a_recorded_pid() {
    use std::os::unix::process::CommandExt;
    let (project, home) = fresh_dirs("reap-reused-pid");
    let mut bystander = Command::new("sleep").arg("300").process_group(0).spawn().unwrap();
    let mut gone = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn().unwrap();
    gone.wait().unwrap();
    let run = home.join(".openmax").join("run");
    std::fs::create_dir_all(&run).unwrap();
    let record = run.join(format!("{}.groups", gone.id()));
    std::fs::write(&record, format!("1\n{} 1\n", bystander.id())).unwrap();
    let check = cmd(&project, &home).arg("--check").output().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let alive = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    let record_kept = record.exists();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(alive, "a process the record does not name was stopped\n{stderr}");
    assert!(!record_kept, "the stale record outlived the launch");
}

/// An openmax that a left-behind tool's script starts runs in that tool's
/// group, which the record of the killed run, whose watcher was killed
/// first, lists. A launch never signals the group it runs in, which would
/// end it as it starts: it runs to its end and leaves the tool's group
/// running with its record in place, so the next launch outside the group
/// stops it and removes the record.
#[test]
fn a_launch_from_a_left_behind_tool_does_not_stop_its_own_group() {
    let preamble = format!(
        "(until [ -f ../go ]; do sleep 0.02; done; HOME=\"$(cd ../home && pwd)\" '{bin}' --check \
         > /dev/null 2>&1; echo $? > ../status) & ",
        bin = openmax_bin()
    );
    let ToolTree { mut child, _stdin, pids, base } =
        start_tool_tree("reap-own-group", &["--json", "-p", "start the tree"], &preamble);
    let home = base.join("home");
    let record = home.join(".openmax").join("run").join(format!("{}.groups", child.id()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::fs::read_to_string(&record).unwrap_or_default().lines().count() < 2
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let watched = kill_watcher(&record);
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();
    let recorded = record.exists();
    std::fs::write(base.join("go"), "").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        let status = std::fs::read_to_string(base.join("status")).unwrap_or_default();
        if status.ends_with('\n') || std::time::Instant::now() >= deadline {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let alive = |pid: &i32| unsafe { libc::kill(*pid, 0) == 0 };
    let tree_alive = pids.iter().all(alive);
    let record_kept = record.exists();
    let outside = cmd(&base.join("project"), &home).arg("--check").output().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while pids.iter().any(alive) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let survivors: Vec<i32> = pids.iter().copied().filter(alive).collect();
    for pid in &survivors {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    let record_left = record.exists();
    let _ = std::fs::remove_dir_all(&base);
    let stderr = String::from_utf8_lossy(&outside.stderr);
    assert!(watched, "the run's first tool started no watcher of {}", record.display());
    assert!(recorded, "the killed run left no record of its tool groups at {}", record.display());
    assert_eq!(status.trim(), outside.status.code().unwrap().to_string(), "the launch inside the tool's group");
    assert!(tree_alive, "a launch stopped the group it runs in: {pids:?}");
    assert!(record_kept, "the launch inside the tool's group removed the record that lists it");
    assert!(survivors.is_empty(), "the launch outside the group left the tool tree running: {survivors:?}\n{stderr}");
    assert!(!record_left, "the record outlived the launch that stopped its groups");
}

/// A consumer that stops reading leaves the run blocked in a write to a full
/// pipe, so the first signal never reaches the stopped turn: the run stays
/// up. The second must still end it: waiting for stdout on the way out
/// would hold the exit until something drained the pipe, and only SIGKILL,
/// under which the run stops none of its tools itself, would end it.
#[test]
fn a_second_signal_exits_while_output_is_stuck_on_a_full_pipe() {
    use std::os::fd::AsRawFd;
    let (project, home) = fresh_dirs("sigterm-stuck-pipe");
    let (base_url, _requests, _server) =
        spawn_scripted_server(vec![(sse_text(&"x".repeat(1 << 20)), true)]);
    write_settings(&home, &base_url);
    let mut child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "say a lot"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Held and never read until the run has ended. The answer is sixteen
    // times what a pipe holds, so once the bytes waiting in the pipe stop
    // growing, the run is blocked writing the rest.
    let mut stdout = child.stdout.take().unwrap();
    let queued = || {
        let mut n: libc::c_int = 0;
        // SAFETY: FIONREAD writes one int, the bytes waiting in the pipe.
        unsafe { libc::ioctl(stdout.as_raw_fd(), libc::FIONREAD, &mut n) };
        n
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let (mut last, mut steady) = (0, 0);
    while steady < 3 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let now = queued();
        steady = if now > 0 && now == last { steady + 1 } else { 0 };
        last = now;
    }
    let pid = child.id() as libc::pid_t;
    let signal = || unsafe { libc::kill(pid, libc::SIGTERM) };
    signal();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let stuck = child.try_wait().unwrap().is_none();
    signal();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let mut written = Vec::new();
    let _ = stdout.read_to_end(&mut written);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert!(steady >= 3, "the output never stalled on the full pipe");
    // A precondition, not the behavior under test: while the writer is
    // blocked, the run cannot act on the first signal. A change that lets it
    // must stall this run another way to keep covering the second signal.
    assert!(
        stuck,
        "precondition: the first signal ended a run whose writer was blocked, so this \
         test no longer reaches the second signal's exit; stall the run another way"
    );
    let status = status.expect("the second signal did not end a run stuck writing its output");
    assert_eq!(status.code(), Some(143), "{status:?}");
    let written = String::from_utf8_lossy(&written);
    assert!(!written.contains(r#""type":"done""#), "the stuck run still finished its stream");
}

/// A reload reads every extension manifest, and a read can stall: here the
/// manifest is a pipe nobody writes. No turn runs during a reload, so a
/// signal must end the session at once; waiting the read out held the stop
/// until a second signal.
#[test]
fn a_signal_ends_a_stdio_session_stalled_in_a_reload() {
    use std::os::unix::ffi::OsStrExt;
    let (project, home) = fresh_dirs("sigterm-reload");
    write_settings(&home, "http://127.0.0.1:9/v1");
    let mut child = cmd(&project, &home)
        .args(["--trust-project", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A session that never says hello would hold the read below: past the
    // wait, the run is killed, which ends its stdout.
    let (said_hello, watch) = std::sync::mpsc::channel::<()>();
    let pid = child.id() as libc::pid_t;
    std::thread::spawn(move || {
        let wait = std::time::Duration::from_secs(10);
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watch.recv_timeout(wait) {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    });
    let mut hello = String::new();
    let _ = BufReader::new(child.stdout.take().unwrap()).read_line(&mut hello);
    let _ = said_hello.send(());
    if !hello.contains(r#""type":"hello""#) {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!("no hello: {hello}{}", String::from_utf8_lossy(&output.stderr));
    }
    let tools = project.join(".openmax").join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    let pipe = tools.join("stalled.toml");
    let path = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    // SAFETY: mkfifo reads one NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0, "{}", std::io::Error::last_os_error());
    writeln!(stdin, r#"{{"cmd":"reload"}}"#).unwrap();
    // A write end opens without blocking only once the reload is reading the
    // pipe. Held open and never written, it keeps that read waiting.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let _writer = loop {
        use std::os::unix::fs::OpenOptionsExt;
        let opened =
            std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(&pipe);
        if let Ok(writer) = opened {
            break writer;
        }
        if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("the reload never read the manifest: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    drop(stdin);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    let status = status.expect("SIGTERM did not end a session stalled in a reload");
    assert_eq!(status.code(), Some(143), "{status:?}");
}

/// When the test takes the session index lock, or for one case the trust
/// store's, standing in for another openmax process on the same data dir
/// whose write takes as long as it likes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum IndexHeld {
    /// From before the run starts: its session setup waits on the lock.
    FromLaunch,
    /// As `FromLaunch`, but the lock is freed a moment after the signal, so
    /// the session opens inside the stop's deadline. No turn ran: the stop
    /// must remove the session it opened, not leave it indexed.
    OpenFreedAfterTheSignal,
    /// Once a stdio session has said hello, before its first turn: starting
    /// that turn claims the session, which waits on the lock.
    BeforeTheTurn,
    /// As `BeforeTheTurn`, but the lock is freed a moment after the signal,
    /// so the turn starts inside the stop's deadline: the stop must cancel
    /// that turn and end its stream with the cancelled `done`, not exit
    /// past a turn it never stopped.
    FreedAfterTheSignal,
    /// Once a stdio session has said hello, before a `reload`: the reload
    /// claims the session, which waits on the lock. No turn runs, so the
    /// stop must end the session without an answer to the reload, and the
    /// empty session it leaves stays indexed.
    BeforeAReload,
    /// Once a stdio session has said hello, the trust store's lock instead
    /// of the index, before an `approval_mode`: saving the mode waits on it.
    /// The stop must end the session without an answer to the command, and
    /// with the index free it removes the empty session.
    TrustBeforeAnApprovalMode,
    /// While a fresh run's first turn waits on a model that never answers:
    /// nothing is saved, so the stop removes the empty session, and that
    /// removal waits on the lock.
    DuringTheTurn,
    /// Once the model hung up on a fresh run's first request and stopped
    /// listening, so the turn is retrying. The cancelled turn's save then
    /// waits on the lock inside a runtime worker, and that worker can be the
    /// one left to drive the runtime's timers: no runtime timer fires until
    /// the lock is free.
    AfterTheModelHungUp,
    /// While a stdio session's second turn waits on a model that never
    /// answers, once its first turn finished and saved history. The session
    /// is not empty, so the stop must keep it without a warning, even when
    /// the deadline passes before the empty-session check gets its turn.
    AfterASavedTurn,
}

/// Whether process `pid` has the file at `path` open, matched by device and
/// inode: through proc_pidinfo's descriptor list on macOS and /proc/<pid>/fd
/// elsewhere. A run opens a lock file just before it waits on it, so a test
/// holding the lock knows the run is waiting once this holds.
fn holds_open(pid: libc::pid_t, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(file) = std::fs::metadata(path) else { return false };
    #[cfg(not(target_vendor = "apple"))]
    {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
        fds.flatten().any(|fd| std::fs::metadata(fd.path()).is_ok_and(|m| (m.dev(), m.ino()) == (file.dev(), file.ino())))
    }
    #[cfg(target_vendor = "apple")]
    {
        /// <sys/proc_info.h>'s `vnode_fdinfowithpath`, which libc does not
        /// declare: a 24-byte `proc_fileinfo`, then the vnode and its path.
        #[repr(C)]
        struct VnodeFdInfoWithPath {
            _file: [u64; 3],
            vnode: libc::vnode_info_path,
        }
        const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
        let entry = std::mem::size_of::<libc::proc_fdinfo>();
        let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 256];
        // SAFETY: the buffer holds `fds.len()` entries, and its size in bytes is passed.
        let listed = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), (fds.len() * entry) as libc::c_int)
        };
        fds.truncate(usize::try_from(listed).unwrap_or(0) / entry);
        fds.iter().filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32).any(|fd| {
            let mut info = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
            let size = std::mem::size_of::<VnodeFdInfoWithPath>() as libc::c_int;
            // SAFETY: `info` is a zeroed buffer of the size passed, and every
            // byte pattern is a valid value of its plain integer fields.
            let stat = unsafe {
                if libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, info.as_mut_ptr().cast(), size) != size {
                    return false;
                }
                info.assume_init().vnode.vip_vi.vi_stat
            };
            // A 32-bit dev_t, which `dev()` widens with its sign.
            (stat.vst_dev, stat.vst_ino) == (file.dev() as u32, file.ino())
        })
    }
}

/// A signal must end a print or stdio run within the stop's deadline
/// wherever the run, or its cancelled turn, is waiting on the session index
/// lock or the trust store's. Each of these waits could hold the first
/// signal unanswered for as long as the other process kept the lock, so that
/// only a second signal ended the run. The run must exit
/// 143 within the deadline, plus half of the production deadline for the
/// exit itself, and say so when the empty session it created stays
/// indexed, and only then.
fn stop_with_the_session_index_held(tag: &str, args: &[&str], held: IndexHeld) {
    // The binary's STOP_SETTLE: a cancelled command's settle, then a second
    // for the rest of the turn. A run whose lock stays held waits the
    // deadline out on a timer thread of its own, which a debug build gives a
    // second (OPENMAX_TEST_STOP_SETTLE_MS) instead. A run whose lock is freed
    // after the signal must open its session or cancel its turn, then end,
    // inside the deadline, so it keeps the binary's.
    let production = open_max_core::execution::CANCEL_SETTLE + std::time::Duration::from_secs(1);
    let freed = matches!(held, IndexHeld::FreedAfterTheSignal | IndexHeld::OpenFreedAfterTheSignal);
    let bound = if cfg!(debug_assertions) && !freed { std::time::Duration::from_secs(1) } else { production };
    let margin = production / 2;
    let (project, home) = fresh_dirs(tag);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    write_settings(&home, &format!("http://{}/v1", listener.local_addr().unwrap()));
    // An endpoint that takes one request and stops listening. Unless it
    // hangs up, the turn stays in that first model request, so nothing of
    // it is saved. After a saved turn, the request it takes is the second:
    // the first gets a finished answer.
    let (asked, request) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if held == IndexHeld::AfterASavedTurn {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let _ = read_request(&mut stream);
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{HELLO_SSE}",
                    HELLO_SSE.len()
                )
                .as_bytes(),
            );
        }
        let Ok((mut stream, _)) = listener.accept() else { return };
        let _ = read_request(&mut stream);
        let _ = asked.send(stream);
    });
    let sessions = home.join(".openmax").join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let lock_path = if held == IndexHeld::TrustBeforeAnApprovalMode {
        home.join(".openmax").join("trust.lock")
    } else {
        sessions.join("index.lock")
    };
    let mut held_lock = Some(
        std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&lock_path).unwrap(),
    );
    let take_lock = |lock: &Option<std::fs::File>| {
        lock.as_ref().unwrap().try_lock().expect("nothing else holds the lock yet")
    };
    if matches!(held, IndexHeld::FromLaunch | IndexHeld::OpenFreedAfterTheSignal) {
        take_lock(&held_lock);
    }
    let stdio = args.contains(&"--stdio");
    let mut command = cmd(&project, &home);
    command.arg("--trust-project").args(args);
    if !freed {
        command.env("OPENMAX_TEST_STOP_SETTLE_MS", bound.as_millis().to_string());
    }
    let mut child = command
        .stdin(if stdio { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open: a stdio client that has not quit, so only the signal ends it.
    let mut stdin = child.stdin.take();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (line_tx, lines) = std::sync::mpsc::channel::<String>();
    let stderr = {
        let stderr = child.stderr.take().unwrap();
        std::thread::spawn(move || {
            let mut all = String::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = line_tx.send(line.clone());
                all.push_str(&line);
                all.push('\n');
            }
            all
        })
    };
    let wait = std::time::Duration::from_secs(10);
    // The model's connection, held open while the turn waits on it.
    let mut endpoint = None;
    let fail = |child: &mut std::process::Child, what: &str| -> ! {
        let _ = child.kill();
        let _ = child.wait();
        // The run is gone, so its stderr ends: what the reader still holds
        // says why it fell short.
        let said: Vec<String> = std::iter::from_fn(|| lines.recv_timeout(wait).ok()).collect();
        panic!("{tag}: {what}\n{}", said.join("\n"));
    };
    // The run opens the lock file just before it waits on the lock, with its
    // signal handlers in place since before its session setup.
    let wait_on_the_lock = |child: &mut std::process::Child| {
        let deadline = std::time::Instant::now() + wait;
        while !holds_open(child.id() as libc::pid_t, &lock_path) {
            if std::time::Instant::now() >= deadline {
                fail(child, "the run never opened the lock to wait on it");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    match held {
        IndexHeld::FromLaunch | IndexHeld::OpenFreedAfterTheSignal => {
            if !std::iter::from_fn(|| lines.recv_timeout(wait).ok()).any(|l| l.contains("trusted project")) {
                fail(&mut child, "the run never reached its session setup");
            }
            wait_on_the_lock(&mut child);
        }
        IndexHeld::BeforeTheTurn
        | IndexHeld::FreedAfterTheSignal
        | IndexHeld::BeforeAReload
        | IndexHeld::TrustBeforeAnApprovalMode => {
            // A session that never says hello would hold the read below:
            // past the wait, the run is killed, which ends its stdout.
            let (said_hello, watch) = std::sync::mpsc::channel::<()>();
            let pid = child.id() as libc::pid_t;
            std::thread::spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watch.recv_timeout(wait) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            });
            let mut hello = String::new();
            let _ = stdout.read_line(&mut hello);
            let _ = said_hello.send(());
            if !hello.contains(r#""type":"hello""#) {
                fail(&mut child, &format!("no hello: {hello}"));
            }
            take_lock(&held_lock);
            let command = match held {
                IndexHeld::BeforeAReload => r#"{"cmd":"reload"}"#,
                IndexHeld::TrustBeforeAnApprovalMode => r#"{"cmd":"approval_mode","mode":"ask"}"#,
                _ => r#"{"cmd":"user","text":"wait"}"#,
            };
            writeln!(stdin.as_mut().unwrap(), "{command}").unwrap();
            // The session has read the command and started on it.
            wait_on_the_lock(&mut child);
        }
        IndexHeld::AfterASavedTurn => {
            let stdin = stdin.as_mut().unwrap();
            writeln!(stdin, r#"{{"cmd":"user","text":"one"}}"#).unwrap();
            // A first turn that never ends would hold the read below: past
            // the wait, the run is killed, which ends its stdout.
            let (turn_ended, watch) = std::sync::mpsc::channel::<()>();
            let pid = child.id() as libc::pid_t;
            std::thread::spawn(move || {
                if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = watch.recv_timeout(wait) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            });
            let mut line = String::new();
            loop {
                line.clear();
                if stdout.read_line(&mut line).unwrap_or(0) == 0 {
                    fail(&mut child, "the stream ended before the first turn's done");
                }
                if line.contains(r#""type":"done""#) {
                    break;
                }
            }
            let _ = turn_ended.send(());
            if !line.contains(r#""stop_reason":"stop""#) {
                fail(&mut child, &format!("the first turn did not finish: {line}"));
            }
            writeln!(stdin, r#"{{"cmd":"user","text":"wait"}}"#).unwrap();
            match request.recv_timeout(wait) {
                Ok(stream) => endpoint = Some(stream),
                Err(_) => fail(&mut child, "the second turn never asked the endpoint"),
            }
            take_lock(&held_lock);
        }
        IndexHeld::DuringTheTurn | IndexHeld::AfterTheModelHungUp => {
            if let Some(stdin) = stdin.as_mut() {
                writeln!(stdin, r#"{{"cmd":"user","text":"wait"}}"#).unwrap();
            }
            match request.recv_timeout(wait) {
                Ok(stream) if held == IndexHeld::DuringTheTurn => endpoint = Some(stream),
                Ok(hung_up) => drop(hung_up),
                Err(_) => fail(&mut child, "the turn never asked the endpoint"),
            }
            take_lock(&held_lock);
        }
    }
    let signalled = std::time::Instant::now();
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    if freed {
        std::thread::sleep(bound / 6);
        held_lock = None;
    }
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if signalled.elapsed() >= bound + margin {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let elapsed = signalled.elapsed();
    let _ = child.wait();
    drop((held_lock, endpoint));
    drop(stdin);
    let stderr = stderr.join().unwrap();
    let mut rest = String::new();
    let _ = stdout.read_to_string(&mut rest);
    let index = std::fs::read_to_string(sessions.join("index.json")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    eprintln!("{tag}: {elapsed:?} from SIGTERM to {status:?}");
    let status = status.unwrap_or_else(|| {
        panic!("{tag}: still running {elapsed:?} after SIGTERM, past the {bound:?} stop deadline: {stderr}")
    });
    assert_eq!(status.code(), Some(143), "{tag}: {status:?}\n{stderr}");
    match held {
        IndexHeld::FromLaunch => {}
        IndexHeld::OpenFreedAfterTheSignal => {
            assert!(!stderr.contains("stays indexed"), "{tag}: {stderr}");
            let listed: Vec<serde_json::Value> = serde_json::from_str(&index).unwrap_or_else(|e| panic!("{tag}: {e}: {index}"));
            assert!(listed.is_empty(), "{tag}: the session opened under the signal stayed indexed: {index}");
        }
        IndexHeld::AfterASavedTurn => {
            assert!(!stderr.contains("stays indexed"), "{tag}: a session with history was reported empty: {stderr}");
            let listed: Vec<serde_json::Value> = serde_json::from_str(&index).unwrap_or_else(|e| panic!("{tag}: {e}: {index}"));
            assert_eq!(listed.len(), 1, "{tag}: the session with history left the index: {index}");
        }
        IndexHeld::BeforeAReload => {
            assert!(rest.is_empty(), "{tag}: the stopped session wrote on after its hello: {rest}");
            assert!(stderr.contains("stays indexed"), "{tag}: the kept empty session went unreported: {stderr}");
        }
        IndexHeld::TrustBeforeAnApprovalMode => {
            assert!(rest.is_empty(), "{tag}: the stopped session wrote on after its hello: {rest}");
            assert!(!stderr.contains("stays indexed"), "{tag}: {stderr}");
            let listed: Vec<serde_json::Value> = serde_json::from_str(&index).unwrap_or_else(|e| panic!("{tag}: {e}: {index}"));
            assert!(listed.is_empty(), "{tag}: the empty session stayed indexed: {index}");
        }
        IndexHeld::FreedAfterTheSignal => {
            let done = last_event(rest.as_bytes());
            assert_eq!(
                (done["type"].as_str(), done["stop_reason"].as_str()),
                (Some("done"), Some("cancelled")),
                "{tag}: the turn that started under the signal was not stopped: {rest}\n{stderr}"
            );
        }
        _ => assert!(stderr.contains("stays indexed"), "{tag}: the kept empty session went unreported: {stderr}"),
    }
}

#[test]
fn a_signal_ends_a_fresh_stdio_session_on_time_while_the_session_index_is_held() {
    stop_with_the_session_index_held("index-held-stdio", &["--stdio"], IndexHeld::DuringTheTurn);
}

#[test]
fn a_signal_ends_a_fresh_print_run_on_time_while_the_session_index_is_held() {
    stop_with_the_session_index_held("index-held-print", &["--json", "-p", "wait"], IndexHeld::DuringTheTurn);
}

#[test]
fn a_signal_ends_a_fresh_stdio_session_on_time_after_the_model_hung_up_while_the_session_index_is_held() {
    stop_with_the_session_index_held("index-held-stdio-hung-up", &["--stdio"], IndexHeld::AfterTheModelHungUp);
}

#[test]
fn a_signal_ends_a_fresh_print_run_on_time_after_the_model_hung_up_while_the_session_index_is_held() {
    stop_with_the_session_index_held(
        "index-held-print-hung-up",
        &["--json", "-p", "wait"],
        IndexHeld::AfterTheModelHungUp,
    );
}

#[test]
fn a_signal_keeps_a_stdio_session_with_history_without_a_warning_while_the_session_index_is_held() {
    stop_with_the_session_index_held("index-held-stdio-saved", &["--stdio"], IndexHeld::AfterASavedTurn);
}

#[test]
fn a_signal_ends_a_stdio_session_waiting_on_the_session_index_to_open() {
    stop_with_the_session_index_held("index-held-stdio-open", &["--stdio"], IndexHeld::FromLaunch);
}

#[test]
fn a_signal_ends_a_print_run_waiting_on_the_session_index_to_open() {
    stop_with_the_session_index_held("index-held-print-open", &["--json", "-p", "wait"], IndexHeld::FromLaunch);
}

#[test]
fn a_stdio_session_that_opens_after_the_signal_is_removed_and_ends() {
    stop_with_the_session_index_held("index-freed-stdio-open", &["--stdio"], IndexHeld::OpenFreedAfterTheSignal);
}

#[test]
fn a_print_run_whose_session_opens_after_the_signal_removes_it_and_ends() {
    stop_with_the_session_index_held(
        "index-freed-print-open",
        &["--json", "-p", "wait"],
        IndexHeld::OpenFreedAfterTheSignal,
    );
}

#[test]
fn a_signal_ends_a_stdio_session_waiting_on_the_session_index_to_start_a_turn() {
    stop_with_the_session_index_held("index-held-stdio-turn", &["--stdio"], IndexHeld::BeforeTheTurn);
}

#[test]
fn a_turn_that_starts_after_the_signal_is_cancelled_and_ends_its_stream() {
    stop_with_the_session_index_held("index-freed-stdio-turn", &["--stdio"], IndexHeld::FreedAfterTheSignal);
}

#[test]
fn a_signal_ends_a_stdio_session_waiting_on_the_session_index_to_reload() {
    stop_with_the_session_index_held("index-held-stdio-reload", &["--stdio"], IndexHeld::BeforeAReload);
}

#[test]
fn a_signal_ends_a_stdio_session_waiting_on_the_trust_store_to_save_an_approval_mode() {
    stop_with_the_session_index_held(
        "trust-held-stdio-approval-mode",
        &["--stdio"],
        IndexHeld::TrustBeforeAnApprovalMode,
    );
}

/// A signal the run inherited as ignored stays ignored: `nohup` keeps a run
/// alive past its terminal's SIGHUP, and a shell starts a script's
/// background job with SIGINT ignored so Ctrl+C stops only the foreground.
/// A handler for it would cancel the turn the parent meant to keep.
#[test]
fn a_signal_the_run_inherited_as_ignored_stays_ignored() {
    let (project, home) = fresh_dirs("sighup-ignored");
    let pid_file = project.parent().unwrap().join("pids");
    let script = format!("echo $$ >> '{}'; sleep 1", pid_file.display());
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": script })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let mut child = sighup_in_child(&mut cmd(&project, &home), libc::SIG_IGN)
        .args(["--trust-project", "--json", "-p", "outlive the terminal"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::fs::read_to_string(&pid_file).unwrap_or_default().trim().is_empty() {
        if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("the tool never started: {}", String::from_utf8_lossy(&output.stderr));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) };
    let output = finish_with_deadline(child);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{:?}\n{stderr}", output.status);
    let done = last_event(&output.stdout);
    assert_eq!((done["type"].as_str(), done["stop_reason"].as_str()), (Some("done"), Some("stop")), "{done}");
}

/// A supervisor stops a TUI session with a signal. The session ends through
/// its normal exit path, which hands the terminal back, and then exits 128
/// plus the signal's number: a wrapper that read 0 took the stop for a
/// /quit. It returns through main, so the runtime's shutdown drops the
/// command still running, and the command's group guard kills the tool tree
/// it left behind, which `kill_on_drop` alone would leave running.
#[test]
fn a_signal_ends_the_tui_with_its_status_and_stops_the_tool_tree() {
    let (project, home) = fresh_dirs("sigterm-tui");
    let pid_file = project.parent().unwrap().join("pids");
    let script = format!(
        "echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841",
        p = pid_file.display()
    );
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": script })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let (pty, terminal) = pseudo_terminal();
    let size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize from a live descriptor.
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCSWINSZ, &size) };
    let mut child = cmd(&project, &home)
        .arg("--trust-project")
        .env("TERM", "xterm-256color")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal)
        .spawn()
        .unwrap();
    // A terminal nobody reads stops the writer, so the screen is drained on
    // a thread for as long as the session holds it.
    let screen = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.try_clone().unwrap();
    let drained = screen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            drained.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let shown = |bytes: &[u8]| screen.lock().unwrap().windows(bytes.len()).any(|w| w == bytes);
    let wait_for = |what: &str, done: &dyn Fn() -> bool, child: &mut std::process::Child| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{what}: {}", String::from_utf8_lossy(&screen.lock().unwrap()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    // The keyboard protocol query goes out behind the first frame. Answered
    // as a terminal without the protocol, input starts at once.
    wait_for("the TUI never asked about the keyboard", &|| shown(b"\x1b[?u"), &mut child);
    let mut keys = pty.try_clone().unwrap();
    keys.write_all(b"\x1b[?62cstart the tree\r").unwrap();
    let pids = || -> Vec<i32> {
        let recorded = std::fs::read_to_string(&pid_file).unwrap_or_default();
        recorded.lines().filter_map(|l| l.trim().parse().ok()).collect()
    };
    wait_for("the tool tree never started", &|| pids().len() == 2, &mut child);
    let pids = pids();
    let restored_before = shown(b"\x1b[?1049l");

    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let alive = |pid: &i32| unsafe { libc::kill(*pid, 0) == 0 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while pids.iter().any(alive) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let survivors: Vec<i32> = pids.iter().copied().filter(alive).collect();
    for pid in &survivors {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    let screen_text = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
    drop(pty);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    let status = status.expect("SIGTERM did not end the TUI");
    assert!(!restored_before, "the alternate screen was left before the signal");
    assert!(screen_text.contains("\x1b[?1049l"), "the terminal was not handed back: {screen_text:?}");
    assert_eq!(status.code(), Some(143), "{status:?}");
    assert!(survivors.is_empty(), "tool processes outlived the session: {survivors:?}");
    // Nothing was left running, so the session's end reports nothing.
    assert!(!screen_text.contains("still running"), "{screen_text:?}");
}

/// A process a tool call starts in a session of its own is out of the
/// harness's reach and outlives the TUI. The session ends by naming it, with
/// the TCP port it listens on and the command that stops it, and leaves it
/// running: the report signals nothing.
#[test]
fn the_tui_names_what_its_commands_left_running_when_it_ends() {
    let (project, home) = fresh_dirs("left-running-tui");
    let held = project.parent().unwrap().join("held");
    // perl leaves the call's session, then becomes this test binary holding a
    // listener (`a_listener_held_for_the_tui_test`): a program of its own,
    // whose environment macOS shows to its user, unlike its system programs'.
    let script = format!(
        "OPENMAX_TEST_HELD='{held}' perl -MPOSIX -e 'fork and exit; POSIX::setsid(); exec @ARGV' '{bin}' \
         --exact a_listener_held_for_the_tui_test --ignored </dev/null >/dev/null 2>&1",
        held = held.display(),
        bin = std::env::current_exe().unwrap().display(),
    );
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": script })), true),
        (sse_text("Launched"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let (pty, terminal) = pseudo_terminal();
    let size = libc::winsize { ws_row: 24, ws_col: 60, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize from a live descriptor.
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCSWINSZ, &size) };
    let mut child = cmd(&project, &home)
        .arg("--trust-project")
        .env("TERM", "xterm-256color")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal)
        .spawn()
        .unwrap();
    let screen = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.try_clone().unwrap();
    let drained = screen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            drained.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let shown = |bytes: &[u8]| screen.lock().unwrap().windows(bytes.len()).any(|w| w == bytes);
    // Text the screen shows, read without the control sequences between its
    // cells or the blanks a frame does not write: a row the terminal's own
    // scroll cleared gets only its nonblank cells.
    let shown_text = |text: &str| {
        let screen = screen.lock().unwrap();
        let mut visible = Vec::new();
        let mut bytes = screen.iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            if byte == 0x1b && bytes.next_if_eq(&b'[').is_some() {
                while bytes.next().is_some_and(|b| !(0x40..=0x7e).contains(&b)) {}
            } else if byte != b' ' {
                visible.push(byte);
            }
        }
        let text: Vec<u8> = text.bytes().filter(|&b| b != b' ').collect();
        visible.windows(text.len()).any(|w| w == text)
    };
    let holder = || -> Option<(i32, u16)> {
        let text = std::fs::read_to_string(&held).ok()?;
        let (pid, port) = text.trim().split_once(' ')?;
        Some((pid.parse().ok()?, port.parse().ok()?))
    };
    let wait_for = |what: &str, done: &dyn Fn() -> bool, child: &mut std::process::Child| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                if let Some((pid, _)) = holder() {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                panic!("{what}: {}", String::from_utf8_lossy(&screen.lock().unwrap()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    wait_for("the TUI never asked about the keyboard", &|| shown(b"\x1b[?u"), &mut child);
    let mut keys = pty.try_clone().unwrap();
    keys.write_all(b"\x1b[?62cstart a server\r").unwrap();
    wait_for("the listener never started", &|| holder().is_some(), &mut child);
    wait_for("the turn never ended", &|| shown(b"Launched"), &mut child);
    let (pid, port) = holder().unwrap();
    // `/status` lists it during the session, off the event loop.
    keys.write_all(b"/status\r").unwrap();
    let stop = format!("kill {pid}");
    wait_for("/status never listed what was left running", &|| shown_text(&stop), &mut child);

    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let output = finish_with_deadline(child);
    let alive = unsafe { libc::kill(pid, 0) == 0 };
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::thread::sleep(std::time::Duration::from_millis(200));
    let screen_text = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
    drop(pty);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert_eq!(output.status.code(), Some(143), "{screen_text}");
    assert!(alive, "the report stopped the process it names");
    let report = screen_text
        .split_once("openmax: still running, started by this run's commands:")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| panic!("no report of what was left running: {screen_text:?}"));
    let row = report.lines().nth(1).unwrap_or_default();
    assert!(row.starts_with(&format!("  pid {pid}  ")), "{report:?}");
    assert!(row.trim_end().ends_with(&format!(", listening on TCP {port}")), "{report:?}");
    let stop = report.lines().nth(2).unwrap_or_default();
    assert_eq!(stop.trim_end(), format!("openmax: to stop them: kill {pid}"), "{report:?}");
}

/// Not a test: the process `the_tui_names_what_its_commands_left_running_when_it_ends`
/// leaves running, a listener on a free port that writes its pid and port to
/// the file `OPENMAX_TEST_HELD` names and waits to be killed.
#[test]
#[ignore = "child process for the_tui_names_what_its_commands_left_running_when_it_ends"]
fn a_listener_held_for_the_tui_test() {
    let Some(file) = std::env::var_os("OPENMAX_TEST_HELD") else { return };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let partial = std::path::PathBuf::from(&file).with_extension("partial");
    std::fs::write(&partial, format!("{} {port}\n", std::process::id())).unwrap();
    std::fs::rename(&partial, &file).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}

/// Run the TUI at a 60-column pty, type `keys` once its input starts, wait
/// for each of `waits` to show, then /quit; what the shell shows once the
/// alternate screen is left, and the exit status.
fn tui_until_quit(project: &Path, home: &Path, keys: &[u8], waits: &[&[u8]]) -> (String, Option<i32>) {
    let (pty, terminal) = pseudo_terminal();
    let size = libc::winsize { ws_row: 24, ws_col: 60, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize from a live descriptor.
    unsafe { libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&terminal), libc::TIOCSWINSZ, &size) };
    let mut child = cmd(project, home)
        .arg("--trust-project")
        .env("TERM", "xterm-256color")
        .stdin(terminal.try_clone().unwrap())
        .stdout(terminal.try_clone().unwrap())
        .stderr(terminal)
        .spawn()
        .unwrap();
    let screen = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.try_clone().unwrap();
    let drained = screen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            drained.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let shown = |bytes: &[u8]| screen.lock().unwrap().windows(bytes.len()).any(|w| w == bytes);
    let wait_for = |what: &[u8], child: &mut std::process::Child| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !shown(what) {
            if std::time::Instant::now() >= deadline || child.try_wait().unwrap().is_some() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{} never showed: {}", String::from_utf8_lossy(what), String::from_utf8_lossy(&screen.lock().unwrap()));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    wait_for(b"\x1b[?u", &mut child);
    let mut input = pty.try_clone().unwrap();
    input.write_all(b"\x1b[?62c").unwrap();
    input.write_all(keys).unwrap();
    for what in waits {
        wait_for(what, &mut child);
    }
    input.write_all(b"/quit\r").unwrap();
    let status = finish_with_deadline(child).status.code();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let screen_text = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
    drop(pty);
    let after = screen_text.rsplit_once("\x1b[?1049l").map(|(_, rest)| rest.to_string());
    (after.unwrap_or_else(|| panic!("the alternate screen was never left: {screen_text:?}")), status)
}

/// The session runs on the alternate screen, so its conversation leaves with
/// it. Once it has saved a session, the shell keeps the last answer as plain
/// text, the count of files the edit and write tools changed, and, last, the
/// command that resumes it. A session that saved nothing leaves nothing.
#[test]
fn the_tui_leaves_its_last_answer_and_resume_command_on_the_shell() {
    let (project, home) = fresh_dirs("exit-summary-tui");
    let answer = "Wrote the notes.\n\n\u{1b}]0;title\u{7}Read them with `cat notes.md`.";
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("write_file", serde_json::json!({ "path": "notes.md", "content": "a\nb\nc\n" })), true),
        (sse_text(answer), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");

    // Nothing typed: no session was saved, and nothing is added on exit to
    // the line the trust grant prints.
    let (shell, status) = tui_until_quit(&project, &home, b"", &[]);
    assert_eq!(status, Some(0), "{shell:?}");
    let added: Vec<&str> = shell.lines().filter(|l| l.contains("openmax:") && !l.contains("openmax: trusted project")).collect();
    assert!(added.is_empty(), "{shell:?}");

    let (shell, status) = tui_until_quit(&project, &home, b"write the notes\r", &[b"notes.md`."]);
    let sessions = home.join(".openmax").join("sessions");
    let ids: Vec<String> = std::fs::read_dir(&sessions)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".messages.json").map(str::to_string))
        .collect();
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert_eq!(status, Some(0), "{shell:?}");
    assert_eq!(ids.len(), 1, "{ids:?}");
    let shell = shell.split_once("openmax: the last answer:").map_or("", |(_, rest)| rest);
    assert!(!shell.contains('\u{1b}') && !shell.contains('\u{7}'), "escapes reached the shell: {shell:?}");
    let lines: Vec<&str> = shell.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines,
        vec![
            "Wrote the notes.",
            // Inline code keeps its backticks, on the screen and here.
            "Read them with `cat notes.md`.",
            "openmax: the edit and write tools changed 1 file, +3 −0",
            &format!("openmax: resume this session: {} --session {}", openmax_bin(), ids[0]),
        ],
        "{shell:?}"
    );
}

/// A fresh install has no endpoint, model or window. One run must name all
/// three, because settings are read at launch: reported one at a time, each
/// field costs an edit and a restart. It names the commands that connect a
/// model first and the flags that set each key second, in a few lines.
#[test]
fn a_fresh_install_is_told_every_missing_setting_at_once() {
    let (project, home) = fresh_dirs("fresh-install");
    let out = cmd(&project, &home).args(["--trust-project", "-p", "hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    let refusal = stderr.split_once("openmax: no endpoint").map(|(_, rest)| rest).unwrap_or_else(|| panic!("{stderr}"));
    let first = refusal.lines().next().unwrap();
    assert!(first.contains(", model or context window configured: connect a provider with /login"), "{first}");
    assert!(first.contains("openmax --login") && first.contains("/model"), "{first}");
    for flag in ["--base-url", "--model", "--context-tokens", "--api-key"] {
        assert!(refusal.contains(flag) && !first.contains(flag), "{flag} is not the manual route after the commands: {stderr}");
    }
    assert!(refusal.lines().count() <= 4, "{stderr}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The whole first run is one command. On a fresh install, with no
/// settings.json and no trust.json, `--trust-project` with `--base-url`,
/// `--model`, `--api-key`, `--context-tokens` and `-p` records the project in
/// auto, writes the four keys to settings.json before the turn, and prints
/// the answer on stdout: nothing written by hand, nothing restarted. The next
/// plain run needs no flag, and the same command run again changes nothing
/// and says nothing about settings. The key is given as `$NAME` and written
/// as given, so settings.json names the variable and never holds the secret
/// the variable carries, which only the request does. The command with an
/// empty task is a usage error, refused before it grants trust or writes a
/// key.
///
/// The thesis target is under 30 seconds from a fresh install to a first
/// real answer. Nearly all of that is the download and the model's own
/// latency, so the harness's share, measured here as the wall time of the
/// one command against a local endpoint, is held under one second in a
/// release build (debug builds print it and hold a 20 second sanity bound).
/// The median gate over repeated runs is in tests/thesis.rs.
#[test]
fn a_fresh_install_answers_in_one_command() {
    let (project, home) = fresh_dirs("one-command");
    let (base_url, headers) = spawn_header_server();
    let one_command = [
        "--trust-project",
        "--base-url",
        base_url.as_str(),
        "--model",
        "stub-model",
        "--api-key",
        "$FIRST_RUN_KEY",
        "--context-tokens",
        "16384",
        "-p",
        "say hi",
    ];
    let secret = "first-run-secret";
    let mut empty_task = one_command;
    *empty_task.last_mut().unwrap() = "";
    let out = cmd(&project, &home).env("FIRST_RUN_KEY", secret).args(empty_task).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.starts_with("openmax: each --print requires a non-empty prompt"), "{stderr}");
    assert!(!home.join(".openmax").exists(), "a usage error wrote nothing: {stderr}");

    let started = std::time::Instant::now();
    let out = cmd(&project, &home).env("FIRST_RUN_KEY", secret).args(one_command).output().unwrap();
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("stub says hi"), "stdout: {stdout}\nstderr: {stderr}");
    let settings_path = home.join(".openmax/settings.json");
    let written = std::fs::read_to_string(&settings_path).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(settings["base_url"], base_url.as_str(), "{written}");
    assert_eq!(settings["model"], "stub-model", "{written}");
    assert_eq!(settings["api_key"], "$FIRST_RUN_KEY", "{written}");
    assert!(!written.contains(secret), "{written}");
    assert_eq!(settings["context_tokens"], 16384, "{written}");
    let sent = headers.lock().unwrap().concat();
    let authorization = sent.lines().find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.eq_ignore_ascii_case("authorization").then(|| value.trim())
    });
    assert_eq!(authorization, Some("Bearer first-run-secret"), "the key the variable carries reaches the server: {sent}");
    assert!(
        stderr.contains(&format!("openmax: wrote base_url, api_key, model, context_tokens to {}", settings_path.display())),
        "the run must say what it wrote: {stderr}"
    );
    assert_eq!(approval_mode(&home, &project), ApprovalMode::Auto, "{stderr}");
    if cfg!(debug_assertions) {
        eprintln!("one-command first run: {elapsed:?} (debug build; the release build holds it under 1 s)");
        assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
    } else {
        assert!(elapsed < std::time::Duration::from_secs(1), "the harness's share of a first answer: {elapsed:?}");
    }

    let out = cmd(&project, &home).args(["-p", "say hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "the configured install runs with no flag: {stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("stub says hi"), "{stderr}");

    let out = cmd(&project, &home).env("FIRST_RUN_KEY", secret).args(one_command).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("settings.json"), "flags equal to the file change nothing and say nothing: {stderr}");
    assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), written);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// On an install that already sets a key, the flag for it applies to this
/// run only: the turn goes to the flag's endpoint, the run says which keys
/// the command line overrode, and settings.json keeps its bytes, so a typo
/// in a one-off flag can never break the next plain run. A `--base-url`
/// other than the file's is another server, so a key the file leaves unset
/// is not written either: the next plain run would send it to the file's.
#[test]
fn flags_override_a_configured_install_for_this_run_only() {
    let (project, home) = fresh_dirs("override");
    let (base_url, _requests, _server) = spawn_stub_server();
    write_settings_with_mode(&home, "http://127.0.0.1:9/v1", "auto");
    let settings_path = home.join(".openmax/settings.json");
    let before = std::fs::read(&settings_path).unwrap();
    let out = cmd(&project, &home)
        .args(["--trust-project", "--base-url", &base_url, "--api-key", "sk-flag", "--context-tokens", "32768", "-p", "say hi"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("stub says hi"), "the turn must use the flag's endpoint: {stderr}");
    assert!(
        stderr.contains(&format!(
            "openmax: for this run only, the command line sets base_url, api_key, context_tokens; they were not written to {}, so save them there to keep them",
            settings_path.display()
        )),
        "{stderr}"
    );
    assert!(!stderr.contains("wrote"), "{stderr}");
    assert_eq!(std::fs::read(&settings_path).unwrap(), before, "a configured install is never rewritten by a flag");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// A stub endpoint answering like `spawn_stub_server` that records each
/// request's header block, for what a request carries besides its body.
fn spawn_header_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let length = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0u8; length];
            let _ = stream.read_exact(&mut body);
            log.lock().unwrap().push(head);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{HELLO_SSE}",
                HELLO_SSE.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), seen)
}

/// settings.json's api_key is the credential for the server its base_url
/// names. A one-off `--base-url` for another server is sent no settings
/// key: its requests carry no Authorization header, the run says why and
/// how to send one, and the file keeps its key. With `--api-key` the run
/// sends its own.
#[test]
fn a_base_url_flag_for_another_server_is_not_sent_the_files_key() {
    let (project, home) = fresh_dirs("withheld-key");
    let dir = home.join(".openmax");
    std::fs::create_dir_all(&dir).unwrap();
    let settings_path = dir.join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"base_url":"http://127.0.0.1:9/v1","api_key":"sk-file-secret","model":"stub-model","approval_mode":"auto","context_tokens":16384}"#,
    )
    .unwrap();
    let before = std::fs::read(&settings_path).unwrap();
    for (key, sent) in [(None, None), (Some("sk-flag"), Some("bearer sk-flag"))] {
        let (base_url, headers) = spawn_header_server();
        let mut args = vec!["--trust-project", "--base-url", base_url.as_str()];
        args.extend(key.map(|k| ["--api-key", k]).into_iter().flatten());
        let out = cmd(&project, &home).args(args).args(["-p", "say hi"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("stub says hi"), "{stderr}");
        let headers = headers.lock().unwrap().join("").to_ascii_lowercase();
        assert!(!headers.contains("sk-file-secret"), "the file's key reached another server: {headers}");
        let authorization = headers.lines().find_map(|l| l.strip_prefix("authorization: ")).map(str::trim);
        assert_eq!(authorization, sent, "{headers}");
        let withheld = format!(
            "openmax: this run sends no api_key: the one in {} is for the server its base_url names, and --base-url names another; pass --api-key to send one",
            settings_path.display()
        );
        assert_eq!(stderr.contains(&withheld), key.is_none(), "{stderr}");
        assert_eq!(std::fs::read(&settings_path).unwrap(), before, "the file keeps its key");
    }
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// Where settings.json selects a provider, its providers.json entry gives
/// the key and may size the model, so the flags for those say what the run
/// does with them. `--api-key` is the key for `base_url`, never sent to a
/// provider on another server, so it is refused naming the provider, before
/// the trust grant, with nothing written. `--context-tokens` is the window
/// for a model the entry does not size: it is written while settings.json
/// leaves it unset, and where the entry sizes the model the run says that
/// window wins.
#[test]
fn settings_flags_beside_a_selected_provider_say_what_the_run_uses() {
    let (project, home) = fresh_dirs("provider-flags");
    let (base_url, _requests, _server) = spawn_stub_server();
    let dir = home.join(".openmax");
    std::fs::create_dir_all(&dir).unwrap();
    let catalog = serde_json::json!({"providers": {"stub": {"base_url": base_url, "models": [{"id": "stub-model", "context_tokens": 16384}]}}});
    std::fs::write(dir.join("providers.json"), catalog.to_string()).unwrap();
    let settings_path = dir.join("settings.json");
    std::fs::write(&settings_path, r#"{"provider":"stub","model":"stub-model","approval_mode":"auto"}"#).unwrap();
    let before = std::fs::read(&settings_path).unwrap();

    let out = cmd(&project, &home).args(["--trust-project", "--api-key", "sk-literal", "-p", "say hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--api-key is the key for settings.json's base_url, but this run uses provider 'stub'"), "{stderr}");
    assert_eq!(std::fs::read(&settings_path).unwrap(), before, "a refused flag writes nothing");
    assert_eq!(open_max_core::trust::is_trusted(&dir, &project), Ok(false), "a refused flag grants no trust: {stderr}");

    let out = cmd(&project, &home).args(["--trust-project", "--context-tokens", "9000", "-p", "say hi"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("stub says hi"), "{stderr}");
    assert!(stderr.contains(&format!("openmax: wrote context_tokens to {}", settings_path.display())), "{stderr}");
    assert!(
        stderr.contains("openmax: --context-tokens 9000 is not this run's window: provider 'stub' gives model stub-model 16384 tokens in ~/.openmax/providers.json, which wins"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

#[test]
fn compaction_uses_the_selected_ceiling_within_the_model_window() {
    use serde_json::{Value, json};

    // Unset in settings and in the model entry, the ceiling is four fifths
    // of the window.
    let window_default = |window: usize| window * 4 / 5;
    // Cases with a model select it from the named catalog via --model.
    // The others use a flat endpoint.
    // A raised reply limit holds back at most an eighth of the window (4096
    // at least): 16,000 of 128,000, so the input budget is
    // 128,000 - (16,000 + 1,024), above four fifths of the window.
    for (window, max_tokens, model, global, trigger) in [
        (500_000, 4_096, None, None, window_default(500_000)),
        (1_000_000, 4_096, Some("stub-model"), None, window_default(1_000_000)),
        (128_000, 65_536, None, None, window_default(128_000)),
        (500_000, 4_096, Some("short-history"), None, 100_000),
        (500_000, 4_096, Some("long-history"), None, 200_000),
        (500_000, 4_096, Some("short-history"), Some(180_000), 180_000),
        (500_000, 4_096, Some("long-history"), Some(125_000), 125_000),
    ] {
        let case = format!("window {window}, model {model:?}, global {global:?}");
        let (project, home) = fresh_dirs("compaction-ceiling");
        let (base_url, requests, server) = spawn_scripted_server(vec![(sse_text("stub reply"), true); 7]);
        let data = home.join(".openmax");
        std::fs::create_dir_all(&data).unwrap();
        let settings_path = data.join("settings.json");
        let mut settings = json!({"base_url": base_url, "model": "stub-model", "max_tokens": max_tokens});
        if let Some(global) = global {
            settings["compaction_tokens"] = json!(global);
        } else if window == 1_000_000 {
            // Older settings saves wrote null for an unset ceiling.
            settings["compaction_tokens"] = Value::Null;
        }
        if model.is_some() {
            settings["provider"] = json!("stub");
            let catalog = json!({"providers": {"stub": {"base_url": base_url, "models": [
                {"id": "stub-model"},
                {"id": "short-history", "compaction_tokens": 100_000},
                {"id": "long-history", "compaction_tokens": 200_000}
            ]}}});
            std::fs::write(data.join("providers.json"), catalog.to_string()).unwrap();
        }
        std::fs::write(&settings_path, settings.to_string()).unwrap();

        let run = |args: &[&str]| -> Vec<Value> {
            let output = finish_with_deadline(cmd(&project, &home)
                .args(["--trust-project", "--json"]).args(args)
                .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
            assert!(output.status.success(), "{case}: {}", String::from_utf8_lossy(&output.stderr));
            let events: Vec<Value> = String::from_utf8(output.stdout).unwrap().lines()
                .map(|line| serde_json::from_str(line).unwrap()).collect();
            assert_eq!(events.last().unwrap()["stop_reason"], "stop", "{case}: {events:?}");
            events
        };
        let probe = |padding: usize, pruned: bool| -> usize {
            // Each probe starts from a fresh session. The first seed also
            // exercises a settings save, because the window was unset.
            let seed = run(&["--context-tokens", &window.to_string(), "-p", "begin"]);
            let id = seed[0]["session_id"].as_str().unwrap();
            let mut messages = transcript_on_disk(&home, id);
            let old = messages.iter_mut().find(|m| m["role"] == "assistant").unwrap();
            old["content"] = json!(format!("stub reply{}", "x".repeat(4 * padding)));
            // Put a couple of exchanges after the padded reply so it can be
            // pruned while the opening prompt and recent messages survive.
            for i in 0..2 {
                messages.push(json!({"role": "user", "content": format!("follow-up {i}")}));
                messages.push(json!({"role": "assistant", "content": "short reply"}));
            }
            let mut transcript = std::fs::File::create(data.join("sessions").join(format!("{id}.messages.json"))).unwrap();
            for message in messages {
                writeln!(transcript, "{message}").unwrap();
            }

            let model = model.unwrap_or("stub-model");
            let before = requests.lock().unwrap().len();
            let events = run(&["--continue", "--model", model, "-p", "continue"]);
            let archive = data.join("sessions").join(format!("{id}.archive.jsonl"));
            assert_eq!(archive.exists(), pruned, "{case}, padding {padding}");
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len() - before, 1 + usize::from(pruned), "{case}, padding {padding}");
            let sent: Value = serde_json::from_str(requests.last().unwrap()).unwrap();
            assert_eq!(sent["model"], model, "{case}");
            let budget = events.iter().find(|e| e["type"] == "budget").unwrap();
            assert_eq!(budget["context_tokens"], window, "{case}");
            let used = budget["used_tokens"].as_u64().unwrap() as usize;
            // The request asks for the room its prompt leaves, within the reserve and max_tokens.
            let reserve = max_tokens.min((window / 8).max(4_096));
            assert_eq!(sent["max_tokens"], (window - 1_024 - used).clamp(reserve, max_tokens), "{case}");
            used
        };

        // Measure the unpadded input through the CLI so the assertions stay
        // exact even as the system prompt or the frozen schemas change.
        let baseline = probe(0, false);
        assert_eq!(probe(trigger - baseline, false), trigger, "{case}");
        assert!(probe(trigger + 1 - baseline, true) < trigger, "{case}");
        let saved: Value = serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(saved["context_tokens"], window, "{case}");
        assert_eq!(saved.get("compaction_tokens"), global.map(|value| json!(value)).as_ref(), "{case}");
        assert_eq!(saved["model"], "stub-model", "{case}");
        assert_eq!(requests.lock().unwrap().len(), 7, "{case}");
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(project.parent().unwrap());
    }
}

/// Each request a window server read: its token count, and whether it was
/// refused.
type WindowLog = Arc<Mutex<Vec<(usize, bool)>>>;

/// A provider that counts a token per three request bytes (denser than the
/// harness's bytes/4 estimate, as on JSON or a small-vocabulary model) and
/// refuses, as a window does, every request whose count plus `max_tokens`
/// is over `window`. A prompt starting with `BULK` is answered with ~18 KB of
/// text, anything else with `ok`; answers report their prompt tokens. Each
/// request's count and whether it was refused is recorded.
fn spawn_window_server(window: Arc<std::sync::atomic::AtomicUsize>) -> (String, WindowLog) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: WindowLog = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let Some(body) = read_request(&mut stream) else { continue };
            let request: serde_json::Value = serde_json::from_str(&body).unwrap();
            let tokens = body.len() / 3;
            let reserve = request["max_tokens"].as_u64().or(request["max_completion_tokens"].as_u64()).unwrap_or(0);
            let limit = window.load(std::sync::atomic::Ordering::SeqCst);
            let refused = tokens + reserve as usize > limit;
            log.lock().unwrap().push((tokens, refused));
            let response = if refused {
                let error = serde_json::json!({"error": {
                    "message": format!("This model's maximum context length is {limit} tokens. However, you requested {} tokens.", tokens + reserve as usize),
                    "type": "invalid_request_error",
                }})
                .to_string();
                format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{error}",
                    error.len()
                )
            } else {
                let prompt = request["messages"].as_array().and_then(|m| m.last()).and_then(|m| m["content"].as_str()).unwrap_or("");
                let text = if prompt.starts_with("BULK") { "lorem ipsum ".repeat(1_500) } else { "ok".to_string() };
                let sse = sse(&[
                    serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
                    serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":tokens,"completion_tokens":1}}),
                ]);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{sse}",
                    sse.len()
                )
            };
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), seen)
}

/// Read stdio events through the turn's `done`, returning its stop reason
/// and every event line.
fn stdio_turn(reader: &mut impl BufRead) -> (String, Vec<serde_json::Value>) {
    let mut events = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0, "the session ended mid-turn: {events:?}");
        let event: serde_json::Value = serde_json::from_str(&line).unwrap();
        if event["type"] == "done" {
            return (event["stop_reason"].as_str().unwrap_or("").to_string(), events);
        }
        events.push(event);
    }
}

/// A session continued onto a smaller window starts on the plain bytes/4
/// estimate, which a dense tokenizer outruns: the first request is under the
/// budget by the estimate and over the window by the provider's count, so it
/// is refused. A refusal reports no usage, so nothing calibrated and every
/// later turn sent the same transcript and was refused the same way. The
/// refusal now proves a floor on the ratio. This provider counts about a
/// third more than the estimate, so the refused request is well under 1.5
/// times what the window leaves for it, and the next turn compacts and is
/// answered.
#[test]
fn a_refusal_for_length_lets_the_next_turn_compact_and_be_answered() {
    let (project, home) = fresh_dirs("length-refusal");
    let window = Arc::new(std::sync::atomic::AtomicUsize::new(200_000));
    let (base_url, requests) = spawn_window_server(window.clone());
    let settings = |context_tokens: usize| {
        let dir = home.join(".openmax");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            format!(r#"{{"base_url":"{base_url}","model":"stub-model","approval_mode":"auto","context_tokens":{context_tokens}}}"#),
        )
        .unwrap();
    };

    settings(200_000);
    for args in [vec!["--trust-project", "-p", "BULK one"], vec!["--trust-project", "--continue", "-p", "BULK two"]] {
        let out = cmd(&project, &home).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(requests.lock().unwrap().iter().all(|&(_, refused)| !refused));

    settings(16_384);
    window.store(16_384, std::sync::atomic::Ordering::SeqCst);
    let before = requests.lock().unwrap().len();
    let mut child = cmd(&project, &home)
        .args(["--trust-project", "--continue", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("\"hello\""), "{line}");
    line.clear();
    reader.read_line(&mut line).unwrap();
    assert!(line.contains("\"transcript\""), "{line}");

    writeln!(stdin, r#"{{"cmd":"user","text":"summarize both"}}"#).unwrap();
    let (first, events) = stdio_turn(&mut reader);
    assert_eq!(first, "error", "{events:?}");
    let budget = events.iter().find(|e| e["type"] == "budget").expect("a budget line");
    assert!(budget["used_tokens"].as_u64().unwrap() <= 16_384 - (4_096 + 1_024), "the estimate let it through: {budget}");
    assert!(
        events.iter().any(|e| e["type"] == "error" && e["message"].as_str().unwrap_or("").contains("maximum context length")),
        "{events:?}"
    );

    writeln!(stdin, r#"{{"cmd":"user","text":"try again"}}"#).unwrap();
    let (second, events) = stdio_turn(&mut reader);
    writeln!(stdin, r#"{{"cmd":"quit"}}"#).unwrap();
    drop(stdin);
    let out = finish_with_deadline(child);
    assert_eq!(second, "stop", "the next turn must fit: {events:?}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(events.iter().any(|e| e["type"] == "message_done" && e["text"] == "ok"), "{events:?}");

    let phase = requests.lock().unwrap()[before..].to_vec();
    assert!(phase[0].1, "the continued session's first request is refused: {phase:?}");
    let answered = phase.last().unwrap();
    assert!(!answered.1 && answered.0 + 4_096 <= 16_384, "{phase:?}");
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// One edit_file call carries several replacements through the whole loop:
/// the file changes once, the model's next request holds the edit's summary
/// line and none of the file, and a list with one bad replacement, or one a
/// deny rule covers, writes nothing.
#[test]
fn one_edit_call_carries_several_replacements_end_to_end() {
    let (project, home) = fresh_dirs("multi-edit");
    let original = "[server]\nport = 80\nhost = \"a\"\n\n[client]\nretries = 1\n";
    std::fs::write(project.join("app.toml"), original).unwrap();
    std::fs::write(project.join("locked.toml"), original).unwrap();
    std::fs::create_dir_all(project.join(".openmax")).unwrap();
    std::fs::write(
        project.join(".openmax/permissions.toml"),
        "[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = \"^locked\\\\.toml$\"\n",
    )
    .unwrap();
    let edits = serde_json::json!([
        {"old_string": "port = 80", "new_string": "port = 8080"},
        {"old_string": "retries = 1", "new_string": "retries = 3\ntimeout = 5"},
    ]);
    let bad = serde_json::json!([
        {"old_string": "port = 8080", "new_string": "port = 9"},
        {"old_string": "missing", "new_string": "x"},
    ]);
    let script = vec![
        (sse_tool_call("edit_file", serde_json::json!({"path": "app.toml", "edits": edits})), true),
        (sse_tool_call("edit_file", serde_json::json!({"path": "app.toml", "edits": bad})), true),
        (sse_tool_call("edit_file", serde_json::json!({"path": "locked.toml", "edits": edits})), true),
        (sse_text("done"), true),
    ];
    let (base_url, requests, _server) = spawn_scripted_server(script);
    write_settings_with_mode(&home, &base_url, "auto");
    let child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "tune the config"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish_with_deadline(child);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");

    let edited = "[server]\nport = 8080\nhost = \"a\"\n\n[client]\nretries = 3\ntimeout = 5\n";
    assert_eq!(std::fs::read_to_string(project.join("app.toml")).unwrap(), edited);
    assert_eq!(std::fs::read_to_string(project.join("locked.toml")).unwrap(), original);
    let ends: Vec<(bool, String)> = stdout
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).expect("every stdout line is JSON"))
        .filter(|l| l["type"] == "tool_end")
        .map(|l| (l["ok"] == true, l["output"].as_str().unwrap_or_default().to_string()))
        .collect();
    assert_eq!(ends.len(), 3, "{stdout}");
    assert!(
        ends[0].0
            && ends[0].1.starts_with("edited app.toml (+3 −2) [rev:")
            && ends[0].1.ends_with("] L2, L6-7"),
        "{:?}",
        ends[0]
    );
    assert!(!ends[1].0 && ends[1].1.starts_with("edit 2 of 2: old_string not found"), "{:?}", ends[1]);
    assert!(!ends[2].0 && ends[2].1.contains("permission rule denied"), "the deny rule covers every replacement of the call: {:?}", ends[2]);

    // The tool result the model reads next counts the edit and resends none of the file.
    let second: serde_json::Value = serde_json::from_str(&requests.lock().unwrap()[1]).unwrap();
    let result = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .and_then(|m| m["content"].as_str())
        .unwrap_or_default()
        .to_string();
    assert!(result.starts_with("edited app.toml (+3 −2)"), "{result}");
    for line in ["port = 8080", "retries = 3", "timeout = 5"] {
        assert!(!result.contains(line), "the result resends none of the file, {line:?} included: {result}");
    }
}

/// A tool's `pkill -f` on a word of the task does not stop the run: the
/// prompt is not in the run's command line. Two Terminal-Bench trials ended at
/// exit 143 when the agent ran `pkill -f pystan_analysis` on a task that named
/// `/app/pystan_analysis.py`. The pattern is split in the command, so the
/// shell that runs it does not match it either.
#[cfg(target_os = "linux")]
#[test]
fn a_pkill_on_a_word_of_the_prompt_does_not_stop_the_run() {
    let (project, home) = fresh_dirs("pkill-prompt");
    let command = "pkill -f 'om-prompt''-word-7c1'; echo survived";
    let (base_url, requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": command })), true),
        (sse_text("done"), true),
    ]);
    write_settings(&home, &base_url);
    open_max_core::trust::grant_trust(&home.join(".openmax"), &project, ApprovalMode::Auto).unwrap();

    let out = cmd(&project, &home).args(["-p", "stop the om-prompt-word-7c1 job"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "the run went on to its next request: {requests:#?}");
    let sent: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
    assert!(sent.to_string().contains("om-prompt-word-7c1"), "the prompt still reaches the model: {sent}");
    assert!(requests[1].contains("survived"), "the command finished: {}", requests[1]);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
}

/// The tool_end outputs of a `--json` run, in order.
fn tool_end_outputs(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|l| l["type"] == "tool_end")
        .map(|l| l["output"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// Each tool result on the wire carries how long the call took, and nothing
/// of it reaches the model: the request after the call is the one a run
/// without the field would send.
#[test]
fn a_tool_end_carries_its_duration_and_no_request_sees_it() {
    let (project, home) = fresh_dirs("tool-duration");
    let (base_url, requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": "sleep 1.2; echo slept" })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "run the step"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish_with_deadline(child);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let ends: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|l| l["type"] == "tool_end")
        .collect();
    assert_eq!(ends.len(), 1, "{ends:?}");
    let ms = ends[0]["duration_ms"].as_u64().expect("a started call's end carries its duration");
    assert!((1_000..60_000).contains(&ms), "the call slept 1.2 s: {ms} ms");
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:#?}");
    assert!(requests[1].contains("slept"), "the result reached the model: {}", requests[1]);
    assert!(requests.iter().all(|r| !r.contains("duration_ms")), "no request carries the duration: {requests:#?}");
}

/// A bash call that names its wait `timeout` gets that wait, as one naming
/// it `timeout_secs` does. Models often write `timeout`, and the tool dropped
/// it: a 600 second build ran under the 120 second default and was stopped.
/// A one second wait on a five second command shows the key is read: with
/// the key dropped the command ran to its end.
#[test]
fn a_wait_named_timeout_is_the_calls_wait() {
    let (project, home) = fresh_dirs("timeout-alias");
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": "sleep 5; echo finished", "timeout": 1 })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "run the slow step"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish_with_deadline(child);
    let _ = std::fs::remove_dir_all(project.parent().unwrap());
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let ends = tool_end_outputs(&out.stdout);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert!(ends[0].starts_with("command timed out after 1s;"), "the call ran under its own wait: {ends:?}");
    assert!(!ends[0].contains("finished"), "{ends:?}");
}

/// Whether `pid` runs: it exists and has not exited. An orphan that exited
/// can stay listed until an init that reaps it does, so a signal probe alone
/// would count it.
#[cfg(target_os = "linux")]
fn runs(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.trim_start().to_string()))
        .is_some_and(|rest| !rest.starts_with('Z'))
}

/// Kills the recorded pids when dropped, so a failing test leaves none of
/// its long sleeps running.
#[cfg(target_os = "linux")]
struct KillOnDrop(Vec<PathBuf>);

#[cfg(target_os = "linux")]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for file in &self.0 {
            if let Ok(pid) = std::fs::read_to_string(file).unwrap_or_default().trim().parse::<i32>() {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// A job started with `cd dir && setsid job &` leaves the call's process
/// group and keeps running. The subshell that ran the list stays in the
/// group, waiting on the job, and the call stops it. The result names the
/// subshell as stopped and the job as still running: it said the background
/// processes were terminated, of a job that was still up, and models started
/// it again. Beside it, a plain `&` job is named among the stopped, and a
/// plain `&` job alone still gets the note that explains the group rule.
#[cfg(target_os = "linux")]
#[test]
fn a_job_detached_with_setsid_is_reported_as_still_running() {
    let (project, home) = fresh_dirs("setsid-note");
    let base = project.parent().unwrap().to_path_buf();
    let detached = |name: &str| {
        format!(
            "cd '{dir}' && setsid sh -c 'echo $$ > {name}; exec sleep 6852' >/dev/null 2>&1 &",
            dir = base.display()
        )
    };
    let plain = |name: &str| format!("sleep 6853 & echo $! > '{}'", base.join(name).display());
    let names = ["alone", "beside", "plain", "only"];
    let guard = KillOnDrop(names.iter().map(|n| base.join(n)).collect());
    let (base_url, _requests, _server) = spawn_scripted_server(vec![
        (sse_tool_call("bash", serde_json::json!({ "command": detached("alone") })), true),
        (sse_tool_call("bash", serde_json::json!({ "command": format!("{} {}", detached("beside"), plain("plain")) })), true),
        (sse_tool_call("bash", serde_json::json!({ "command": plain("only") })), true),
        (sse_text("done"), true),
    ]);
    write_settings_with_mode(&home, &base_url, "auto");
    let child = cmd(&project, &home)
        .args(["--trust-project", "--json", "-p", "start the server"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish_with_deadline(child);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    // A detached shell writes its pid on its own schedule, which can be
    // after the run has ended.
    let pid = |name: &str| -> i32 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Ok(pid) = std::fs::read_to_string(base.join(name)).unwrap_or_default().trim().parse() {
                return pid;
            }
            assert!(std::time::Instant::now() < deadline, "{name} never recorded its pid");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    let [alone, beside, plain, only] = names.map(pid);
    assert_eq!([alone, beside, plain, only].map(runs), [true, true, false, false], "the detached jobs run, the plain ones were stopped");
    let ends = tool_end_outputs(&out.stdout);
    assert_eq!(ends.len(), 3, "{ends:?}");
    // The first two results name what was stopped, then what still runs.
    for (end, running, stopped) in [(&ends[0], alone, None), (&ends[1], beside, Some(plain))] {
        let (was_stopped, still_running) = end.split_once("still running: ").unwrap_or_else(|| panic!("{end}"));
        assert!(!end.contains("terminated"), "a running job was reported as terminated: {end}");
        assert!(still_running.contains(&format!("({running})")), "the running job is named as running: {end}");
        assert!(was_stopped.contains("were stopped: "), "{end}");
        if let Some(stopped) = stopped {
            assert!(was_stopped.contains(&format!("sleep ({stopped})")), "the stopped plain job is named: {end}");
        }
    }
    assert!(ends[2].contains("were terminated when it returned"), "a plain job alone keeps its note: {ends:?}");
    drop(guard);
    let _ = std::fs::remove_dir_all(&base);
}

/// A binary no installer put in place (this test's own build) cannot update
/// itself: `--update` says so and how to install, exits 1, and makes no
/// request first, so a source build never reaches the network for it.
#[test]
fn update_refuses_a_build_no_installer_made() {
    let (project, home) = fresh_dirs("update");
    let output = cmd(&project, &home)
        .arg("--update")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("HTTP_PROXY", "http://127.0.0.1:9")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("cannot update itself"), "{stderr}");
    assert!(stderr.contains("docs/install.md"), "{stderr}");
    assert!(!stderr.contains("could not check"), "no check was attempted: {stderr}");
    assert!(!home.join(".openmax/update-check.json").exists());
    let refused = cmd(&project, &home).args(["--update", "--check"]).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
}
