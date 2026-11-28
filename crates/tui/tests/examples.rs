//! The drop-in examples end to end: the files of `examples/done-gate`,
//! `examples/mcp-tool` and `examples/plan-template`, read from their
//! directories and copied into throwaway projects as each README says, driven
//! through the built binary against a scripted model endpoint on loopback. No
//! model account, no network and nothing installed besides the binary and a
//! POSIX shell.
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

fn openmax() -> &'static str {
    env!("CARGO_BIN_EXE_openmax")
}

/// A file of one example, read from the repository's `examples` directory.
fn example(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples").join(path)
}

fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A fresh directory under the system's temporary one, named for the test.
fn scratch(tag: &str) -> PathBuf {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("openmax-example-{tag}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A private HOME and a project directory beside it.
struct Project {
    home: PathBuf,
    repo: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Project {
        let root = scratch(tag);
        let (home, repo) = (root.join("home"), root.join("repo"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        Project { home, repo }
    }

    /// Trust the project in `mode`, as a person answering the trust prompt.
    fn trust(&self, mode: &str) {
        self.run_as_human(&["--trust-project", "--permissions", mode], 0);
    }

    fn settings(&self, base_url: &str) {
        std::fs::create_dir_all(self.home.join(".openmax")).unwrap();
        let settings = json!({"base_url": base_url, "model": "fixture", "context_tokens": 32768, "max_tokens": 8192});
        std::fs::write(self.home.join(".openmax/settings.json"), settings.to_string()).unwrap();
    }

    fn command(&self, program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.repo)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }

    fn run(&self, args: &[&str], code: i32) -> Output {
        finish(self.command(openmax(), args), "", code)
    }

    fn run_as_human(&self, args: &[&str], code: i32) -> Output {
        let mut command = self.command(openmax(), args);
        command.env("OPENMAX_HUMAN_ATTEST", "1");
        finish(command, "", code)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.home.parent().unwrap());
    }
}

/// Run `command` with `stdin`, within two minutes, and expect exit `code`.
fn finish(mut command: Command, stdin: &str, code: i32) -> Output {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let pid = child.id() as libc::pid_t;
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin.as_bytes()).unwrap();
    drop(input);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    let Ok(output) = rx.recv_timeout(Duration::from_secs(120)) else {
        // SAFETY: the waiting thread has not reaped the child, so the pid is still its own.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("{command:?} was still running after 120 seconds");
    };
    let output = output.unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// What the scripted model replies: a text, or one call of a tool.
enum Reply {
    Text(&'static str),
    Tool(&'static str, Value),
}

/// A chat completions endpoint on loopback that answers each request with
/// the next scripted reply and repeats the last one, and the request bodies
/// it has served, in order.
struct Endpoint {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Endpoint {
    fn start(replies: Vec<Reply>) -> Endpoint {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (record, replies) = (requests.clone(), Arc::new(replies));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (record, replies) = (record.clone(), replies.clone());
                std::thread::spawn(move || serve(stream, &record, &replies));
            }
        });
        Endpoint { base_url, requests }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

/// Answer the requests of one keep-alive connection until the client closes it.
fn serve(mut stream: TcpStream, record: &Mutex<Vec<Value>>, replies: &[Reply]) {
    while let Some((path, body)) = read_request(&mut stream) {
        if path != "/v1/chat/completions" {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }
        let served = {
            let mut record = record.lock().unwrap();
            record.push(serde_json::from_slice(&body).unwrap_or(Value::Null));
            record.len()
        };
        let (delta, finish) = match &replies[served.min(replies.len()) - 1] {
            Reply::Text(text) => (json!({"content": text}), "stop"),
            Reply::Tool(name, args) => {
                let call = json!({"index": 0, "id": format!("call_{served}"), "type": "function",
                    "function": {"name": name, "arguments": args.to_string()}});
                (json!({"tool_calls": [call]}), "tool_calls")
            }
        };
        let usage = json!({"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110});
        let chunks = [
            json!({"choices": [{"delta": delta, "finish_reason": null}]}),
            json!({"choices": [{"delta": {}, "finish_reason": finish}], "usage": usage}),
        ];
        let sse: String = chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect::<String>() + "data: [DONE]\n\n";
        let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n", sse.len());
        if stream.write_all(format!("{head}{sse}").as_bytes()).is_err() {
            return;
        }
    }
}

/// One HTTP request from `stream`: its path and body, or None once the
/// client closed the connection.
fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head);
    let path = head.split_whitespace().nth(1).unwrap_or_default().to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some((path, body))
}

/// The events a `-p --json` run printed, one JSON object per line.
fn events(output: &Output) -> Vec<Value> {
    stdout(output).lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|event| event["type"] == kind).collect()
}

/// The stop reason of the run's one `done` event.
fn stop_reason(events: &[Value]) -> String {
    let done = of(events, "done");
    assert_eq!(done.len(), 1, "{events:#?}");
    done[0]["stop_reason"].as_str().unwrap().to_string()
}

mod done_gate {
    use super::*;

    const CHECK: &str = "sh test.sh";
    const TEST: &str = "test \"$(sh greet.sh)\" = hello || { echo \"expected hello, got $(sh greet.sh)\"; exit 1; }\n";

    fn fix() -> Reply {
        Reply::Tool("write_file", json!({"path": "greet.sh", "content": "echo hello\n"}))
    }

    /// A repository whose test fails, with the two hook files copied in as
    /// the README says and the check set to the repository's own test.
    fn project(tag: &str, endpoint: &Endpoint, mode: &str) -> Project {
        let project = Project::new(tag);
        project.settings(&endpoint.base_url);
        let hooks = project.repo.join(".openmax/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::copy(example("done-gate/done-gate.sh"), hooks.join("done-gate.sh")).unwrap();
        let manifest = read(example("done-gate/done-gate.toml"));
        let line = r#"args = [".openmax/hooks/done-gate.sh", "cargo test"]"#;
        assert_eq!(manifest.matches(line).count(), 1, "{manifest}");
        let ours = line.replace("\"cargo test\"", &format!("\"{CHECK}\""));
        std::fs::write(hooks.join("done-gate.toml"), manifest.replace(line, &ours)).unwrap();
        std::fs::write(project.repo.join("greet.sh"), "echo hullo\n").unwrap();
        std::fs::write(project.repo.join("test.sh"), TEST).unwrap();
        project.trust(mode);
        project
    }

    fn turn(project: &Project, code: i32) -> (Vec<Value>, String) {
        let events = events(&project.run(&["-p", "--json", "Make greet.sh print hello."], code));
        let stop = stop_reason(&events);
        (events, stop)
    }

    #[test]
    fn a_refused_done_goes_back_to_the_model_and_a_passing_check_verifies_the_end() {
        let endpoint = Endpoint::start(vec![Reply::Text("Done."), fix(), Reply::Text("Fixed.")]);
        let project = project("gate-auto", &endpoint, "auto");
        let (events, stop) = turn(&project, 0);
        let requests = endpoint.requests();
        assert!(stop == "stop" && requests.len() == 3, "{stop} {events:#?}");
        let refusals = of(&events, "turn_refused");
        assert_eq!(refusals.len(), 1, "{events:#?}");
        assert_eq!(refusals[0]["hook"], "done-gate");
        let reason = refusals[0]["reason"].as_str().unwrap();
        assert!(reason.starts_with("Not done: `sh test.sh` exits 1."), "{reason}");
        assert!(reason.contains("expected hello, got hullo"), "{reason}");
        let sent = requests[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(sent["role"], "user", "{sent}");
        assert!(sent["content"].as_str().unwrap().contains("expected hello, got hullo"), "{sent}");
        let verified = of(&events, "turn_verified");
        assert_eq!(verified.len(), 1, "{events:#?}");
        assert_eq!(verified[0]["hooks"], json!(["done-gate"]));
        assert_eq!(read(project.repo.join("greet.sh")), "echo hello\n");
    }

    #[test]
    fn a_check_that_keeps_failing_ends_the_turn_unverified_after_max_refusals() {
        let endpoint = Endpoint::start(vec![Reply::Text("Done.")]);
        let project = project("gate-stuck", &endpoint, "auto");
        let (events, stop) = turn(&project, 4);
        // max_refusals = 3: three refusals reach the model, the fourth Done ends the turn.
        assert_eq!(stop, "unverified", "{events:#?}");
        assert_eq!(of(&events, "turn_refused").len(), 3, "{events:#?}");
        assert_eq!(endpoint.requests().len(), 4);
        assert!(of(&events, "turn_verified").is_empty(), "{events:#?}");
    }

    #[test]
    fn outside_auto_the_gate_runs_once_a_person_approves_it() {
        let endpoint = Endpoint::start(vec![Reply::Text("Done.")]);
        let project = project("gate-ask", &endpoint, "ask");
        // Unapproved, the hook is inert: the end stands and nothing checked it.
        let (events, stop) = turn(&project, 0);
        assert_eq!(stop, "stop", "{events:#?}");
        assert!(of(&events, "turn_refused").is_empty() && of(&events, "turn_verified").is_empty(), "{events:#?}");
        let approved = stdout(&project.run_as_human(&["--approve", ".openmax/hooks/done-gate.toml"], 0));
        assert!(approved.contains("done-gate.sh"), "{approved}");
        let (events, stop) = turn(&project, 4);
        assert_eq!(stop, "unverified", "{events:#?}");
        assert_eq!(of(&events, "turn_refused").len(), 3, "{events:#?}");
        // A person fixes the code, and the same approved gate lets the next Done stand.
        std::fs::write(project.repo.join("greet.sh"), "echo hello\n").unwrap();
        let (events, stop) = turn(&project, 0);
        assert_eq!(stop, "stop", "{events:#?}");
        assert_eq!(of(&events, "turn_verified").first().map(|e| &e["hooks"]), Some(&json!(["done-gate"])));
        // Swapping the check for one that always passes revokes the approval, and the gate fails closed.
        let manifest = project.repo.join(".openmax/hooks/done-gate.toml");
        std::fs::write(&manifest, read(&manifest).replace(&format!("\"{CHECK}\""), "\"true\"")).unwrap();
        let (events, stop) = turn(&project, 4);
        assert_eq!(stop, "unverified", "{events:#?}");
        assert!(of(&events, "turn_verified").is_empty(), "{events:#?}");
        let failed = of(&events, "hook_failed");
        let detail = failed.first().and_then(|e| e["detail"].as_str()).unwrap_or_default();
        assert!(detail.contains("changed since it was approved"), "{events:#?}");
    }
}

mod mcp_tool {
    use super::*;

    const NOTE: &str = "Deploys are frozen on Fridays.\n";

    /// The README's "Try it" commands, with `~/open-max` standing for this
    /// repository.
    fn try_it() -> String {
        let readme = read(example("mcp-tool/README.md"));
        let section = &readme[readme.find("## Try it").expect("a Try it section")..];
        let block = &section[section.find("```sh\n").expect("a sh block") + "```sh\n".len()..];
        let block = &block[..block.find("```").expect("the block's end")];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let quoted = format!("'{}'", root.to_string_lossy().replace('\'', r"'\''"));
        block.replace("~/open-max", &quoted)
    }

    /// A project where the README's commands ran, with nothing on PATH but
    /// the binary and the system's own directories, so they need no
    /// interpreter beyond a POSIX shell. Returns their output.
    fn project(tag: &str) -> (Project, String) {
        let project = Project::new(tag);
        let bin = project.home.parent().unwrap().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(openmax(), bin.join("openmax")).unwrap();
        let mut sh = project.command("sh", &["-e"]);
        sh.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        let shown = stdout(&finish(sh, &try_it(), 0));
        (project, shown)
    }

    fn bridge(project: &Project, call: Value, code: i32) -> Output {
        let command = project.command(openmax(), &["--mcp-call", "--", "sh", "scripts/notes_server.sh", "notes"]);
        finish(command, &call.to_string(), code)
    }

    #[test]
    fn the_readme_commands_generate_the_committed_skill_and_call_the_server() {
        let (project, shown) = project("mcp-readme");
        for (copied, from) in [("scripts/notes_server.sh", "notes_server.sh"), (".openmax/tools/notes.toml", "notes.toml")] {
            assert_eq!(read(project.repo.join(copied)), read(example(&format!("mcp-tool/{from}"))));
        }
        let generated = read(project.repo.join(".agents/skills/notes/SKILL.md"));
        assert_eq!(generated, read(example("mcp-tool/SKILL.md")));
        assert!(generated.contains("- read_note(name: string): Read one note"), "{generated}");
        // The bridge's call printed the note, and `openmax --check` listed the tool and the skill.
        assert!(shown.starts_with(NOTE), "{shown}");
        assert!(shown.contains(".openmax/tools/notes.toml  tool 'notes' loads"), "{shown}");
        assert!(shown.contains("1 skill"), "{shown}");
    }

    #[test]
    fn the_bridge_calls_one_tool_and_reports_a_tool_error() {
        let (project, _) = project("mcp-bridge");
        let note = bridge(&project, json!({"tool": "read_note", "arguments": {"name": "deploy"}}), 0);
        assert_eq!(stdout(&note), NOTE);
        let listed = bridge(&project, json!({"tool": "list_notes", "arguments": {}}), 0);
        assert_eq!(stdout(&listed).trim(), "deploy");
        for name in ["missing", "../notes/deploy"] {
            let failed = bridge(&project, json!({"tool": "read_note", "arguments": {"name": name}}), 1);
            let stderr = String::from_utf8_lossy(&failed.stderr);
            assert!(stderr.contains(&format!("no note named '{name}'")), "{stderr}");
        }
        // Every ASCII byte, NUL and the other control bytes among them, and a
        // multibyte character come back unchanged.
        let mut bytes: Vec<u8> = (0..128).collect();
        bytes.extend("é 100%\n".as_bytes());
        std::fs::write(project.repo.join("notes/bytes.md"), &bytes).unwrap();
        let note = bridge(&project, json!({"tool": "read_note", "arguments": {"name": "bytes"}}), 0);
        assert_eq!(note.stdout, bytes);
    }

    #[test]
    fn approving_the_proxy_tool_covers_the_server_script_it_runs() {
        let (project, _) = project("mcp-approve");
        project.trust("ask");
        let approved = stdout(&project.run_as_human(&["--approve", ".openmax/tools/notes.toml"], 0));
        assert!(approved.contains("approved .openmax/tools/notes.toml"), "{approved}");
        assert!(approved.contains("scripts/notes_server.sh"), "{approved}");
    }

    #[test]
    fn a_session_pays_for_one_proxy_schema_and_reads_the_server_tools_from_the_skill() {
        let (project, _) = project("mcp-session");
        project.trust("auto");
        let endpoint = Endpoint::start(vec![
            Reply::Tool("read_file", json!({"path": ".agents/skills/notes/SKILL.md"})),
            Reply::Tool("notes", json!({"tool": "read_note", "arguments": {"name": "deploy"}})),
            Reply::Text("Deploys are frozen on Fridays."),
        ]);
        let url = endpoint.base_url.clone();
        let args = ["--base-url", &url, "--model", "fixture", "--context-tokens", "32768", "-p", "--json"];
        project.run(&[&args[..], &["When are deploys frozen?"]].concat(), 0);
        let requests = endpoint.requests();
        assert_eq!(requests.len(), 3, "{requests:#?}");
        let tools = requests[0]["tools"].as_array().unwrap();
        let proxy: Vec<_> = tools.iter().filter(|tool| tool["function"]["name"] == "notes").collect();
        assert_eq!(proxy.len(), 1, "{tools:#?}");
        let properties = proxy[0]["function"]["parameters"]["properties"].as_object().unwrap();
        assert_eq!(properties.keys().collect::<Vec<_>>(), ["arguments", "tool"]);
        // The server's own tools are in no request's tools array or system prompt: only in the skill's body.
        let system = requests[0]["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Tools of the notes MCP server"), "{system}");
        for request in &requests {
            assert!(!request["tools"].to_string().contains("read_note"));
            assert!(!request["messages"][0]["content"].as_str().unwrap().contains("read_note"));
        }
        let skill = requests[1]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(skill["role"], "tool", "{skill}");
        assert!(skill["content"].as_str().unwrap().contains("read_note(name: string)"), "{skill}");
        let note = requests[2]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(note["role"], "tool", "{note}");
        assert!(note["content"].as_str().unwrap().contains(NOTE.trim()), "{note}");
    }
}

mod plan_template {
    use super::*;

    const TASK: &str = "add a --verbose flag to the CLI";
    const PLAN: &str = "# Plan\n\nGoal: a --verbose flag.\n";

    fn write() -> Reply {
        Reply::Tool("write_file", json!({"path": "PLAN.md", "content": PLAN}))
    }

    /// A repository with the template copied where the README puts it.
    fn project(tag: &str, mode: &str) -> Project {
        let project = Project::new(tag);
        let prompts = project.repo.join(".agents/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::copy(example("plan-template/plan.md"), prompts.join("plan.md")).unwrap();
        std::fs::write(project.repo.join("cli.py"), "print('hello')\n").unwrap();
        project.trust(mode);
        project
    }

    /// One `/plan` turn against `replies`; the requests the model got.
    fn plan(project: &Project, replies: Vec<Reply>) -> Vec<Value> {
        let endpoint = Endpoint::start(replies);
        let url = endpoint.base_url.clone();
        let task = format!("/plan {TASK}");
        let args = ["--base-url", &url, "--model", "fixture", "--context-tokens", "32768", "-p", "--json", &task];
        let events = events(&project.run(&args, 0));
        assert_eq!(stop_reason(&events), "stop", "{events:#?}");
        endpoint.requests()
    }

    #[test]
    fn the_template_loads_and_expands_as_a_slash_command() {
        let project = project("plan-loads", "auto");
        let listed = stdout(&project.run(&["--check", "--all"], 0));
        assert!(listed.contains(".agents/prompts/plan.md"), "{listed}");
        let requests = plan(&project, vec![Reply::Text("PLAN.md has 1 step. Review it, then tell me to start.")]);
        let sent = requests[0]["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(sent["role"], "user", "{sent}");
        let template = read(example("plan-template/plan.md"));
        let body = template.splitn(3, "---\n").nth(2).expect("a front matter");
        assert_eq!(sent["content"].as_str().unwrap().trim(), body.replace("$ARGUMENTS", TASK).trim());
        // The template is message content: the system prompt and tools do not carry it.
        assert!(!requests[0]["messages"][0]["content"].as_str().unwrap().contains("PLAN.md"));
        assert!(!requests[0]["tools"].to_string().contains("PLAN.md"));
    }

    #[test]
    fn in_auto_the_plan_is_written_to_plan_md() {
        let project = project("plan-auto", "auto");
        plan(&project, vec![write(), Reply::Text("PLAN.md has 1 step. Review it, then tell me to start.")]);
        assert_eq!(read(project.repo.join("PLAN.md")), PLAN);
    }

    #[test]
    fn in_readonly_no_file_changes_and_the_plan_comes_back_as_the_reply() {
        let project = project("plan-readonly", "readonly");
        let shell = Reply::Tool("bash", json!({"command": "echo '# Plan' > PLAN.md"}));
        let requests = plan(&project, vec![write(), shell, Reply::Text(PLAN)]);
        assert_eq!(requests.len(), 3, "{requests:#?}");
        for request in &requests[1..] {
            let refused = request["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(refused["role"], "tool", "{refused}");
            assert!(refused["content"].as_str().unwrap().contains("read-only"), "{refused}");
        }
        assert!(!project.repo.join("PLAN.md").exists());
        assert_eq!(read(project.repo.join("cli.py")), "print('hello')\n");
    }
}
