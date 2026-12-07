#![allow(clippy::disallowed_methods)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use common::{
    alive, pseudo_terminal, set_size, sighup_in_child, wait_dead, watcher,
    without_controlling_terminal,
};
use common::{
    bash_call, finish, finish_within, http_resp, json_parse, no_proxy, read_json, read_request,
    run_cmd, spawn_piped, sse, sse_call, sse_calls, sse_text, wait_for, Out, Server, Ws, BIN,
    HELLO_SSE,
};
use open_max_core::config::ApprovalMode;
use serde_json::{json, Value};

const STREAM_ERROR_SSE: &str = concat!(
    "data: {\"error\":{\"code\":400,\"message\":\"upstream rejected the request\"}}\n\n",
    "data: [DONE]\n\n",
);
const CHECKED_TASK: &str = "Write 'two' to out.txt.";
const SUB_AGENT_GIT: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
];

fn catalog_reply(extra: &str) -> String {
    let b = format!(r#"{{"data":[{{"id":"fixture-model"{extra}}}]}}"#);
    http_resp("200 OK", "application/json", &b)
}

#[cfg(unix)]
fn at_a_terminal(ws: &Ws, args: &[&str], answers: &[(&str, &str)]) -> (Option<i32>, String) {
    let (mut ctrl, term) = pseudo_terminal();
    let mut reader = ctrl.try_clone().unwrap();
    let shown = Arc::new(Mutex::new(Vec::new()));
    let sink = shown.clone();
    let h = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let mut c = ws.cmd();
    c.args(args)
        .stdin(term.try_clone().unwrap())
        .stderr(term)
        .stdout(Stdio::piped());
    let mut child = c.spawn().unwrap();
    drop(c);
    let text = || {
        let raw = String::from_utf8_lossy(&shown.lock().unwrap()).replace("\r\n", "\n");
        let (mut plain, mut chars) = (String::new(), raw.chars());
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.next() == Some('[') {
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            } else if ch != '\x1b' {
                plain.push(ch);
            }
        }
        plain
    };
    let mut from = 0;
    for (prompt, typed) in answers {
        let ok = wait_for(Duration::from_secs(10), || {
            let t = text();
            if let Some(at) = t.get(from..).and_then(|r| r.find(prompt)) {
                from += at + prompt.len();
                true
            } else {
                false
            }
        });
        if !ok {
            let _ = child.kill();
            let _ = child.wait();
            h.join().unwrap();
            panic!("no {prompt:?} after {from}: {}", text());
        }
        ctrl.write_all(typed.as_bytes()).unwrap();
    }
    let code = finish(child).status.code();
    h.join().unwrap();
    (code, text())
}

fn stdio_handshake(
    mut child: std::process::Child,
    input: &mut dyn Write,
) -> Result<Output, String> {
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut hello = String::new();
        let _ = stdout.read_line(&mut hello);
        let _ = tx.send((hello, stdout));
    });
    let (hello, _stdout) = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(v) => v,
        Err(e) => {
            let _ = child.kill();
            let o = child.wait_with_output().unwrap();
            return Err(format!(
                "no hello ({e}): {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
    };
    if !hello.contains("\"hello\"") {
        let o = finish(child);
        return Err(format!(
            "no hello ({:?}): {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    input.write_all(b"{\"cmd\":\"quit\"}\n").unwrap();
    Ok(finish(child))
}

fn shell_words(line: &str) -> (Vec<String>, String) {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None::<char>);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('"' | '\'', None) => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (c, Some(q)) if c == q => quote = None,
            ('#', None) if word.is_none() => return (words, chars.as_str().trim().into()),
            (c, None) if c.is_whitespace() => words.extend(word.take()),
            (c, _) => word.get_or_insert_with(String::new).push(c),
        }
    }
    assert!(quote.is_none(), "unterminated quote: {line}");
    words.extend(word);
    (words, String::new())
}

fn run_documented_trust_command(line: &str) -> Result<(), String> {
    let (mut words, comment) = shell_words(line);
    let at = words
        .iter()
        .position(|w| w == "openmax")
        .ok_or("no openmax")?;
    let ws = Ws::bare("doc-trust");
    let srv = Server::stub();
    let first_run = words.iter().position(|w| w == "--base-url");
    match first_run {
        Some(f) => *words.get_mut(f + 1).ok_or("--base-url without value")? = srv.url.clone(),
        None => ws.settings(&srv.url, "ask"),
    }
    let mut c = ws.plain_cmd();
    let key_env = words
        .iter()
        .position(|w| w == "--api-key")
        .and_then(|i| words.get(i + 1))
        .and_then(|k| k.strip_prefix('$'));
    if let Some(name) = key_env {
        c.env(name, "documented-key");
    }
    for assign in &words[..at] {
        let (k, v) = assign
            .split_once('=')
            .ok_or_else(|| format!("bad word: {assign}"))?;
        c.env(k, v);
    }
    let args = &words[at + 1..];
    c.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ctrl = None;
    if comment.contains("from a terminal") {
        let (pty, term) = pseudo_terminal();
        ctrl = Some(pty);
        c.stdin(term);
    } else {
        let stdin = if args.iter().any(|a| a == "--stdio") {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        without_controlling_terminal(c.stdin(stdin));
    }
    let mut child = c.spawn().unwrap();
    drop(c);
    let out = if args.iter().any(|a| a == "--stdio") {
        let mut pipe = child.stdin.take();
        let inp: &mut dyn Write = match (&mut ctrl, &mut pipe) {
            (Some(p), _) => p,
            (None, Some(p)) => p,
            _ => unreachable!(),
        };
        stdio_handshake(child, inp)?
    } else if args.iter().any(|a| a == "-p") || ctrl.is_none() {
        finish(child)
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("grant alone from terminal starts a session".into());
    };
    drop(ctrl);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() != Some(0) {
        return Err(format!("exit {:?}: {}", out.status.code(), stderr.trim()));
    }
    if args.iter().any(|a| a == "-p") && !stdout.contains("stub says hi") {
        return Err(format!("turn missed stdout: {stdout}\n{stderr}"));
    }
    let cfg = std::fs::read_to_string(ws.data.join("settings.json")).unwrap_or_default();
    if first_run.is_some() && !cfg.contains(&srv.url) {
        return Err(format!("first run missed base_url: {cfg:?}"));
    }
    if open_max_core::trust::is_trusted(&ws.data, &ws.project) != Ok(true) {
        return Err("project not trusted".into());
    }
    if ws.approval_mode() != ApprovalMode::Auto {
        return Err(format!("mode was {}", ws.approval_mode().as_str()));
    }
    let mut fe = ws.plain_cmd();
    fe.arg("--stdio");
    let mut child = spawn_piped(&mut fe);
    let mut pipe = child.stdin.take().unwrap();
    let out = stdio_handshake(child, &mut pipe).map_err(|e| format!("frontend: {e}"))?;
    if out.status.code() != Some(0) {
        return Err(format!("frontend exit {:?}", out.status.code()));
    }
    Ok(())
}

fn stdio_lines(ws: &Ws, args: &[&str], cmds: &[&str]) -> Vec<String> {
    let mut c = ws.cmd();
    c.args(args);
    let mut child = spawn_piped(&mut c);
    let mut stdin = child.stdin.take().unwrap();
    for cmd in cmds {
        writeln!(stdin, "{cmd}").unwrap();
    }
    drop(stdin);
    let out = Out::from_output(finish(child));
    assert_eq!(out.code, Some(0), "{}{}", out.out, out.err);
    let first = out.out.lines().next().unwrap();
    let id = json_parse(first)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    out.out.lines().map(|l| l.replace(&id, "S")).collect()
}

fn stdio_steps(ws: &Ws, args: &[&str], cmds: &[&str]) -> Vec<Value> {
    let mut c = ws.cmd();
    c.args(["--trust-project", "--stdio"]).args(args);
    let mut child = spawn_piped(&mut c);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    let mut next = |ls: &mut Vec<Value>| {
        let mut l = String::new();
        assert!(
            stdout.read_line(&mut l).unwrap() > 0,
            "stdio ended: {ls:#?}"
        );
        ls.push(json_parse(&l));
        ls.last().unwrap()["type"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    next(&mut lines);
    for cmd in cmds {
        writeln!(stdin, "{cmd}").unwrap();
        while !matches!(
            next(&mut lines).as_str(),
            "done" | "forked" | "protocol_error"
        ) {}
    }
    drop(stdin);
    let out = Out::from_output(finish(child));
    assert_eq!(out.code, Some(0), "{lines:#?}{}", out.err);
    lines
}

fn conversation(msgs: &[Value]) -> Vec<String> {
    msgs.iter()
        .filter(|m| m["role"] == "user" || m["role"] == "assistant")
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .filter(|t| !t.starts_with('['))
        .collect()
}

fn transcript_on_disk(ws: &Ws, id: &str) -> Vec<Value> {
    let p = ws.data.join("sessions").join(format!("{id}.messages.json"));
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(json_parse)
        .collect()
}

fn run_printed_fix(start: &Path, project: &Path, home: &Path, stderr: &str, marker: &str) {
    let (_, fix) = stderr.lines().find_map(|l| l.split_once(marker)).unwrap();
    assert!(!fix.contains("OPENMAX_HUMAN_ATTEST"), "{fix}");
    let bin = Path::new(BIN).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut sh = Command::new("sh");
    sh.args(["-c", &format!("{fix} && pwd -P")])
        .current_dir(start)
        .env("HOME", home)
        .env("PATH", path);
    let ran = sh
        .env_remove("OPENMAX_SESSION")
        .env("OPENMAX_HUMAN_ATTEST", "1")
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{fix}: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let left = String::from_utf8_lossy(&ran.stdout)
        .lines()
        .last()
        .unwrap_or_default()
        .to_string();
    assert_eq!(Path::new(&left), std::fs::canonicalize(project).unwrap());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .envs(SUB_AGENT_GIT)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn sub_agent_repo(tag: &str) -> Ws {
    let ws = Ws::new(tag);
    ws.write("notes.txt", "first\n");
    git(&ws.project, &["init", "-q"]);
    git(&ws.project, &["add", "notes.txt"]);
    git(&ws.project, &["commit", "-q", "-m", "init"]);
    ws
}

struct Checked {
    ws: Ws,
    code: Option<i32>,
    err: String,
    sent: Vec<Value>,
}

impl Checked {
    fn last(&self, i: usize) -> String {
        let ms = self.sent[i]["messages"].as_array().unwrap();
        ms.last()
            .and_then(|m| m["content"].as_str())
            .unwrap_or("")
            .into()
    }
    fn record(&self) -> Value {
        let d = std::fs::read_dir(self.ws.data.join("checks"))
            .unwrap()
            .flatten()
            .next()
            .unwrap()
            .path();
        read_json(&d.join("record.json"))
    }
}

fn checked_run(
    tag: &str,
    flags: &[&str],
    mode: &str,
    given: impl Fn(&Ws),
    script: Vec<String>,
) -> Checked {
    let ws = Ws::new(tag);
    given(&ws);
    let srv = Server::sse(&script);
    ws.settings(&srv.url, mode);
    let mut c = ws.cmd();
    if mode == "ask" {
        ws.trust(ApprovalMode::Ask);
    } else {
        c.arg("--trust-project");
    }
    let o = run_cmd(c.args(flags).args(["--json", "-p", CHECKED_TASK]));
    Checked {
        ws,
        code: o.code,
        err: o.err,
        sent: srv.requests_json(),
    }
}

#[cfg(unix)]
struct ToolTree {
    ws: Ws,
    child: std::process::Child,
    _stdin: Option<std::process::ChildStdin>,
    pids: Vec<i32>,
    _srv: Server,
}

#[cfg(unix)]
fn start_tool_tree(tag: &str, args: &[&str], preamble: &str) -> ToolTree {
    let ws = Ws::new(tag);
    let pf = ws.base.join("pids");
    let sc = format!(
        "{preamble}echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841",
        p = pf.display()
    );
    let srv = Server::sse(&[bash_call(&sc), sse_text("done")]);
    ws.settings(&srv.url, "auto");
    let stdio = args.contains(&"--stdio");
    let mut c = ws.cmd();
    sighup_in_child(&mut c, libc::SIG_DFL);
    c.arg("--trust-project").args(args);
    let si = if stdio { Stdio::piped() } else { Stdio::null() };
    c.stdin(si).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    drop(c);
    let mut stdin = child.stdin.take();
    if let Some(s) = stdin.as_mut() {
        writeln!(s, r#"{{"cmd":"user","text":"start the tree"}}"#).unwrap();
    }
    let mut pids = Vec::new();
    let ok = wait_for(Duration::from_secs(10), || {
        let txt = std::fs::read_to_string(&pf).unwrap_or_default();
        pids = txt.lines().filter_map(|l| l.trim().parse().ok()).collect();
        pids.len() == 2 || child.try_wait().unwrap().is_some()
    });
    if !ok || pids.len() != 2 {
        let _ = child.kill();
        panic!(
            "tool tree failed: {}",
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stderr)
        );
    }
    ToolTree {
        ws,
        child,
        _stdin: stdin,
        pids,
        _srv: srv,
    }
}

#[cfg(unix)]
fn signal_tool_tree(tree: ToolTree, signals: &[(Duration, libc::c_int)]) -> (Out, Vec<i32>) {
    let ToolTree {
        ws: _ws,
        child,
        _stdin,
        pids,
        _srv,
    } = tree;
    for (delay, sig) in signals {
        std::thread::sleep(*delay);
        unsafe { libc::kill(child.id() as libc::pid_t, *sig) };
    }
    let out = Out::from_output(finish(child));
    (out, wait_dead(&pids, Duration::from_secs(3)))
}

fn sse_text_then_bash(text: &str, command: &str) -> String {
    let tc = json!([{"index":0,"id":"call_0","type":"function","function":{"name":"bash","arguments":json!({"command":command}).to_string()}}]);
    sse(&[
        json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"delta":{"tool_calls":tc},"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}

#[cfg(unix)]
fn holds_open(pid: libc::pid_t, path: &Path) -> bool {
    #[cfg(not(target_vendor = "apple"))]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(file) = std::fs::metadata(path) else {
            return false;
        };
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return false;
        };
        let same = |m: std::fs::Metadata| (m.dev(), m.ino()) == (file.dev(), file.ino());
        fds.flatten()
            .any(|fd| std::fs::metadata(fd.path()).is_ok_and(same))
    }
    #[cfg(target_vendor = "apple")]
    {
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let out = Command::new("lsof")
            .args(["-p", &pid.to_string(), "-Fn"])
            .output()
            .ok();
        out.is_some_and(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.strip_prefix('n') == target.to_str())
        })
    }
}

#[cfg(unix)]
struct PtyTui {
    pty: std::fs::File,
    child: Option<std::process::Child>,
    screen: Arc<Mutex<Vec<u8>>>,
}

#[cfg(unix)]
impl PtyTui {
    fn spawn(ws: &Ws, cols: u16, rows: u16) -> Self {
        let (pty, term) = pseudo_terminal();
        set_size(&term, cols, rows);
        let mut c = ws.cmd();
        c.arg("--trust-project").env("TERM", "xterm-256color");
        c.stdin(term.try_clone().unwrap())
            .stdout(term.try_clone().unwrap())
            .stderr(term);
        let child = Some(c.spawn().unwrap());
        drop(c);
        let screen = Arc::new(Mutex::new(Vec::new()));
        let (mut reader, sink) = (pty.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Self { pty, child, screen }
    }
    fn pid(&self) -> libc::pid_t {
        self.child.as_ref().unwrap().id() as libc::pid_t
    }
    fn finish(&mut self, t: Duration) -> std::process::ExitStatus {
        finish_within(self.child.take().unwrap(), t).status
    }
    fn shown(&self, b: &[u8]) -> bool {
        self.screen.lock().unwrap().windows(b.len()).any(|w| w == b)
    }
    fn wait_pred(&mut self, what: &str, pred: impl Fn(&Self) -> bool) {
        let ok = wait_for(Duration::from_secs(10), || {
            pred(self) || self.child.as_mut().unwrap().try_wait().unwrap().is_some()
        });
        if !ok || !pred(self) {
            let c = self.child.as_mut().unwrap();
            let _ = c.kill();
            let _ = c.wait();
            panic!("{what}: {}", self.text());
        }
    }
    fn send(&mut self, b: &[u8]) {
        self.pty.write_all(b).unwrap();
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }
}

type WindowLog = Arc<Mutex<Vec<(usize, bool)>>>;

fn spawn_window_server(window: Arc<AtomicUsize>) -> (String, WindowLog) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen: WindowLog = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = listener.accept() {
            let Some(body) = read_request(&mut s) else {
                continue;
            };
            let req = json_parse(&body);
            let toks = body.len() / 3;
            let res = req["max_tokens"]
                .as_u64()
                .or(req["max_completion_tokens"].as_u64())
                .unwrap_or(0) as usize;
            let lim = window.load(Ordering::SeqCst);
            let refused = toks + res > lim;
            log.lock().unwrap().push((toks, refused));
            let resp = if refused {
                let msg = format!("This model's maximum context length is {lim} tokens. However, you requested {} tokens.", toks + res);
                let err =
                    json!({"error":{"message":msg,"type":"invalid_request_error"}}).to_string();
                http_resp("400 Bad Request", "application/json", &err)
            } else {
                let msgs = req["messages"].as_array();
                let p = msgs
                    .and_then(|m| m.last())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                let text = if p.starts_with("BULK") {
                    "lorem ipsum ".repeat(1_500)
                } else {
                    "ok".into()
                };
                let b = sse(&[
                    json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":toks,"completion_tokens":1}}),
                ]);
                http_resp("200 OK", "text/event-stream", &b)
            };
            let _ = s.write_all(resp.as_bytes());
        }
    });
    (url, seen)
}

// ============================================================================
// 1. State, Home, Continuation Locking, Symlink, Index, Replay
// ============================================================================

#[cfg(unix)]
#[test]
fn home_dir_resolution_and_empty_home_refusal() {
    let ws = Ws::bare("home-res");
    let mut c = Command::new(BIN);
    let o = run_cmd(
        c.current_dir(&ws.project)
            .env_clear()
            .args(["--spec", "usage"]),
    );
    assert_eq!(o.code, Some(0), "{}", o.err);
    assert!(o.out.contains("frozen prompt prefix"));
    assert!(ws.project.read_dir().unwrap().next().is_none());

    let mut c = Command::new(BIN);
    let o = run_cmd(
        c.current_dir(&ws.project)
            .env_clear()
            .env("HOME", "")
            .arg("--stdio"),
    );
    assert_eq!(o.code, Some(2));
    assert_eq!(
        o.err,
        "openmax: no home directory found; set HOME to your home directory\n"
    );
    assert!(o.out.is_empty());
}

#[test]
fn an_idle_stdio_owner_excludes_continuation_until_process_exit() {
    let ws = Ws::new("session-owner");
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    srv.set_nonblocking(true).unwrap();
    ws.settings(&format!("http://{}/v1", srv.local_addr().unwrap()), "ask");
    let mut c = ws.cmd();
    c.args(["--trust-project", "--stdio"]);
    let mut owner = spawn_piped(&mut c);
    let mut line = String::new();
    BufReader::new(owner.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let id = json_parse(&line)["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tr = ws.data.join("sessions").join(format!("{id}.messages.json"));
    for args in [
        &["--continue", "-p", "nope"][..],
        &["--continue", "--stdio"],
    ] {
        let o = ws.run(args);
        assert_ne!(o.code, Some(0));
        assert!(o.err.contains("already open in another process") && !tr.exists());
    }
    assert_eq!(
        srv.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(ws.run(&["--stdio"]).code, Some(0));
    owner.kill().unwrap();
    owner.wait().unwrap();
    let res = ws.run(&["--continue", "--stdio"]);
    assert_eq!(res.code, Some(0), "{}", res.err);
    let h = json_parse(res.out.lines().next().unwrap());
    assert!(h["session_id"] == id && h["continued"] == true);
}

#[test]
fn damaged_continuation_and_session_index_fail_closed() {
    let ws = Ws::new("damaged-cont");
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    srv.set_nonblocking(true).unwrap();
    ws.settings(&format!("http://{}/v1", srv.local_addr().unwrap()), "auto");
    let canon = std::fs::canonicalize(&ws.project).unwrap();
    let (core, _) = open_max_core::state::Core::new(ws.data.clone()).unwrap();
    let id = open_max_core::sessions::create(&core, canon.display().to_string())
        .unwrap()
        .id;
    drop(core);
    let tr = ws.data.join("sessions").join(format!("{id}.messages.json"));
    let bytes = b"{\"role\":\"user\",\"content\":\"preserve\"}\n{damaged record}\n";
    std::fs::write(&tr, bytes).unwrap();
    let hook = "event = \"user_prompt_submit\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch should-not-run\"]\n";
    ws.write(".openmax/hooks/submit.toml", hook);
    for args in [
        &["--trust-project", "--continue", "-p", "hi"][..],
        &["--trust-project", "--continue", "--stdio"],
    ] {
        let o = ws.run(args);
        assert!(o.code != Some(0) && o.err.contains("line 2") && o.err.contains("preserved"));
        assert_eq!(std::fs::read(&tr).unwrap(), bytes);
        assert!(!ws.project.join("should-not-run").exists());
    }
    assert_eq!(
        srv.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    let ws = Ws::new("damaged-idx");
    ws.settings(&format!("http://{}/v1", srv.local_addr().unwrap()), "ask");
    let idx = ws.write_data("sessions/index.json", "[{");
    let path = idx.display().to_string();
    for args in [
        &["--trust-project", "--continue", "-p", "hi"][..],
        &["--trust-project", "--stdio"],
    ] {
        let o = ws.run(args);
        assert_eq!(o.code, Some(1));
        assert!(o.err.contains(&path) && o.out.is_empty());
        assert_eq!(std::fs::read(&idx).unwrap(), b"[{");
    }
    let chk = ws.run(&["--check"]);
    assert_eq!(chk.code, Some(1));
    let row = chk.out.lines().find(|l| l.contains(&path)).unwrap();
    assert!(row.starts_with("err") && row.contains("mv "));
}

#[cfg(unix)]
#[test]
fn a_symlink_that_takes_a_projects_place_does_not_carry_its_history() {
    let ws = Ws::new("retarget");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    let earlier = ws.base.join("earlier");
    std::fs::create_dir(&earlier).unwrap();
    let recorded = std::fs::canonicalize(&earlier).unwrap();
    let (core, _) = open_max_core::state::Core::new(ws.data.clone()).unwrap();
    let id = open_max_core::sessions::create(&core, recorded.display().to_string())
        .unwrap()
        .id;
    let msgs = [
        open_max_core::types::ChatMessage::system("rules"),
        open_max_core::types::ChatMessage::user("the quokkaberry rollout plan"),
    ];
    assert!(open_max_core::sessions::save_messages(
        &core, &id, &msgs, &mut 0, false
    ));
    drop(core);
    std::fs::rename(&recorded, ws.base.join("moved")).unwrap();
    std::os::unix::fs::symlink(&ws.project, &recorded).unwrap();

    let rec = ws.run(&["--recall", "quokkaberry", "--json"]);
    let rep = json_parse(&rec.out);
    assert_eq!(rec.code, Some(0));
    assert_eq!(rep["sessions_scanned"], 0);
    assert!(rep["hits"].as_array().unwrap().is_empty());
    let res = ws.run(&["--trust-project", "--continue", "--stdio"]);
    assert_eq!(res.code, Some(2));
    assert!(res.err.contains("no prior session in this directory"));
}

#[test]
fn a_replay_prints_what_a_log_recorded_and_refuses_what_it_cannot_read() {
    let ws = Ws::bare("replay");
    let hdr = "{\"format\":\"openmax-events/1\"}\n";
    let tok = "{\"session_id\":\"s\",\"type\":\"token\",\"text\":\"a\"}\n";
    let done = "{\"session_id\":\"s\",\"type\":\"done\",\"stop_reason\":\"stop\"}\n";
    let v2 = "is an event log in openmax-events/2; this build replays openmax-events/1";
    let cases = [
        (
            "whole",
            format!("{hdr}{tok}{done}"),
            format!("{tok}{done}"),
            None,
        ),
        (
            "torn",
            format!("{hdr}{tok}{{\"session_id\":\"s\",\"ty"),
            tok.into(),
            None,
        ),
        (
            "other",
            format!("{{\"format\":\"other/1\"}}\n{tok}"),
            String::new(),
            Some("is not an openmax event log"),
        ),
        (
            "newer",
            format!("{{\"format\":\"openmax-events/2\"}}\n{tok}"),
            String::new(),
            Some(v2),
        ),
        (
            "not-json",
            format!("{hdr}{tok}not json\n{done}"),
            tok.into(),
            Some("is damaged at line 3"),
        ),
    ];
    for (name, bytes, printed, refusal) in cases {
        let f = ws.write(name, bytes);
        let o = ws.run(&["--replay", f.to_str().unwrap(), "--json"]);
        assert_eq!(o.out, printed, "{name}: {}", o.err);
        match refusal {
            None => assert!(o.code == Some(0) && o.err.is_empty(), "{name}"),
            Some(r) => {
                assert_eq!(o.code, Some(1), "{name}");
                assert_eq!(o.err, format!("openmax: {} {r}\n", f.display()), "{name}");
            }
        }
    }
    let m = ws.run(&["--replay", "missing", "--json"]);
    assert_eq!(m.code, Some(1));
    assert!(m.err.starts_with("openmax: cannot read missing: ") && !ws.data.exists());
}

// ============================================================================
// 2. Trust, Authority, Provider Setup, Permissions, Usage Errors
// ============================================================================

#[test]
fn documented_trust_commands_work_as_written() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut docs = vec![root.join("README.md")];
    for e in std::fs::read_dir(root.join("docs")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "md") {
            docs.push(p);
        }
    }
    let (mut checked, mut failures) = (0, Vec::new());
    for doc in docs {
        let md = std::fs::read_to_string(&doc).unwrap();
        let mut sh = None;
        for line in md.lines().map(str::trim) {
            if let Some(lang) = line.strip_prefix("```") {
                sh = sh.is_none().then_some(matches!(lang, "sh" | "bash"));
            } else if sh == Some(true) && line.contains("--trust-project") {
                checked += 1;
                if let Err(why) = run_documented_trust_command(line) {
                    failures.push(format!("{}: `{line}`: {why}", doc.display()));
                }
            }
        }
    }
    assert!(
        checked > 0 && failures.is_empty(),
        "{}",
        failures.join("\n")
    );
}

#[test]
fn chatgpt_and_provider_setup_refuse_session_authority_and_no_tty() {
    let ws = Ws::bare("setup-auth");
    ws.write(".openmax/hooks/invalid.toml", "invalid [");
    let o = ws.run(&["--chatgpt", "status"]);
    assert_eq!(o.code, Some(0));
    assert!(o.out.contains("No ChatGPT accounts"));
    let m = ws.run(&["--chatgpt", "models", "--account", "work"]);
    assert!(m.code != Some(0) && m.err.contains("account 'work' is signed out"));
    for args in [
        &["--chatgpt", "status", "-p", "hi"][..],
        &["--account", "main"],
        &["--login", "--logout"],
    ] {
        assert_eq!(ws.run(args).code, Some(2), "{args:?}");
    }
    for args in [
        &["--chatgpt", "login"][..],
        &["--login"],
        &["--logout", "fixture"],
    ] {
        let o = ws.run_env(&[("OPENMAX_SESSION", "fix")], args);
        assert!(
            o.code == Some(3) && o.err.contains("human action"),
            "{args:?}"
        );
        assert_eq!(ws.run_plain(args).code, Some(3), "{args:?}");
    }
    let o = ws.run_env(&[("OPENMAX_HUMAN_ATTEST", "1")], &["--login"]);
    assert_eq!(o.code, Some(3));
    assert!(o
        .err
        .contains("docs/unattended.md: Set up state and the model."));
    assert!(!ws.data.exists());
    let cj = r#"{"host":"fix","accounts":{"work":{"client_id":"f","subject":"f","email":""}}}"#;
    let creds = ws.write_data("chatgpt.json", cj);
    #[cfg(unix)]
    std::fs::set_permissions(&creds, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let o = ws.run(&["--chatgpt", "logout", "--account", "work"]);
    assert_eq!(o.code, Some(0));
    assert!(o.out.contains("account 'work' signed out"));
}

#[cfg(unix)]
#[test]
fn shell_login_selects_default_retries_keys_and_ignores_corrupt_trust() {
    let ws = Ws::bare("login-selects");
    let hello = http_resp("200 OK", "text/event-stream", HELLO_SSE);
    let cat = catalog_reply(r#","context_window":32768"#);
    let srv = Server::http(vec![cat.clone(), hello, cat]);
    let url = format!("{}\r", srv.url);
    let login = |name: &str| {
        let n = format!("{name}\r");
        at_a_terminal(
            &ws,
            &["--login", "custom"],
            &[
                ("API base URL", &url),
                ("Connection name", &n),
                ("API key", "fixture-key\r"),
                ("Choose a model", "\r"),
            ],
        )
    };
    let (st, shown) = login("fixture");
    assert_eq!(st, Some(0));
    assert!(shown.contains("fixture-model from fixture is now the default model"));
    let run = ws.run(&["--trust-project", "-p", "say hi"]);
    assert_eq!(run.code, Some(0));
    assert!(
        run.out.contains("stub says hi")
            && srv.requests()[1].contains(r#""model":"fixture-model""#)
    );
    let before = std::fs::read_to_string(ws.data.join("settings.json")).unwrap();
    let (st, shown) = login("second");
    assert_eq!(st, Some(0));
    assert!(!shown.contains("is now the default"));
    assert_eq!(
        std::fs::read_to_string(ws.data.join("settings.json")).unwrap(),
        before
    );

    // Esc cancel leaves no providers.json; 401/403 retries hide keys and ignore corrupt trust.json.
    let ws = Ws::bare("login-cancel");
    let (st, shown) = at_a_terminal(
        &ws,
        &["--login", "custom"],
        &[
            ("API base URL", "https://example.invalid/v1\r"),
            ("Connection name", "remote\r"),
            ("API key", "\r"),
            (
                "only a server on this machine may take none\nAPI key",
                "\x1b",
            ),
        ],
    );
    assert_eq!(st, Some(1));
    assert!(shown.ends_with("openmax: Cancelled\n") && !ws.data.join("providers.json").exists());

    let ws = Ws::new("login-401");
    let trust = ws.write_data("trust.json", "not valid JSON");
    let rej = |c| format!("HTTP/1.1 {c} Err\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let srv = Server::http(vec![
        rej(401),
        rej(403),
        catalog_reply(r#","context_window":32768"#),
    ]);
    let url = format!("{}\r", srv.url);
    let (st, shown) = at_a_terminal(
        &ws,
        &["--login", "custom"],
        &[
            ("API base URL", &url),
            ("Connection name", "rf\r"),
            ("API key", "bad-1\r"),
            (
                "HTTP 401). Enter the API key again.\nAPI key",
                "bad-2\r",
            ),
            (
                "HTTP 403). Enter the API key again.\nAPI key",
                "good-k\r",
            ),
            ("Choose a model", "\r"),
        ],
    );
    assert_eq!(st, Some(0));
    assert_eq!(shown.matches("Connection name").count(), 1);
    assert!(["bad-1", "bad-2", "good-k"]
        .iter()
        .all(|k| !shown.contains(k)));
    assert_eq!(
        open_max_core::providers::read_catalog(&ws.data).unwrap()["rf"]["api_key"],
        "good-k"
    );
    assert_eq!(std::fs::read_to_string(trust).unwrap(), "not valid JSON");
    srv.join();
}

#[test]
fn trust_and_frontend_refusals_and_headless_grant_idempotence() {
    let ws = Ws::new("frontend-trust");
    let proj = ws.base.join("my proj");
    std::fs::create_dir_all(&proj).unwrap();
    ws.settings("http://127.0.0.1:9/v1", "ask");
    assert_eq!(ws.run(&["-p", "hi"]).code, Some(3));
    assert_eq!(ws.run_plain(&["--trust-project", "-p", "hi"]).code, Some(3));
    let quoted = open_max_core::doctor::shell_quote(&std::fs::canonicalize(&proj).unwrap());
    let repair = format!("`cd {quoted} && openmax --trust-project`");
    for (args, needle) in [
        (&["--trust-project", "--stdio"][..], "no terminal"),
        (&["--stdio"], "not trusted"),
    ] {
        let mut c = ws.cmd_in(&proj);
        c.env_remove("OPENMAX_HUMAN_ATTEST").args(args);
        let o = Out::from_output(finish(spawn_piped(&mut c)));
        assert_eq!(o.code, Some(3));
        assert!(o.err.contains(needle) && o.err.contains(&repair) && o.out.is_empty());
    }
    assert_eq!(open_max_core::trust::is_trusted(&ws.data, &proj), Ok(false));

    let ws = Ws::new("trust-mode");
    let srv = Server::stub();
    ws.settings(&srv.url, "ask");
    let o = ws.run(&["--trust-project", "-p", "hi"]);
    assert_eq!(ws.approval_mode(), ApprovalMode::Auto);
    assert!(o.err.contains("/permissions"));
    let earlier = ws.base.join("earlier");
    std::fs::create_dir_all(&earlier).unwrap();
    open_max_core::trust::trust_project(&ws.data, &earlier).unwrap();
    let o = ws.run_in(&earlier, &["--trust-project", "-p", "hi"]);
    assert!(o.err.contains("already trusted") && o.err.contains("unchanged"));
    let spawned = ws.base.join("spawned");
    std::fs::create_dir_all(&spawned).unwrap();
    let mut c = ws.cmd_in(&spawned);
    let o = run_cmd(
        c.env("OPENMAX_SESSION", "parent")
            .args(["--trust-project", "-p", "hi"]),
    );
    assert_eq!(o.code, Some(3));
    assert_eq!(
        open_max_core::trust::is_trusted(&ws.data, &spawned),
        Ok(false)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ws = Ws::new("grant-only");
        ws.settings("http://127.0.0.1:9/v1", "ask");
        let grant = |extra: &[&str]| {
            let mut c = ws.cmd();
            c.arg("--trust-project").args(extra);
            without_controlling_terminal(&mut c);
            run_cmd(&mut c)
        };
        let o = grant(&[]);
        assert_eq!(o.code, Some(0));
        assert!(o.err.contains("no session was started") && o.out.is_empty());
        let tf = ws.data.join("trust.json");
        let snap = || {
            (
                std::fs::metadata(&tf).unwrap().ino(),
                std::fs::read(&tf).unwrap(),
            )
        };
        let first = snap();
        let o = grant(&[]);
        assert_eq!(o.code, Some(0));
        assert!(o
            .err
            .contains("already trusted; its approval mode is unchanged"));
        assert_eq!(snap(), first);
        assert_eq!(grant(&["--continue"]).code, Some(1));
    }
}

#[cfg(unix)]
#[test]
fn a_positional_prompt_starts_a_turn_at_a_terminal() {
    let (ws, srv) = Ws::sse("pos-prompt", "ask", &[HELLO_SSE.into()]);
    ws.write(".agents/prompts/review.md", "Inspect $ARGUMENTS\n");
    let (mut pty, term) = pseudo_terminal();
    set_size(&term, 80, 24);
    let mut c = ws.cmd();
    c.args(["--trust-project", "/review", "the failing test"]);
    c.env("OPENMAX_NO_UPDATE_CHECK", "1")
        .env("TERM", "xterm-256color");
    c.stdin(term.try_clone().unwrap())
        .stdout(term)
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    drop(c);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut pty, &mut std::io::sink());
    });
    wait_for(Duration::from_secs(10), || {
        !srv.requests().is_empty() || child.try_wait().unwrap().is_some()
    });
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let o = Out::from_output(finish(child));
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 1, "{}", o.err);
    assert!(reqs[0].contains("Inspect the failing test"), "{}", o.err);
}

#[test]
fn permissions_flag_saves_modes_refuses_non_human_and_handles_untrusted() {
    let wr = || sse_call("write_file", json!({"path":"out.txt","content":"done"}));
    let sc = [
        wr(),
        sse_text("no"),
        wr(),
        sse_text("no"),
        wr(),
        sse_text("yes"),
    ];
    let (ws, _srv) = Ws::sse("perm-flag", "auto", &sc);
    ws.trust(ApprovalMode::Auto);
    for (mode, saved, code) in [
        ("ask", ApprovalMode::Ask, 3),
        ("readonly", ApprovalMode::Readonly, 0),
    ] {
        assert_eq!(ws.run(&["--permissions", mode]).code, Some(0));
        assert_eq!(ws.approval_mode(), saved);
        let r = ws.run(&["-p", "write out.txt"]);
        assert_eq!(r.code, Some(code));
        assert!(!ws.project.join("out.txt").exists());
    }
    assert_eq!(
        ws.run(&["--permissions", "auto", "-p", "write out.txt"])
            .code,
        Some(0)
    );
    assert_eq!(ws.read("out.txt"), "done");
    assert_eq!(
        ws.run(&["--permissions", "ask", "--permissions", "auto"])
            .code,
        Some(2)
    );

    let ws = Ws::new("perm-human");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    ws.trust(ApprovalMode::Ask);
    assert_eq!(
        ws.run_env(&[("OPENMAX_SESSION", "p")], &["--permissions", "auto"])
            .code,
        Some(3)
    );
    assert_eq!(ws.run_plain(&["--permissions", "auto"]).code, Some(3));
    assert_eq!(ws.approval_mode(), ApprovalMode::Ask);

    let ws = Ws::new("perm-untrusted");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    let o = ws.run(&["--permissions", "ask", "-p", "hi"]);
    assert_eq!(o.code, Some(3));
    assert!(o.err.contains("--trust-project --permissions ask"));
    assert_eq!(
        ws.run(&["--trust-project", "--permissions", "readonly"])
            .code,
        Some(0)
    );
    assert_eq!(ws.approval_mode(), ApprovalMode::Readonly);
}

#[test]
fn cli_usage_errors_exit_2() {
    let ws = Ws::new("usage-err");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    let cases: [(&[&str], &str); 8] = [
        (&["fix the failing test"], "use -p to run without one"),
        (&["--check", "--spec", "tools"], "--check"),
        (&["--stdio", "--spec", "tools"], "--stdio"),
        (&["--bogus"], "invalid option '--bogus'"),
        (&["--stdio", "extra"], "--stdio takes no other arguments"),
        (
            &["--lifeline", "/x/42.groups"],
            "invalid option '--lifeline'",
        ),
        (
            &["--trust-project", "--max-agent-tokens", "0", "-p", "go"],
            "takes a positive number",
        ),
        (
            &[
                "--trust-project",
                "--max-agent-iterations",
                "ten",
                "-p",
                "go",
            ],
            "\"ten\"",
        ),
    ];
    for (args, needle) in cases {
        let o = ws.run(args);
        assert_eq!(o.code, Some(2), "{args:?}: {}", o.err);
        assert!(
            o.out.is_empty() && o.err.contains(needle),
            "{args:?}: {}",
            o.err
        );
    }
}

// ============================================================================
// 3. --check, --run-examples, Permissions Rules, Recall, Memory, Prompt Prefix
// ============================================================================

#[test]
fn check_reports_untrusted_summary_all_json_and_all_model_fields() {
    let ws = Ws::new("check-model");
    let model = open_max_core::providers::ProviderModel {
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
    let cat = json!({"providers":{"stub":{"base_url":"http://127.0.0.1:9/v1","models":[model]}}});
    ws.write_data("providers.json", cat.to_string());
    let o = ws.run(&["--check", "--json"]);
    let rows = json_parse(&o.out);
    assert_eq!(o.code, Some(0));
    assert!(rows[0]["surface"] == "providers" && rows[0]["status"] == "ok");

    let ws = Ws::new("check-diet");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    ws.write(".openmax/hooks/broken.toml", "event = \"pre_tool_use\"\n");
    let o = ws.run(&["--check"]);
    assert_eq!(o.code, Some(1));
    assert!(o.out.starts_with("warn trust "));
    std::fs::remove_file(ws.project.join(".openmax/hooks/broken.toml")).unwrap();
    ws.trust(ApprovalMode::Auto);
    ws.write(
        ".openmax/tools/probe.toml",
        "name = \"probe\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\n",
    );
    ws.write(
        ".agents/skills/notes/SKILL.md",
        "---\nname: notes\ndescription: Take notes\n---\nBody.\n",
    );
    let o = ws.run(&["--check"]);
    assert_eq!(o.code, Some(0));
    assert!(o.out.contains("ok: ") && o.out.contains("1 tool,") && o.out.contains("1 skill"));
    let all = ws.run(&["--check", "--all"]);
    assert_eq!(all.code, Some(0));
    assert!(all.out.contains("ok   tool") && !all.out.contains("ok: "));
    ws.write(
        ".openmax/tools/broken.toml",
        "name = \"broken\"\ncommand = \"cat\" oops\n",
    );
    let j = ws.run(&["--check", "--json"]);
    assert_eq!(j.code, Some(1));
    let rows = json_parse(&j.out);
    let abs = |r: &Value| Path::new(r["path"].as_str().unwrap()).is_absolute();
    assert!(rows.as_array().unwrap().iter().all(abs));
}

#[test]
fn run_examples_is_gated_and_reported_through_json() {
    let ws = Ws::new("examples");
    ws.settings("http://127.0.0.1:9/v1", "ask");
    let ok_t = "name = \"prover\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"cat\"]\n\n[example]\nexpect_regex = \"hello\"\n[example.args]\nmsg = \"hello\"\n";
    let fail_t = "name = \"failer\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo boom >&2; exit 3\"]\n\n[example]\n";
    ws.write(".openmax/tools/prover.toml", ok_t);
    ws.write(".openmax/tools/failer.toml", fail_t);
    assert_eq!(ws.run(&["--check"]).code, Some(0));
    let o = ws.run(&["--check", "--json", "--run-examples"]);
    assert_eq!(o.code, Some(1));
    assert!(o.out.contains("not trusted"));
    ws.trust(ApprovalMode::Ask);
    let o = ws.run(&["--check", "--json", "--run-examples"]);
    assert_eq!(o.code, Some(1));
    assert!(
        o.out.contains("\"status\":\"ok\"")
            && o.out.contains("boom")
            && o.out.contains("exit code 3")
    );
    assert_eq!(ws.run(&["--run-examples"]).code, Some(2));
}

#[test]
fn permissions_global_allow_and_dangling_symlink_fail_closed() {
    let ws = Ws::new("perm-rules");
    ws.trust(ApprovalMode::Ask);
    ws.write_data(
        "permissions.toml",
        "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
    );
    let perm_row = |w: &Ws| {
        let o = w.run(&["--check", "--json"]);
        let rows = json_parse(&o.out);
        let r = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["surface"] == "permissions")
            .unwrap();
        (
            o.code,
            r["status"].as_str().unwrap().to_string(),
            r["message"].as_str().unwrap().to_string(),
        )
    };
    let (code, st, msg) = perm_row(&ws);
    assert!(code == Some(0) && st == "warn" && msg.contains("ignored outside auto"));
    assert_eq!(ws.run(&["--permissions", "auto"]).code, Some(0));
    assert_eq!(perm_row(&ws), (Some(0), "ok".into(), "1 rules".into()));

    #[cfg(unix)]
    {
        let ws = Ws::new("linked-perm");
        ws.write(
            "rules.toml",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        std::fs::create_dir_all(ws.project.join(".openmax")).unwrap();
        std::os::unix::fs::symlink(
            "../rules.toml",
            ws.project.join(".openmax/permissions.toml"),
        )
        .unwrap();
        assert_eq!(perm_row(&ws), (Some(0), "ok".into(), "1 rules".into()));
        std::fs::remove_file(ws.project.join("rules.toml")).unwrap();
        let exp = (
            Some(1),
            "err".into(),
            "not a readable regular file; failing closed".into(),
        );
        assert_eq!(perm_row(&ws), exp);
    }
}

#[test]
fn recall_and_memory_boundaries() {
    let ws = Ws::new("recall-bad");
    ws.write_data(
        "settings.json",
        "{\"model\":\"m\",\"future_setting\":\"high\"}\n",
    );
    let o = ws.run(&["--recall", "anything"]);
    assert_eq!(o.code, Some(0));
    assert!(o.err.contains("future_setting") && o.err.contains("searching history anyway"));
    let r = ws.run(&["--trust-project", "-p", "hi"]);
    assert!(r.code != Some(0) && r.err.contains("invalid settings file"));

    #[cfg(unix)]
    {
        let ws = Ws::new("mem-symlink");
        let outside = ws.base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("escaped.md"), "# External synthetic memory\n").unwrap();
        std::fs::create_dir_all(ws.project.join(".openmax")).unwrap();
        let store = ws.project.join(".openmax/memory");
        std::os::unix::fs::symlink(&outside, &store).unwrap();
        let chk = ws.run(&["--check", "--all"]).out;
        assert!(chk.contains("memory directory must resolve inside the project"));
        assert!(!ws.run(&["--spec", "usage"]).out.contains("escaped"));
        assert!(!ws
            .run(&["--recall", "synthetic memory", "--json"])
            .out
            .contains("External synthetic memory"));

        std::fs::remove_file(&store).unwrap();
        let local = ws.project.join("local-store");
        std::fs::create_dir(&local).unwrap();
        std::os::unix::fs::symlink("../local-store", &store).unwrap();
        std::fs::write(local.join("local.md"), "# Local synthetic memory\n").unwrap();
        let fifo =
            std::ffi::CString::new(local.join("pipe.md").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let chk = ws.run(&["--check", "--all"]).out;
        assert!(chk.contains("memory must resolve to a regular file inside the project"));
        let u = ws.run(&["--spec", "usage"]).out;
        assert!(u.contains("local") && !u.contains("pipe"));
        assert!(ws
            .run(&["--recall", "synthetic memory", "--json"])
            .out
            .contains("Local synthetic memory"));
    }
}

#[test]
fn prompt_prefix_append_only_and_reused_across_sessions() {
    let list = || sse_call("list_dir", json!({"path":"."}));
    let sc = [list(), list(), list(), sse_text("done"), sse_text("two")];
    let (ws, srv) = Ws::sse("prefix", "auto", &sc);
    assert_eq!(
        ws.run(&["--trust-project", "-p", "look around"]).code,
        Some(0)
    );
    assert_eq!(
        ws.run(&["--trust-project", "-p", "second session"]).code,
        Some(0)
    );
    let reqs = srv.requests_json();
    assert_eq!(reqs.len(), 5);
    for w in reqs[..4].windows(2) {
        assert_eq!(w[0]["tools"], w[1]["tools"]);
        let pm = w[0]["messages"].as_array().unwrap();
        let cm = w[1]["messages"].as_array().unwrap();
        assert!(cm.len() > pm.len() && &cm[..pm.len()] == pm.as_slice());
    }
    assert_eq!(reqs[0]["tools"], reqs[4]["tools"]);
    assert_eq!(reqs[0]["messages"][0], reqs[4]["messages"][0]);
}

// ============================================================================
// 4. Effort, Reply Limits, Refusals, Billing, Cache, Hooks, Stdio, Rewind/Fork
// ============================================================================

#[test]
fn effort_flags_and_route_validation() {
    let (ws, srv) = Ws::sse("effort", "ask", &vec![sse_text("done"); 3]);
    for level in ["high", "default", "none"] {
        assert_eq!(
            ws.run(&["--trust-project", "--effort", level, "-p", "hi"])
                .code,
            Some(0)
        );
        let body = srv.requests_json().pop().unwrap();
        if level == "default" {
            assert!(body.get("reasoning_effort").is_none());
        } else {
            assert_eq!(body["reasoning_effort"], level);
        }
        assert_eq!(ws.json_data("settings.json")["reasoning_effort"], "high");
    }
    let o = ws.run(&["--effort", "turbo", "--stdio"]);
    assert!(o.code != Some(0) && o.err.contains("invalid reasoning effort"));
    ws.settings("https://api.anthropic.com/v1", "ask");
    let o = ws.run(&["--effort", "high", "--stdio"]);
    assert!(o.code != Some(0) && o.err.contains("ignores reasoning effort"));

    let ws = Ws::new("route-effort");
    let srv = Server::sse(&[sse_text("done")]);
    let prov = format!(
        r#"{{"providers":{{"xai":{{"base_url":"{}","wire_api":"chat_completions"}}}}}}"#,
        srv.url
    );
    ws.write_data("providers.json", prov);
    ws.write_data(
        "settings.json",
        r#"{"provider":"xai","model":"grok-4.7","context_tokens":16384}"#,
    );
    let o = ws.run(&["--trust-project", "--effort", "max", "-p", "hi"]);
    assert!(o.code != Some(0) && o.err.contains("choose default, low, medium, high or xhigh"));
    assert!(srv.requests().is_empty());
    assert_eq!(
        ws.run(&["--trust-project", "--effort", "xhigh", "-p", "hi"])
            .code,
        Some(0)
    );
    assert_eq!(srv.requests_json()[0]["reasoning_effort"], "xhigh");
}

#[test]
fn reply_limits_reserve_retry_wire_ceilings_and_length_cuts() {
    // 1. Reserve retry on 400 succeeds at 4096; keeps original error when retry also fails.
    let err_r = |st: &str, m: &str| {
        http_resp(
            st,
            "application/json",
            &json!({"error":{"message":m}}).to_string(),
        )
    };
    let ok = http_resp("200 OK", "text/event-stream", HELLO_SSE);
    let too_big = err_r(
        "400 Bad Request",
        "input plus max_tokens exceeds the window",
    );
    let bad_req = err_r("400 Bad Request", "invalid request field");
    let still_bad = err_r("422 Unprocessable Entity", "request still invalid");
    let inv = "backend returned 400 Bad Request: invalid request field";
    let cases = [
        ("400", vec![too_big, ok.clone()], None),
        ("both", vec![bad_req, still_bad, ok], Some(inv)),
    ];
    for (name, script, err) in cases {
        let ws = Ws::new("res-retry");
        let srv = Server::http(script);
        let cfg = json!({"base_url":srv.url,"model":"stub-model","context_tokens":32768,"max_tokens":8192});
        ws.write_data("settings.json", cfg.to_string());
        let o = ws.json_turn("say hi");
        let limits: Vec<u64> = srv
            .requests_json()
            .iter()
            .map(|b| b["max_tokens"].as_u64().unwrap())
            .collect();
        assert_eq!(limits, [8192, 4096], "{name}");
        assert_eq!(o.code, Some(i32::from(err.is_some())), "{name}");
        if let Some(m) = err {
            assert!(o.has_ev("error", "message", m), "{name}");
        }
    }

    // 2. Declared model reply ceiling does not raise first request (default 4096; explicit 8000 wins).
    let ok = http_resp("200 OK", "text/event-stream", HELLO_SSE);
    let ws = Ws::new("wire-ceil");
    let srv = Server::http(vec![ok.clone(), ok]);
    let prov = json!({"providers":{"stub":{"base_url":srv.url,"models":[{"id":"stub-model","context_tokens":131_072,"max_tokens":65_536}]}}});
    ws.write_data("providers.json", prov.to_string());
    for chosen in [None, Some(8000)] {
        let mut s = json!({"provider":"stub","model":"stub-model"});
        if let Some(m) = chosen {
            s["max_tokens"] = json!(m);
        }
        ws.write_data("settings.json", s.to_string());
        assert_eq!(ws.json_turn("hi").code, Some(0));
    }
    let got: Vec<u64> = srv
        .requests_json()
        .iter()
        .map(|b| b["max_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(got, [4096, 8000]);

    // 3. Repeated length cuts raise limit, exit 4 with advice; --check --all reports source.
    let cut = sse(&[
        json!({"choices":[{"delta":{},"finish_reason":"length"}],"usage":{"prompt_tokens":10,"completion_tokens":4096}}),
    ]);
    let (ws, srv) = Ws::sse("reply-limit", "ask", &vec![cut; 12]);
    let o = ws.run(&["--trust-project", "-p", "think"]);
    assert_eq!(o.code, Some(4));
    assert!(o.err.contains("openmax: stopped (length):"));
    assert!(o.err.contains("max_tokens (now 4096, raised up to 14336"));
    let asked: Vec<u64> = srv
        .requests_json()
        .iter()
        .map(|b| b["max_tokens"].as_u64().unwrap())
        .collect();
    assert!(
        asked[0] == 4096 && asked.iter().any(|&a| a > 4096) && asked.iter().all(|&a| a <= 14_336)
    );
    assert!(ws
        .run(&["--check", "--all"])
        .out
        .contains("reply limit max_tokens = 4096 from the default"));
}

#[test]
fn refused_connection_names_the_host_and_the_cause() {
    let ws = Ws::new("refused");
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let p_addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let proxy = format!("http://{p_addr}");
    ws.settings(&format!("http://{addr}/v1"), "ask");
    let run = |env: &[(&str, &str)]| {
        let mut c = ws.cmd();
        no_proxy(&mut c)
            .env("OPENMAX_TEST_BACKOFF_UNIT_MS", "1")
            .envs(env.iter().copied());
        let o = run_cmd(c.args(["--trust-project", "-p", "hi"]));
        assert_eq!(o.code, Some(1));
        o.err
    };
    let reason = format!("cannot connect to {addr} (connection refused)");
    assert!(run(&[]).contains(&format!(
        "openmax: error: {reason}: nothing is listening there"
    )));
    let pe = run(&[("HTTP_PROXY", &proxy)]);
    assert!(
        !pe.contains("cannot connect to")
            && pe.contains("openmax: error: request failed: error sending request")
    );
    assert!(run(&[("HTTP_PROXY", &proxy), ("NO_PROXY", "127.0.0.1")]).contains(&reason));
}

#[test]
fn provider_filters_refusals_and_stream_errors() {
    let filt = sse(&[
        json!({"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}),
    ]);
    let (ws, _srv) = Ws::sse("filter", "ask", &[filt]);
    let o = ws.run(&["--trust-project", "-p", "hi"]);
    assert_eq!(o.code, Some(1));
    assert!(o.err.contains("openmax: stopped (content_filter)"));

    let ck = |d: Value, fin: Option<&str>| json!({"choices":[{"delta":d,"finish_reason":fin}]});
    let no = "I can't help with that";
    let tc = json!([{"index":0,"id":"call_0","type":"function","function":{"name":"bash","arguments":"{\"command\":\"true\"}"}}]);
    let r_ref = sse(&[
        ck(json!({"content":null,"refusal":no}), None),
        ck(json!({}), Some("stop")),
    ]);
    let r_call = sse(&[ck(
        json!({"content":"","refusal":no,"tool_calls":tc}),
        Some("tool_calls"),
    )]);
    for (name, reply, code, stop, nreq) in [
        ("refusal", r_ref, 1, "refusal", 1),
        ("with-call", r_call, 0, "stop", 2),
    ] {
        let (ws, srv) = Ws::sse("chat-ref", "auto", &[reply, sse_text("done")]);
        let o = ws.json_turn("hi");
        assert_eq!(o.code, Some(code), "{name}");
        assert_eq!(o.done_reason(), stop, "{name}");
        assert_eq!(srv.requests().len(), nreq, "{name}");
        assert!(o.has_ev("message_done", "text", no), "{name}");
    }

    let call_s = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"side.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}]},\"finish_reason\":null}]}\n\n";
    let (ws, _srv) = Ws::sse(
        "stream-err",
        "auto",
        &[format!("{call_s}{STREAM_ERROR_SSE}"), HELLO_SSE.into()],
    );
    let o = ws.json_turn("write");
    assert_eq!(o.code, Some(1));
    assert!(!ws.project.join("side.txt").exists() && o.done_reason() == "error");
    assert!(o.err.contains(
        "openmax: error: backend reported an error (400): upstream rejected the request"
    ));
}

#[test]
fn reasoning_billing_harness_notes_and_openrouter_cache() {
    let mk = |id: &str, args: &str, comp: u64, reas: u64| {
        sse(&[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"read_file","arguments":args}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":2243,"completion_tokens":comp,"total_tokens":2243+comp+reas,"prompt_tokens_details":{"cached_tokens":1152},"completion_tokens_details":{"reasoning_tokens":reas}}}),
        ])
    };
    let sc = [
        mk("c1", r#"{"path":"a.txt",}"#, 4000, 96),
        mk("c2", r#"{"path":"a.txt"}"#, 55, 60_000),
        sse_text("ok"),
    ];
    let srv = Server::sse(&sc);
    let ws = Ws::new("billed-out");
    let cfg = format!(
        r#"{{"base_url":"{}","model":"stub-model","context_tokens":16384,"max_agent_tokens":50000}}"#,
        srv.url
    );
    ws.write_data("settings.json", cfg);
    let o = ws.json_turn("read a.txt");
    assert_eq!(o.code, Some(4));
    assert_eq!(o.done_reason(), "budget_exhausted");
    assert_eq!(srv.requests().len(), 2);
    let billed = |e: &Value| (e["completion_tokens"].as_u64(), e["cached_tokens"].as_u64());
    let evs = o.events();
    let em: Vec<_> = evs
        .iter()
        .filter(|e| e["type"] == "usage")
        .map(billed)
        .collect();
    assert_eq!(em, [(Some(4096), Some(1152)), (Some(60_055), Some(1152))]);
    let sid = evs[0]["session_id"].as_str().unwrap();
    let ulog = std::fs::read_to_string(ws.data.join("sessions").join(format!("{sid}.usage.jsonl")))
        .unwrap();
    let rec: Vec<_> = ulog.lines().map(|l| billed(&json_parse(l))).collect();
    assert_eq!(rec, em);

    let sc = [
        sse_call("read_file", json!({"path":"a.txt"})),
        sse_text("read"),
        sse_text("hi"),
    ];
    let (ws, srv) = Ws::sse("notes-stderr", "ask", &sc);
    ws.write("a.txt", "alpha\n");
    ws.trust(ApprovalMode::Auto);
    let o = ws.run(&["-p", "read a.txt"]);
    let prog = o
        .err
        .lines()
        .filter(|l| l.starts_with("→ ") || l.starts_with("← "))
        .count();
    assert!(o.code == Some(0) && prog == 2 && o.err.lines().count() == 2);
    assert!(srv.requests()[0].contains("[execution policy: auto"));
    assert!(ws
        .run(&["--json", "-p", "hi"])
        .events()
        .iter()
        .any(|e| e["type"] == "harness_note"));

    let ws = Ws::new("openrouter");
    ws.write("a.txt", "alpha\n");
    ws.trust(ApprovalMode::Auto);
    for (model, marks) in [("anthropic/claude-sonnet-5.5", 2), ("openai/gpt-5.6", 0)] {
        let srv = Server::sse(&[
            sse_call("read_file", json!({"path":"a.txt"})),
            sse_text("read"),
        ]);
        let cfg = format!(
            r#"{{"base_url":"http://openrouter.ai/api/v1","model":"{model}","context_tokens":16384}}"#
        );
        ws.write_data("settings.json", cfg);
        let mut c = ws.cmd();
        no_proxy(&mut c);
        let p = srv.url.trim_end_matches("/v1");
        assert_eq!(
            run_cmd(c.env("HTTP_PROXY", p).args(["-p", "read a.txt"])).code,
            Some(0)
        );
        assert!(srv
            .requests()
            .iter()
            .all(|r| r.matches("cache_control").count() == marks));
    }
}

#[test]
fn a_print_turn_expands_a_prompt_template_and_applies_written_hooks() {
    let hook = "event = \"post_tool_use\"\ntool = \"write_file\"\ncommand = \"sh\"\nargs = [\"-c\", \"cat >> seen.jsonl\"]\n";
    let wr = |p: &str| sse_call("write_file", json!({"path":p,"content":"x\n"}));
    let sc = [
        sse_call(
            "write_file",
            json!({"path":".openmax/hooks/seen.toml","content":hook}),
        ),
        wr("same-turn.txt"),
        sse_text("hook written"),
        sse_text("hook written confirmed"),
        wr("next-prompt.txt"),
        bash_call("openmax -p 'write later-run.txt'"),
        wr("later-run.txt"),
        sse_text("written"),
        sse_text("done"),
        sse_text("done confirmed"),
    ];
    let (ws, srv) = Ws::sse("tpl-hook", "auto", &sc);
    ws.write(".agents/prompts/greet.md", "MARKER: greet $ARGUMENTS\n");
    ws.trust(ApprovalMode::Auto);
    assert_eq!(
        ws.run(&["-p", "/greet world", "-p", "use it"]).code,
        Some(0)
    );
    let reqs = srv.requests();
    assert_eq!(reqs.len(), 10);
    assert!(reqs[0].contains("MARKER: greet world") && !reqs[0].contains("/greet world"));
    assert!(reqs[1].contains("[hook files changed. Valid hooks apply from the next turn"));
    let path_of = |l: &str| json_parse(l)["args"]["path"].as_str().unwrap().to_string();
    let seen: Vec<String> = ws.read("seen.jsonl").lines().map(path_of).collect();
    assert_eq!(seen, ["next-prompt.txt", "later-run.txt"]);
}

#[test]
fn stdio_frames_a_turn_in_the_bytes_print_json_prints() {
    let t = [
        sse_call("read_file", json!({"path":"a.txt"})),
        sse_text("stub says hi"),
    ];
    let sc = [t[0].clone(), t[1].clone(), t[0].clone(), t[1].clone()];
    let (ws, _srv) = Ws::sse("wire-order", "auto", &sc);
    ws.write("a.txt", "hello\n");
    let o = ws.json_turn("read it");
    assert_eq!(o.code, Some(0), "{}", o.out);
    let id = o.events()[0]["session_id"].as_str().unwrap().to_string();
    let mask = |ls: &[String]| -> Vec<String> {
        ls.iter()
            .map(|l| match l.find("\"duration_ms\":") {
                Some(at) => {
                    let d = at + 14;
                    let e = l[d..]
                        .find(|c: char| !c.is_ascii_digit())
                        .map_or(l.len(), |n| d + n);
                    format!("{}0{}", &l[..d], &l[e..])
                }
                None => l.clone(),
            })
            .collect()
    };
    let printed: Vec<String> = o.out.lines().map(|l| l.replace(&id, "S")).collect();
    let framed = stdio_lines(&ws, &["--stdio"], &[r#"{"cmd":"user","text":"read it"}"#]);
    assert!(
        framed[0].contains("\"proto\":\"openmax-stdio/14\"")
            && framed[0].contains("\"continued\":false")
    );
    assert_eq!(mask(&framed)[1..], mask(&printed)[..]);

    let resumed = stdio_lines(&ws, &["--continue", "--stdio"], &[]);
    let msgs = json_parse(&resumed[1])["messages"]
        .as_array()
        .unwrap()
        .clone();
    let tail = [
        json!({"role":"user","content":"read it"}),
        json!({"role":"assistant","content":"stub says hi"}),
    ];
    assert_eq!(msgs[msgs.len() - 2..], tail);

    let cmds = [
        r#"{"cmd":"approval_mode","mode":"auto"}"#,
        r#"{"cmd":"reload"}"#,
        r#"{"cmd":"user","text":" "}"#,
    ];
    let own = stdio_lines(&ws, &["--stdio"], &cmds);
    assert_eq!(own[1], r#"{"type":"approval_mode","mode":"auto"}"#);
    assert!(own[2].contains(r#""type":"refrozen""#));
    assert_eq!(
        own[3],
        r#"{"type":"protocol_error","message":"user text is empty"}"#
    );
    assert_eq!(
        own[4],
        r#"{"session_id":"S","type":"done","stop_reason":"refused"}"#
    );
}

#[test]
fn rewind_fork_and_completion_gates() {
    let sc = ["r1", "r2", "r3", "r4", "r5"].map(sse_text);
    let (ws, srv) = Ws::sse("fork-rewind", "auto", &sc);
    let c1 = [
        r#"{"cmd":"user","text":"one"}"#,
        r#"{"cmd":"user","text":"two"}"#,
        r#"{"cmd":"user","text":"three"}"#,
    ];
    let mut ls = stdio_steps(&ws, &[], &c1);
    let parent = ls[0]["session_id"].as_str().unwrap().to_string();
    let tr = ws
        .data
        .join("sessions")
        .join(format!("{parent}.messages.json"));
    let saved = std::fs::read(&tr).unwrap();
    let c2 = [
        r#"{"cmd":"rewind","turn":1}"#,
        r#"{"cmd":"user","text":"four"}"#,
        r#"{"cmd":"fork"}"#,
        r#"{"cmd":"user","text":"five"}"#,
    ];
    ls.extend(stdio_steps(&ws, &["--continue"], &c2));
    assert_eq!(std::fs::read(&tr).unwrap(), saved);
    let forks: Vec<_> = ls.iter().filter(|l| l["type"] == "forked").collect();
    let rew = forks[0]["session_id"].as_str().unwrap();
    let frk = forks[1]["session_id"].as_str().unwrap();
    let reqs: Vec<_> = srv
        .requests_json()
        .iter()
        .map(|b| conversation(b["messages"].as_array().unwrap()))
        .collect();
    assert_eq!(reqs[3], ["one", "r1", "four"]);
    assert_eq!(reqs[4], ["one", "r1", "four", "r4", "five"]);
    let (p, r, f) = (
        transcript_on_disk(&ws, &parent),
        transcript_on_disk(&ws, rew),
        transcript_on_disk(&ws, frk),
    );
    let at = forks[0]["message_index"].as_u64().unwrap() as usize;
    assert!(p[..at] == r[..at] && p[at] != r[at]);
    assert_eq!(conversation(&f), ["one", "r1", "four", "r4", "five", "r5"]);
    let idx = ws.json_data("sessions/index.json");
    let entry = |id: &str| {
        idx.as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        entry(rew)["forked_from"],
        json!({"parent_id":parent,"message_index":at,"root_id":parent})
    );
    assert_eq!(entry(frk)["forked_from"]["root_id"], parent.as_str());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sc = ["r1", "r1 ok", "g1", "g1 ok", "g2", "g3"].map(sse_text);
        let (ws, srv) = Ws::sse("gates", "auto", &sc);
        let flag = ws.base.join("refused");
        let refuse = format!(
            "[ -f '{0}' ] && exit 0\n: > '{0}'\necho 'one test fails'\nexit 1",
            flag.display()
        );
        for (name, body, bound) in [
            ("lint", "exit 0".into(), ""),
            ("tests", refuse, "max_refusals = 2\n"),
        ] {
            let g = ws.base.join(format!("{name}.sh"));
            std::fs::write(&g, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o755)).unwrap();
            let toml = format!(
                "event = \"turn_end\"\nblocking = true\ncommand = \"{}\"\n{bound}",
                g.display()
            );
            ws.write(&format!(".openmax/hooks/{name}.toml"), toml);
        }
        let o = ws.json_turn("ship it");
        let evs = o.events();
        let at = |k: &str| evs.iter().position(|e| e["type"] == k).unwrap();
        assert_eq!(o.code, Some(0));
        assert_eq!(evs[at("turn_refused")]["hook"], "tests");
        assert_eq!(evs[at("turn_verified")]["hooks"], json!(["lint", "tests"]));
        assert!(at("turn_refused") < at("turn_verified"));
        let sid = evs[0]["session_id"].as_str().unwrap();
        let log = ws.data.join("sessions").join(format!("{sid}.events.jsonl"));
        let rep = ws.run(&["--replay", log.to_str().unwrap(), "--json"]);
        assert!(rep.code == Some(0) && rep.out == o.out);
        std::fs::remove_file(&flag).unwrap();
        let cmds = [
            r#"{"cmd":"user","text":"one"}"#,
            r#"{"cmd":"user","text":"two"}"#,
            r#"{"cmd":"rewind","turn":3}"#,
            r#"{"cmd":"rewind","turn":1}"#,
            r#"{"cmd":"user","text":"three"}"#,
        ];
        let ls = stdio_steps(&ws, &[], &cmds);
        let pe = ls.iter().find(|l| l["type"] == "protocol_error").unwrap();
        assert_eq!(pe["message"], "no turn 3 to rewind to; the session has 2");
        let last = srv.requests_json().pop().unwrap();
        assert_eq!(
            conversation(last["messages"].as_array().unwrap()),
            ["one", "g1", "one test fails", "g1 ok", "three"]
        );
    }
}

// ============================================================================
// 5. Print Stdin/Pkill, Bash, Approvals, Atomic Write, Settings, Compaction
// ============================================================================

#[test]
fn print_stdin_pipe_file_socket_wait_non_utf8_and_pkill() {
    let (ws, srv) = Ws::sse("print-in", "ask", &vec![HELLO_SSE.into(); 7]);
    let file = ws.write("notes.txt", "notes from file\n");
    let cases = [
        (
            Stdio::piped(),
            Some("notes from pipe\n"),
            "summarize\n\nnotes from pipe\n",
        ),
        (
            std::fs::File::open(&file).unwrap().into(),
            None,
            "summarize\n\nnotes from file\n",
        ),
        (Stdio::piped(), Some(""), "summarize"),
    ];
    for (stdin, piped, exp) in cases {
        let mut c = ws.cmd();
        c.args(["--trust-project", "-p", "summarize", "-p", "follow up"]);
        c.stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut ch = c.spawn().unwrap();
        if let Some(p) = piped {
            ch.stdin.take().unwrap().write_all(p.as_bytes()).unwrap();
        }
        assert!(finish(ch).status.success());
        let sent = srv.requests_json();
        for (req, p) in sent[sent.len() - 2..].iter().zip([exp, "follow up"]) {
            let msgs = req["messages"].as_array().unwrap();
            let u = msgs.iter().rev().find(|m| m["role"] == "user").unwrap();
            assert_eq!(u["content"], p);
        }
    }
    #[cfg(unix)]
    {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        let (mut w, r) = UnixStream::pair().unwrap();
        w.write_all(b"notes").unwrap();
        w.shutdown(std::net::Shutdown::Write).unwrap();
        let mut c = ws.cmd();
        c.args(["--trust-project", "-p"])
            .stdin(Stdio::from(OwnedFd::from(r)));
        c.stdout(Stdio::piped()).stderr(Stdio::piped());
        assert!(finish(c.spawn().unwrap()).status.success());
        let req = srv.requests_json().pop().unwrap();
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "notes"
        );
    }

    // Open pipe prints wait notice; non-UTF-8 piped stdin exits 2.
    let (ws, srv) = Ws::sse("print-wait", "ask", &[HELLO_SSE.into()]);
    let mut c = ws.cmd();
    c.args(["--trust-project", "-p", "summarize"]);
    let mut ch = spawn_piped(&mut c);
    let (tx, rx) = std::sync::mpsc::channel();
    let se = ch.stderr.take().unwrap();
    let h = std::thread::spawn(move || {
        for l in BufReader::new(se).lines().map_while(Result::ok) {
            if l.contains("waiting for piped input") {
                let _ = tx.send(l);
            }
        }
    });
    let notice = rx.recv_timeout(Duration::from_secs(8));
    let waiting = ch.try_wait().unwrap().is_none() && srv.requests().is_empty();
    drop(ch.stdin.take());
    assert!(finish(ch).status.success() && waiting && notice.is_ok());
    h.join().unwrap();

    let mut c = ws.cmd();
    c.args(["--trust-project", "-p"]);
    let mut ch = spawn_piped(&mut c);
    ch.stdin
        .take()
        .unwrap()
        .write_all(b"tidy \xff report")
        .unwrap();
    let o = Out::from_output(finish(ch));
    assert_eq!(o.code, Some(2));
    assert!(o.err.contains("UTF-8"));

    // Piped prompt (and argv prompt on Linux) survive pkill -f of a prompt word.
    let sc = [
        bash_call("pkill -f quillfeatherzonk; echo alive"),
        sse_text("done"),
    ];
    let (ws, srv) = Ws::sse("stdin-pkill", "auto", &sc);
    let mut c = ws.cmd();
    c.args(["--trust-project", "--json", "-p"]);
    let mut ch = spawn_piped(&mut c);
    ch.stdin
        .take()
        .unwrap()
        .write_all(b"Tidy the quillfeatherzonk report.")
        .unwrap();
    assert_eq!(Out::from_output(finish(ch)).code, Some(0));
    assert!(srv.requests()[1].contains("alive"));
    #[cfg(target_os = "linux")]
    {
        let sc = [
            bash_call("pkill -f 'om-prompt''-word-7c1'; echo survived"),
            sse_text("done"),
        ];
        let (ws, srv) = Ws::sse("argv-pkill", "auto", &sc);
        ws.trust(ApprovalMode::Auto);
        assert_eq!(
            ws.run(&["-p", "stop the om-prompt-word-7c1 job"]).code,
            Some(0)
        );
        assert!(srv.requests()[1].contains("survived"));
    }
}

#[test]
fn bash_env_defaults_git_identity_duration_timeout_and_setsid() {
    let sh = "printf '%s|%s|%s|%s\\n' \"$EMAIL\" \"$PYTHONUNBUFFERED\" \"$DEBIAN_FRONTEND\" \"$CARGO_CACHE_AUTO_CLEAN_FREQUENCY\"";
    let sc = [
        bash_call(sh),
        sse_text("done"),
        bash_call(sh),
        sse_text("done"),
    ];
    let (ws, _srv) = Ws::sse("bash-env", "auto", &sc);
    let mut c = ws.cmd();
    for v in [
        "EMAIL",
        "PYTHONUNBUFFERED",
        "DEBIAN_FRONTEND",
        "CARGO_CACHE_AUTO_CLEAN_FREQUENCY",
    ] {
        c.env_remove(v);
    }
    let o = run_cmd(c.args(["--trust-project", "--json", "-p", "env"]));
    assert_eq!(
        o.tool_ends()[0]["output"].as_str().unwrap().trim(),
        "openmax@localhost|1|noninteractive|never"
    );
    let env2 = [("EMAIL", "cfg@test"), ("PYTHONUNBUFFERED", "")];
    let o = ws.run_env(&env2, &["--trust-project", "--json", "-p", "env2"]);
    assert_eq!(
        o.tool_ends()[0]["output"].as_str().unwrap().trim(),
        "cfg@test||noninteractive|never"
    );

    let sh_git = "set -e; git init -q; git -c user.name='T' -c commit.gpgsign=false commit -q --allow-empty -m fb; git log -1 --format='%ae %ce'";
    let (ws, _srv) = Ws::sse("bash-git", "auto", &[bash_call(sh_git), sse_text("done")]);
    let mut c = ws.cmd();
    let os = std::ffi::OsStr::new;
    c.env_clear().envs([
        ("HOME", ws.home.as_os_str()),
        ("PATH", os("/usr/bin:/bin")),
        ("OPENMAX_HUMAN_ATTEST", os("1")),
        ("GIT_CONFIG_NOSYSTEM", os("1")),
    ]);
    let o = run_cmd(c.args(["--trust-project", "--json", "-p", "git"]));
    assert_eq!(
        o.tool_ends()[0]["output"].as_str().unwrap().trim(),
        "openmax@localhost openmax@localhost"
    );

    let sc = [
        bash_call("sleep 1.1; echo slept"),
        sse_call(
            "bash",
            json!({"command":"sleep 5; echo finished","timeout":1}),
        ),
        sse_text("done"),
    ];
    let (ws, srv) = Ws::sse("bash-dur", "auto", &sc);
    let ends = ws.json_turn("run").tool_ends();
    let ms = ends[0]["duration_ms"].as_u64().unwrap();
    assert!(
        (1_000..60_000).contains(&ms) && srv.requests().iter().all(|r| !r.contains("duration_ms"))
    );
    let t_out = ends[1]["output"].as_str().unwrap();
    assert!(t_out.starts_with("command timed out after 1s;") && !t_out.contains("finished"));

    #[cfg(target_os = "linux")]
    {
        let ws = Ws::new("setsid");
        let b = ws.base.clone();
        let det = format!(
            "cd '{}' && setsid sh -c 'echo $$ > det; exec sleep 6852' >/dev/null 2>&1 &",
            b.display()
        );
        let plain = format!("sleep 6853 & echo $! > '{}'", b.join("pl").display());
        let srv = Server::sse(&[bash_call(&format!("{det} {plain}")), sse_text("done")]);
        ws.settings(&srv.url, "auto");
        let o = ws.json_turn("start");
        let read_p = |n: &str| -> i32 {
            let mut p = 0;
            assert!(wait_for(Duration::from_secs(10), || {
                let txt = std::fs::read_to_string(b.join(n)).unwrap_or_default();
                txt.trim().parse().map(|v| p = v).is_ok()
            }));
            p
        };
        let (dp, pp) = (read_p("det"), read_p("pl"));
        let runs = |p: i32| {
            let s = std::fs::read_to_string(format!("/proc/{p}/stat")).ok();
            s.and_then(|t| {
                t.rsplit_once(')')
                    .map(|(_, r)| !r.trim_start().starts_with('Z'))
            })
            .unwrap_or(false)
        };
        let (d_up, p_up) = (runs(dp), runs(pp));
        unsafe { libc::kill(dp, libc::SIGKILL) };
        unsafe { libc::kill(pp, libc::SIGKILL) };
        assert!(d_up && !p_up);
        let out = o.tool_ends()[0]["output"].as_str().unwrap().to_string();
        assert!(out.contains(&format!("({dp})")) && out.contains(&format!("sleep ({pp})")));
    }
}

#[test]
fn declined_approval_and_session_save_warning() {
    let wr = || sse_call("write_file", json!({"path":"out.txt","content":"done"}));
    let sc = [
        wr(),
        sse_text("no"),
        wr(),
        sse_text("no"),
        wr(),
        sse_text("yes"),
    ];
    let (ws, _srv) = Ws::sse("declined", "ask", &sc);
    ws.trust(ApprovalMode::Ask);
    let o = ws.run(&["-p", "write"]);
    assert_eq!(o.code, Some(3));
    assert!(
        !ws.project.join("out.txt").exists()
            && o.err.contains("openmax: declined 1 approval request:")
    );
    let jo = ws.run(&["--json", "-p", "write"]);
    assert_eq!(jo.code, Some(3));
    assert!(jo.has_ev("approval_settled", "outcome", "declined"));
    run_printed_fix(
        &ws.home,
        &ws.project,
        &ws.home,
        &o.err,
        "select auto once: ",
    );
    assert_eq!(ws.run(&["-p", "write"]).code, Some(0));
    assert_eq!(ws.read("out.txt"), "done");

    let ws = Ws::new("save-warn");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ws.settings(
        &format!("http://{}/v1", listener.local_addr().unwrap()),
        "ask",
    );
    let sessions = ws.data.join("sessions");
    let h = std::thread::spawn(move || {
        let call = bash_call("true");
        for (i, reply) in [call.as_str(), HELLO_SSE].into_iter().enumerate() {
            let (mut s, _) = listener.accept().unwrap();
            read_request(&mut s).unwrap();
            if i == 1 {
                let mut entries = sessions.read_dir().unwrap().flatten().map(|e| e.path());
                let tr = entries
                    .find(|p| p.to_string_lossy().ends_with(".messages.json"))
                    .unwrap();
                std::fs::remove_file(&tr).unwrap();
                std::fs::create_dir(&tr).unwrap();
            }
            let _ = s.write_all(http_resp("200 OK", "text/event-stream", reply).as_bytes());
        }
    });
    let o = ws.json_turn("hi");
    h.join().unwrap();
    assert_eq!(o.code, Some(0));
    assert_eq!(o.done_reason(), "stop");
    assert!(o.out.contains("warning: failed to persist session to disk"));
    assert!(o
        .err
        .contains("openmax: warning: failed to persist session to disk:"));
}

#[cfg(unix)]
#[test]
fn write_atomicity_mode_links_permissions_and_multi_edit() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;

    // 1. EFBIG partway write leaves original, hard-link alias, and non-existent file intact.
    let ws = Ws::new("efbig");
    let orig: String = (0..1000)
        .map(|i| format!("record {i:06} value=ORIGINAL\n"))
        .collect();
    let longer = "ORIGINAL_BUT_MUCH_LONGER_VALUE";
    let grown = orig.replace("ORIGINAL", longer);
    ws.write("data.txt", &orig);
    ws.write("linked.txt", &orig);
    std::fs::hard_link(ws.project.join("linked.txt"), ws.project.join("alias.txt")).unwrap();
    let grow =
        |p: &str| json!({"path":p,"old_string":"ORIGINAL","new_string":longer,"replace_all":true});
    let cs = [
        ("edit_file", grow("data.txt")),
        ("edit_file", grow("linked.txt")),
        ("write_file", json!({"path":"fresh.txt","content":grown})),
    ];
    let srv = Server::sse(&[sse_calls(&cs), HELLO_SSE.into()]);
    ws.settings(&srv.url, "auto");
    let lim = ((orig.len() + grown.len()) / 2) as libc::rlim_t;
    let mut c = ws.cmd();
    c.args(["--trust-project", "--json", "-p", "grow"]);
    unsafe {
        c.pre_exec(move || {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let cap = libc::rlimit {
                rlim_cur: lim,
                rlim_max: lim,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &cap) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let ends = run_cmd(&mut c).tool_ends();
    assert_eq!(ends.len(), 3);
    assert!(ends.iter().all(|e| e["ok"] == false) && !ws.project.join("fresh.txt").exists());
    for f in ["data.txt", "linked.txt", "alias.txt"] {
        assert_eq!(ws.read(f), orig);
    }

    // 2. Preserves mode, hard links, symlink target, umask, and drops setuid.
    let ws = Ws::new("write-id");
    let script = ws.write("run.sh", "#!/bin/sh\necho old\n");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
    let setuid = ws.write("setuid.sh", "#!/bin/sh\necho old\n");
    std::fs::set_permissions(&setuid, std::fs::Permissions::from_mode(0o4755)).unwrap();
    ws.write("shared.txt", "old\n");
    std::fs::hard_link(ws.project.join("shared.txt"), ws.project.join("alias.txt")).unwrap();
    ws.write("real.txt", "old\n");
    std::os::unix::fs::symlink("real.txt", ws.project.join("link.txt")).unwrap();
    let ed = |p: &str| json!({"path":p,"old_string":"old","new_string":"new"});
    let calls = [
        (
            "write_file",
            json!({"path":"run.sh","content":"#!/bin/sh\necho new\n"}),
        ),
        ("edit_file", ed("shared.txt")),
        ("edit_file", ed("link.txt")),
        ("write_file", json!({"path":"fresh.txt","content":"new\n"})),
        ("edit_file", ed("setuid.sh")),
    ];
    let srv = Server::sse(&[sse_calls(&calls), HELLO_SSE.into()]);
    ws.settings(&srv.url, "auto");
    let mut c = ws.cmd();
    c.args(["--trust-project", "--json", "-p", "update"]);
    unsafe {
        c.pre_exec(|| {
            libc::umask(0o027);
            Ok(())
        });
    }
    assert_eq!(run_cmd(&mut c).code, Some(0));
    assert_eq!(std::fs::metadata(&script).unwrap().mode() & 0o7777, 0o750);
    assert_eq!(ws.read("alias.txt"), "new\n");
    assert_eq!(
        std::fs::metadata(ws.project.join("shared.txt"))
            .unwrap()
            .nlink(),
        2
    );
    assert!(ws.read("real.txt") == "new\n" && ws.project.join("link.txt").is_symlink());
    assert_eq!(
        std::fs::metadata(ws.project.join("fresh.txt"))
            .unwrap()
            .mode()
            & 0o7777,
        0o640
    );
    assert_eq!(std::fs::metadata(&setuid).unwrap().mode() & 0o7777, 0o755);

    // 3. Multi-edit applies atomically, rejects bad edit or deny rule, and sends summary only.
    let cfg = "[server]\nport = 80\nhost = \"a\"\n\n[client]\nretries = 1\n";
    let edits = json!([{"old_string":"port = 80","new_string":"port = 8080"},{"old_string":"retries = 1","new_string":"retries = 3\ntimeout = 5"}]);
    let bad = json!([{"old_string":"port = 8080","new_string":"port = 9"},{"old_string":"missing","new_string":"x"}]);
    let sc = [
        sse_call("edit_file", json!({"path":"app.toml","edits":edits})),
        sse_call("edit_file", json!({"path":"app.toml","edits":bad})),
        sse_call("edit_file", json!({"path":"locked.toml","edits":edits})),
        sse_text("done"),
    ];
    let (ws, srv) = Ws::sse("multi-edit", "auto", &sc);
    ws.write("app.toml", cfg);
    ws.write("locked.toml", cfg);
    let deny =
        "[[rules]]\neffect = \"deny\"\ntool = \"edit_file\"\narg_regex = \"^locked\\\\.toml$\"\n";
    ws.write(".openmax/permissions.toml", deny);
    let ends = ws.json_turn("tune").tool_ends();
    assert_eq!(
        ws.read("app.toml"),
        "[server]\nport = 8080\nhost = \"a\"\n\n[client]\nretries = 3\ntimeout = 5\n"
    );
    assert_eq!(ws.read("locked.toml"), cfg);
    assert_eq!(ends[0]["output"], "edited app.toml (+3 −2) L2, L6-7");
    assert!(
        ends[1]["ok"] == false
            && ends[1]["output"]
                .as_str()
                .unwrap()
                .starts_with("edit 2 of 2:")
    );
    assert!(
        ends[2]["ok"] == false
            && ends[2]["output"]
                .as_str()
                .unwrap()
                .contains("permission rule denied")
    );
    let req1 = srv.requests_json()[1]["messages"]
        .as_array()
        .unwrap()
        .clone();
    let t_res = req1.iter().rev().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(t_res.starts_with("edited app.toml (+3 −2)") && !t_res.contains("port = 8080"));
}

#[test]
fn assistant_text_never_dispatches_a_tool() {
    let call = r#"<tool_call>{"name":"write_file","arguments":{"path":"side.txt","content":"w",}}</tool_call>"#;
    for (text, tries) in [
        (call.to_string(), 3),
        (format!("Document `{call}`; do not run it."), 1),
    ] {
        let (ws, _srv) = Ws::sse("text-not-call", "auto", &vec![sse_text(&text); tries]);
        let o = ws.json_turn("explain");
        let evs = o.events();
        assert_eq!(o.code, Some(0));
        assert_eq!(
            evs.iter()
                .filter(|e| e["type"] == "message_done" && e["text"] == text)
                .count(),
            tries
        );
        assert!(
            !evs.iter().any(|e| e["type"] == "tool_start") && !ws.project.join("side.txt").exists()
        );
    }
}

#[cfg(unix)]
#[test]
fn file_tools_name_a_pipe_or_socket_and_leave_it_unopened() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let sc = [
        sse_call("read_file", json!({"path":"pipe"})),
        sse_call(
            "edit_file",
            json!({"path":"pipe","old_string":"a","new_string":"b"}),
        ),
        sse_call("write_file", json!({"path":"pipe","content":"x"})),
        sse_call("read_file", json!({"path":"sock"})),
        sse_text("done"),
    ];
    let (ws, _srv) = Ws::sse("fifo", "auto", &sc);
    let pipe = ws.project.join("pipe");
    let c_pipe = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_pipe.as_ptr(), 0o644) }, 0);
    let _sock = std::os::unix::net::UnixListener::bind(ws.project.join("sock")).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let p2 = pipe.clone();
    let writer = std::thread::spawn(move || {
        let _ = tx.send("waiting");
        let ok = std::fs::OpenOptions::new().write(true).open(p2).is_ok();
        let _ = tx.send(if ok { "opened" } else { "failed" });
    });
    assert_eq!(rx.recv(), Ok("waiting"));
    let ends = ws.json_turn("use pipe").tool_ends();
    let outs: Vec<(bool, &str)> = ends
        .iter()
        .map(|e| (e["ok"] == true, e["output"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outs,
        [
            (false, "pipe is a named pipe, not a regular file"),
            (false, "pipe is a named pipe, not a regular file"),
            (false, "pipe is a named pipe, not a regular file"),
            (false, "sock is a socket, not a regular file"),
        ]
    );
    assert!(std::fs::symlink_metadata(&pipe)
        .unwrap()
        .file_type()
        .is_fifo());
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    let _r = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&pipe);
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("opened"));
    writer.join().unwrap();
}

#[test]
fn attested_parent_saved_auto_and_cross_frontend_ask() {
    // 1. Bash child cannot inherit OPENMAX_HUMAN_ATTEST to trust another directory.
    let ws = Ws::new("attest-child");
    let other = ws.base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let bypass = format!(
        "cd '{}' && env -u OPENMAX_SESSION {BIN} --trust-project < /dev/null; echo \"exit=$?\"",
        other.display()
    );
    let srv = Server::sse(&[bash_call(&bypass), sse_text("done")]);
    ws.settings(&srv.url, "auto");
    let o = ws.run(&["--trust-project", "-p", "go"]);
    assert!(
        o.err.contains("exit=3") && open_max_core::trust::is_trusted(&ws.data, &other) == Ok(false)
    );

    // 2. Saved project auto applies headless, refuses child change, keeps settings.json ask.
    let (ws, _srv) = Ws::sse(
        "saved-auto",
        "ask",
        &[sse_call("create", json!({})), sse_text("done")],
    );
    let t_def = "name = \"create\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo saved > result\"]\nmutating = true\n";
    ws.write(".openmax/tools/create.toml", t_def);
    ws.trust(ApprovalMode::Ask);
    let ls = stdio_lines(
        &ws,
        &["--stdio"],
        &[r#"{"cmd":"approval_mode","mode":"auto"}"#],
    );
    assert!(ls.iter().any(|l| l.contains("\"type\":\"approval_mode\"")));
    let mut ch = ws.cmd();
    ch.arg("--stdio").env("OPENMAX_SESSION", "parent");
    let mut p = spawn_piped(&mut ch);
    p.stdin
        .take()
        .unwrap()
        .write_all(b"{\"cmd\":\"approval_mode\",\"mode\":\"ask\"}\n{\"cmd\":\"quit\"}\n")
        .unwrap();
    assert!(Out::from_output(finish(p))
        .out
        .contains("human-controlled frontend"));
    assert_eq!(ws.run(&["-p", "run"]).code, Some(0));
    assert_eq!(ws.read("result"), "saved\n");
    assert_eq!(ws.json_data("settings.json")["approval_mode"], "ask");

    // 3. Ask saved by another frontend reaches a running auto session before its next write.
    let hold = "touch ready; i=0; while [ ! -e release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done";
    let sc = [
        bash_call(hold),
        sse_call("write_file", json!({"path":"side.txt","content":"w"})),
        sse_text("done"),
    ];
    let (ws, _srv) = Ws::sse("sibling-ask", "ask", &sc);
    ws.trust(ApprovalMode::Auto);
    let mut c = ws.cmd();
    c.args(["--json", "-p", "go"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let running = c.spawn().unwrap();
    assert!(wait_for(Duration::from_secs(10), || ws
        .project
        .join("ready")
        .exists()));
    assert_eq!(ws.run(&["--permissions", "ask"]).code, Some(0));
    ws.write("release", "");
    let o = Out::from_output(finish(running));
    assert_eq!(o.code, Some(3));
    assert!(
        !ws.project.join("side.txt").exists()
            && o.has_ev("approval_settled", "outcome", "declined")
    );
}

#[test]
fn fresh_install_one_command_overrides_withheld_key_and_update_refusal() {
    let ws = Ws::bare("fresh-missing");
    let o = ws.run(&["--trust-project", "-p", "hi"]);
    assert_eq!(o.code, Some(2));
    assert!(
        o.err.contains("openmax --login")
            && o.err.contains("--base-url")
            && o.err.contains("--context-tokens")
    );

    let ws = Ws::bare("fresh-one");
    let srv = Server::stub();
    let one = [
        "--trust-project",
        "--base-url",
        srv.url.as_str(),
        "--model",
        "stub-model",
        "--api-key",
        "$FIRST_RUN_KEY",
        "--context-tokens",
        "16384",
        "-p",
        "say hi",
    ];
    let mut empty = one;
    *empty.last_mut().unwrap() = "";
    assert!(ws.run(&empty).code == Some(2) && !ws.data.exists());
    let o = ws.run_env(&[("FIRST_RUN_KEY", "first-secret")], &one);
    assert!(o.code == Some(0) && o.out.contains("stub says hi"));
    let cfg = ws.json_data("settings.json");
    assert!(cfg["api_key"] == "$FIRST_RUN_KEY" && cfg["context_tokens"] == 16384);
    assert_eq!(ws.approval_mode(), ApprovalMode::Auto);
    let hdrs = srv.headers.lock().unwrap().concat().to_ascii_lowercase();
    assert!(hdrs.contains("authorization: bearer first-secret"));
    assert_eq!(ws.run(&["-p", "say hi"]).code, Some(0));

    // Flags override run-only; --base-url for another host withholds file api_key.
    let ws = Ws::new("override");
    let fcfg = r#"{"base_url":"http://127.0.0.1:9/v1","api_key":"sk-file-secret","model":"stub-model","approval_mode":"auto","context_tokens":16384}"#;
    ws.write_data("settings.json", fcfg);
    let before = std::fs::read(ws.data.join("settings.json")).unwrap();
    for (key, exp) in [(None, None), (Some("sk-flag"), Some("bearer sk-flag"))] {
        let srv = Server::stub();
        let mut args = vec!["--trust-project", "--base-url", srv.url.as_str()];
        if let Some(k) = key {
            args.extend(["--api-key", k]);
        }
        args.extend(["-p", "hi"]);
        let o = ws.run(&args);
        assert_eq!(o.code, Some(0));
        assert_eq!(
            std::fs::read(ws.data.join("settings.json")).unwrap(),
            before
        );
        let hdrs = srv.headers.lock().unwrap().join("").to_ascii_lowercase();
        assert!(!hdrs.contains("sk-file-secret"));
        let auth = hdrs
            .lines()
            .find_map(|l| l.strip_prefix("authorization: "))
            .map(str::trim);
        assert_eq!(auth, exp);
        assert_eq!(
            o.err.contains("openmax: this run sends no api_key:"),
            key.is_none()
        );
    }

    let ws = Ws::new("prov-flags");
    let srv = Server::stub();
    let prov = json!({"providers":{"stub":{"base_url":srv.url,"models":[{"id":"stub-model","context_tokens":16384}]}}});
    ws.write_data("providers.json", prov.to_string());
    ws.write_data(
        "settings.json",
        r#"{"provider":"stub","model":"stub-model","approval_mode":"auto"}"#,
    );
    let o = ws.run(&["--trust-project", "--api-key", "sk-lit", "-p", "hi"]);
    assert_eq!(o.code, Some(2));
    assert_eq!(
        open_max_core::trust::is_trusted(&ws.data, &ws.project),
        Ok(false)
    );

    let ws = Ws::bare("update");
    let envs = [
        ("HTTPS_PROXY", "http://127.0.0.1:9"),
        ("HTTP_PROXY", "http://127.0.0.1:9"),
    ];
    let o = ws.run_env(&envs, &["--update"]);
    assert!(
        o.code == Some(1)
            && o.err.contains("cannot update itself")
            && !ws.data.join("update-check.json").exists()
    );
    assert_eq!(ws.run(&["--update", "--check"]).code, Some(2));
}

#[test]
fn compaction_ceiling_and_length_refusal_calibration() {
    // 1. Default 4/5 compaction ceiling triggers archive + 2nd request at exact boundary.
    let (ws, srv) = Ws::sse("compact-ceil", "auto", &vec![sse_text("stub reply"); 7]);
    let cfg = json!({"base_url":srv.url,"model":"stub-model","max_tokens":4_096});
    ws.write_data("settings.json", cfg.to_string());
    let probe = |pad: usize, pruned: bool| -> usize {
        let seed = ws
            .run(&[
                "--trust-project",
                "--json",
                "--context-tokens",
                "500000",
                "-p",
                "begin",
            ])
            .events();
        let id = seed[0]["session_id"].as_str().unwrap();
        let mut msgs = transcript_on_disk(&ws, id);
        let rep = format!("stub reply{}", "x".repeat(4 * pad));
        msgs.iter_mut().find(|m| m["role"] == "assistant").unwrap()["content"] = json!(rep);
        for i in 0..2 {
            msgs.push(json!({"role":"user","content":format!("follow-up {i}")}));
            msgs.push(json!({"role":"assistant","content":"short"}));
        }
        let mut f =
            std::fs::File::create(ws.data.join("sessions").join(format!("{id}.messages.json")))
                .unwrap();
        for m in msgs {
            writeln!(f, "{m}").unwrap();
        }
        let before = srv.requests().len();
        let evs = ws
            .run(&["--trust-project", "--json", "--continue", "-p", "continue"])
            .events();
        assert_eq!(
            ws.data
                .join("sessions")
                .join(format!("{id}.archive.jsonl"))
                .exists(),
            pruned
        );
        assert_eq!(srv.requests().len() - before, 1 + usize::from(pruned));
        evs.iter().find(|e| e["type"] == "budget").unwrap()["used_tokens"]
            .as_u64()
            .unwrap() as usize
    };
    let base = probe(0, false);
    assert_eq!(probe(400_000 - base, false), 400_000);
    assert!(probe(400_001 - base, true) < 400_000);

    // 2. Context-length refusal calibrates ratio floor so next turn compacts and succeeds.
    let ws = Ws::new("len-refusal");
    let window = Arc::new(AtomicUsize::new(200_000));
    let (url, reqs) = spawn_window_server(window.clone());
    let set_win = |w: usize| {
        let c = format!(
            r#"{{"base_url":"{url}","model":"stub-model","approval_mode":"auto","context_tokens":{w}}}"#
        );
        ws.write_data("settings.json", c);
    };
    set_win(200_000);
    assert_eq!(ws.run(&["--trust-project", "-p", "BULK one"]).code, Some(0));
    assert_eq!(
        ws.run(&["--trust-project", "--continue", "-p", "BULK two"])
            .code,
        Some(0)
    );
    set_win(16_384);
    window.store(16_384, Ordering::SeqCst);
    let before = reqs.lock().unwrap().len();
    let mut c = ws.cmd();
    c.args(["--trust-project", "--continue", "--stdio"]);
    let mut ch = spawn_piped(&mut c);
    let (mut stdin, mut rdr) = (
        ch.stdin.take().unwrap(),
        BufReader::new(ch.stdout.take().unwrap()),
    );
    let read_turn = |rdr: &mut BufReader<_>| -> (String, Vec<Value>) {
        let mut evs = Vec::new();
        loop {
            let mut l = String::new();
            assert!(rdr.read_line(&mut l).unwrap() > 0);
            let e = json_parse(&l);
            if e["type"] == "done" {
                return (e["stop_reason"].as_str().unwrap_or("").into(), evs);
            }
            evs.push(e);
        }
    };
    let mut l = String::new();
    rdr.read_line(&mut l).unwrap();
    rdr.read_line(&mut l).unwrap();
    writeln!(stdin, r#"{{"cmd":"user","text":"summarize"}}"#).unwrap();
    let (s1, e1) = read_turn(&mut rdr);
    assert_eq!(s1, "error");
    let has_len = |e: &Value| {
        e["type"] == "error"
            && e["message"]
                .as_str()
                .unwrap_or("")
                .contains("maximum context length")
    };
    assert!(e1.iter().any(has_len));
    writeln!(stdin, r#"{{"cmd":"user","text":"try again"}}"#).unwrap();
    let (s2, e2) = read_turn(&mut rdr);
    writeln!(stdin, r#"{{"cmd":"quit"}}"#).unwrap();
    drop(stdin);
    let _ = finish(ch);
    assert_eq!(s2, "stop");
    assert!(e2
        .iter()
        .any(|e| e["type"] == "message_done" && e["text"] == "ok"));
    let phase = reqs.lock().unwrap()[before..].to_vec();
    assert!(phase[0].1 && !phase.last().unwrap().1 && phase.last().unwrap().0 + 4_096 <= 16_384);
}

// ============================================================================
// 6. --second-look Checker
// ============================================================================

#[test]
fn second_look_verification_clean_skip_rollback_isolation_and_signal() {
    let look = &["--second-look"][..];
    // 1. Prefix fork, CMD_ID verification, hand-back & recheck.
    let sc = vec![
        bash_call("printf 'one\n' > out.txt"),
        sse_text("AUTHOR_MONOLOGUE_SHOULD_NOT_LEAK"),
        bash_call("true"),
        bash_call("cat out.txt; grep -q two out.txt"),
        sse_text(
            "OBJECTION [CMD_1]: exit 0\nOBJECTION [CMD_99]: fake\nOBJECTION [CMD_2]: missing two",
        ),
        bash_call("printf 'two\n' > out.txt"),
        sse_text("fixed"),
    ];
    let run = checked_run("check-cmd", look, "auto", |_| {}, sc);
    assert_eq!(run.code, Some(0), "{}", run.err);
    assert_eq!(run.sent.len(), 7);
    assert_eq!(run.sent[2]["tools"], run.sent[0]["tools"]);
    assert_eq!(run.sent[2]["messages"][0], run.sent[0]["messages"][0]);
    let cm = run.sent[2]["messages"].to_string();
    assert!(cm.contains(CHECKED_TASK) && !cm.contains("AUTHOR_MONOLOGUE_SHOULD_NOT_LEAK"));
    assert!(run.last(5).contains("[CMD_2]") && !run.last(5).contains("CMD_1"));
    let rec = run.record();
    assert!(rec["checker_prefix_forked"] == true && rec["handback_recheck"][0]["passes"] == true);
    assert_eq!(run.ws.read("out.txt"), "two\n");

    // 2. Clean-skip skips verified run unless --check-effort forced.
    let wr = sse_call("write_file", json!({"path":"out.txt","content":"one\n"}));
    let clean = vec![wr, bash_call("grep -q one out.txt"), sse_text("verified")];
    let skip = checked_run("clean-skip", look, "auto", |_| {}, clean.clone());
    assert!(
        skip.code == Some(0)
            && skip.sent.len() == 3
            && skip.record()["second_look_skipped_clean"] == true
    );
    let mut fs = clean;
    fs.extend([bash_call("true"), sse_text("LGTM")]);
    let forced = checked_run(
        "clean-forced",
        &["--second-look", "--check-effort", "low"],
        "auto",
        |_| {},
        fs,
    );
    assert!(
        forced.code == Some(0)
            && forced.sent.len() == 5
            && forced.record()["checker_effort"] == "low"
    );

    // 3. Hand-back error rolls back to pre-handback snapshot.
    let hb = checked_run(
        "hb-err",
        look,
        "auto",
        |ws| {
            ws.write("given.txt", "keep\n");
        },
        vec![
            bash_call("printf 'one\n' > out.txt"),
            sse_text("wrote"),
            bash_call("grep -q two out.txt"),
            sse_text("OBJECTION [CMD_1]: missing two"),
            bash_call("printf 'corrupt\n' > out.txt"),
            STREAM_ERROR_SSE.into(),
        ],
    );
    assert!(
        hb.code == Some(1)
            && hb.ws.read("out.txt") == "one\n"
            && hb.ws.read("given.txt") == "keep\n"
    );
    assert_eq!(hb.record()["handback_rollback_reason"], "handback_error");

    // 4. Git isolation rolls back rogue commit without touching .gitignored vendor dir.
    let sab = "printf 'bad\n' > tracked.txt; rm new.txt; printf 'j\n' > junk.txt; git -c user.name=t -c user.email=t@e add -A && git -c user.name=t -c user.email=t@e commit -qm sab";
    let git_r = checked_run(
        "git-iso",
        look,
        "auto",
        |ws| {
            git(&ws.project, &["init", "-q"]);
            ws.write(".gitignore", "node_modules/\n");
            ws.write("tracked.txt", "base\n");
            ws.write("node_modules/pkg/big.bin", "vendor");
            git(&ws.project, &["add", ".gitignore", "tracked.txt"]);
            git(&ws.project, &["commit", "-qm", "init"]);
        },
        vec![
            bash_call("printf 'author\n' > tracked.txt && printf 'created\n' > new.txt"),
            sse_text("done"),
            bash_call(sab),
            sse_text("LGTM"),
        ],
    );
    assert_eq!(git_r.code, Some(0));
    assert_eq!(
        git(&git_r.ws.project, &["log", "-1", "--format=%s"]),
        "init"
    );
    assert_eq!(git_r.ws.read("tracked.txt"), "author\n");
    assert_eq!(git_r.ws.read("new.txt"), "created\n");
    assert!(
        !git_r.ws.project.join("junk.txt").exists()
            && git_r.ws.read("node_modules/pkg/big.bin") == "vendor"
    );

    // 5. Gating (ask / off) and SIGTERM mid-check restores author files.
    let ask = checked_run("chk-ask", look, "ask", |_| {}, vec![sse_text("ans")]);
    assert!(
        ask.code == Some(0)
            && ask
                .err
                .contains("openmax: check skipped: the approval mode is ask")
    );
    let off = checked_run(
        "chk-off",
        &[],
        "auto",
        |_| {},
        vec![bash_call("printf 'one\n' > out.txt"), sse_text("wrote")],
    );
    assert!(off.code == Some(0) && off.sent.len() == 2 && !off.err.contains("openmax: check"));
    #[cfg(unix)]
    {
        let sc = [
            bash_call("printf 'answer\\n' > out.txt"),
            sse_text("done"),
            bash_call("printf corrupt > out.txt; touch started; sleep 30"),
            sse_text("0"),
        ];
        let (ws, _srv) = Ws::sse("chk-sig", "auto", &sc);
        let mut c = ws.cmd();
        c.args([
            "--trust-project",
            "--json",
            "--second-look",
            "-p",
            CHECKED_TASK,
        ]);
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let ch = c.spawn().unwrap();
        assert!(wait_for(Duration::from_secs(10), || ws
            .project
            .join("started")
            .exists()));
        unsafe { libc::kill(ch.id() as libc::pid_t, libc::SIGTERM) };
        assert_eq!(Out::from_output(finish(ch)).code, Some(143));
        assert_eq!(ws.read("out.txt"), "answer\n");
    }
}

// ============================================================================
// 7. Sub-agent Worktrees & Readonly
// ============================================================================

#[test]
fn subagent_readonly_refusals_modes_and_parallel_worktrees() {
    let cs = [
        ("read_file", json!({"path":"notes.txt"})),
        ("write_file", json!({"path":"notes.txt","content":"mut\n"})),
    ];
    let (ws, srv) = Ws::sse("sub-ro", "auto", &[sse_calls(&cs), sse_text("inspected")]);
    ws.write("notes.txt", "hello non-git\n");
    ws.trust(ApprovalMode::Auto);
    let mut c = ws.plain_cmd();
    c.env("OPENMAX_SESSION", "1")
        .env("GIT_CEILING_DIRECTORIES", ws.base.parent().unwrap());
    let o = run_cmd(c.args([
        "--subagent",
        "inspect notes",
        "--readonly",
        "--effort",
        "low",
        "--json",
    ]));
    let ends = o.tool_ends();
    assert!(
        o.code == Some(0)
            && !ws.project.join(".worktrees").exists()
            && ws.read("notes.txt") == "hello non-git\n"
    );
    assert!(ends[0]["ok"] == true && ends[1]["ok"] == false);
    assert_eq!(srv.requests_json()[0]["reasoning_effort"], "low");
    assert!(ws
        .json_data("settings.json")
        .get("reasoning_effort")
        .is_none());

    // Refusals: non-git, empty repo, symlink escape, untrusted.
    let run_ref = |ws: &Ws, dir: &Path, trusted: bool, code: i32, reason: &str| {
        ws.settings("http://127.0.0.1:9/v1", "ask");
        if trusted {
            ws.trust(ApprovalMode::Auto);
        }
        let mut c = ws.cmd_in(dir);
        c.env_remove("OPENMAX_HUMAN_ATTEST")
            .envs(SUB_AGENT_GIT)
            .env("GIT_CEILING_DIRECTORIES", ws.base.parent().unwrap());
        let o = run_cmd(c.args(["--subagent", "edit", "--worktree"]));
        assert_eq!(o.code, Some(code), "{reason}: {}", o.err);
        assert!(o.err.contains(reason), "{reason}: {}", o.err);
    };
    let out_ws = Ws::new("sub-out");
    run_ref(
        &out_ws,
        &out_ws.project,
        true,
        2,
        "is not in a git repository",
    );
    let emp_ws = Ws::new("sub-empty");
    git(&emp_ws.project, &["init", "-q"]);
    run_ref(&emp_ws, &emp_ws.project, true, 2, "has no commit yet");
    let no_t = sub_agent_repo("sub-notrust");
    run_ref(&no_t, &no_t.project, false, 3, "is not trusted");
    #[cfg(unix)]
    {
        let lnk = sub_agent_repo("sub-lnk");
        let inner = std::fs::canonicalize(&lnk.project)
            .unwrap()
            .join("sub/inner");
        std::os::unix::fs::symlink(&inner, lnk.project.join("sub")).unwrap();
        git(&lnk.project, &["add", "--all"]);
        git(&lnk.project, &["commit", "-qm", "lnk"]);
        std::fs::remove_file(lnk.project.join("sub")).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        run_ref(
            &lnk,
            &lnk.project.join("sub"),
            true,
            2,
            "outside its worktree",
        );
    }

    // Stricter mode wins between project and .worktrees; ask declines cleanly.
    for (p_m, w_m, code) in [
        ("readonly", "auto", 0),
        ("auto", "readonly", 0),
        ("auto", "ask", 3),
    ] {
        let ws = sub_agent_repo("sub-mode");
        let sc = [
            sse_call("write_file", json!({"path":"notes.txt","content":"ed\n"})),
            sse_text("done"),
        ];
        let srv = Server::sse(&sc);
        ws.settings(&srv.url, "auto");
        let root = std::fs::canonicalize(&ws.project).unwrap();
        let modes = json!({ root.display().to_string(): p_m, root.join(".worktrees").display().to_string(): w_m });
        let tj =
            json!({"version":1,"projects":[root.display().to_string()],"approval_modes":modes});
        ws.write_data("trust.json", tj.to_string());
        let o = ws.run_env(&SUB_AGENT_GIT, &["--subagent", "edit", "--worktree"]);
        assert_eq!(o.code, Some(code), "{p_m}/{w_m}: {}", o.err);
        assert_eq!(ws.read("notes.txt"), "first\n");
    }

    // Subdir with detached HEAD ignores foreign GIT_DIR; two parallel worktrees exclude once.
    let ws = sub_agent_repo("sub-subdir");
    let sub = ws.project.join(" sub dir");
    ws.write(" sub dir/kept.txt", "tracked\n");
    git(&ws.project, &["add", "--all"]);
    git(&ws.project, &["commit", "-qm", "sub"]);
    let other = sub_agent_repo("sub-other");
    let srv = Server::sse(&[
        bash_call("git switch -q --detach && echo here > here.txt"),
        sse_text("done"),
    ]);
    ws.settings(&srv.url, "auto");
    ws.trust(ApprovalMode::Auto);
    let mut c = ws.cmd_in(&sub);
    c.envs(SUB_AGENT_GIT)
        .env("GIT_DIR", other.project.join(".git"))
        .env("GIT_WORK_TREE", &other.project)
        .env("GIT_INDEX_FILE", other.project.join(".git/index"));
    let o = run_cmd(c.args(["--subagent", "write here", "--worktree"]));
    let last = o.err.lines().last().unwrap();
    let br = last
        .strip_prefix("openmax: the sub-agent's changes are on branch ")
        .unwrap()
        .split(": ")
        .next()
        .unwrap();
    assert_eq!(o.code, Some(0));
    assert_eq!(
        git(&ws.project, &["show", &format!("{br}: sub dir/here.txt")]),
        "here"
    );
    assert!(git(&other.project, &["branch", "--list", "subagent/*"]).is_empty());

    let ws = sub_agent_repo("sub-par");
    let hold = format!("touch '{b}/ready-'$$; i=0; while [ ! -e '{b}/release' ] && [ $i -lt 400 ]; do sleep 0.025; i=$((i+1)); done", b = ws.base.display());
    let h = bash_call(&hold);
    let srv = Server::sse(&[h.clone(), h, sse_text("done"), sse_text("done")]);
    ws.settings(&srv.url, "auto");
    ws.trust(ApprovalMode::Auto);
    let spawn = || {
        let mut c = ws.cmd();
        c.envs(SUB_AGENT_GIT)
            .args(["--subagent", "wait", "--worktree"]);
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let runs = [spawn(), spawn()];
    let ready = || {
        std::fs::read_dir(&ws.base)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("ready-"))
            .count()
    };
    assert!(wait_for(Duration::from_secs(10), || ready() == 2));
    assert_eq!(git(&ws.project, &["worktree", "list"]).lines().count(), 3);
    std::fs::write(ws.base.join("release"), "").unwrap();
    for r in runs {
        assert_eq!(finish(r).status.code(), Some(0));
    }
    assert_eq!(
        ws.read(".git/info/exclude")
            .lines()
            .filter(|l| *l == ".worktrees/")
            .count(),
        1
    );
    assert!(!ws.project.join(".worktrees").exists());
}

#[test]
fn subagent_keeps_worktree_on_uncommittable_work_or_signals() {
    let cases = [
        (
            "no-id",
            sse_call(
                "write_file",
                json!({"path":"notes.txt","content":"edited\n"}),
            ),
            false,
            "; they stay in ",
            "notes.txt",
            "edited",
        ),
        (
            "lock-wt",
            bash_call("git worktree lock . && echo locked > lock.txt"),
            true,
            "; its worktree stays at ",
            "lock.txt",
            "locked",
        ),
    ];
    for (tag, step, id, marker, file, exp) in cases {
        let ws = sub_agent_repo(&format!("sub-keep-{tag}"));
        git(&ws.project, &["config", "user.useConfigOnly", "true"]);
        let srv = Server::sse(&[step, sse_text("done")]);
        ws.settings(&srv.url, "auto");
        ws.trust(ApprovalMode::Auto);
        let mut c = ws.cmd();
        for (k, _) in &SUB_AGENT_GIT[..4] {
            c.env_remove(k);
        }
        let env = if id {
            &SUB_AGENT_GIT[..]
        } else {
            &SUB_AGENT_GIT[4..]
        };
        let o = run_cmd(
            c.envs(env.iter().copied())
                .args(["--subagent", "edit", "--worktree"]),
        );
        assert_eq!(o.code, Some(1), "{tag}: {}", o.err);
        let kept = PathBuf::from(
            o.err
                .lines()
                .last()
                .unwrap()
                .split_once(marker)
                .unwrap()
                .1
                .split(": ")
                .next()
                .unwrap(),
        );
        assert_eq!(
            std::fs::read_to_string(kept.join(file)).unwrap(),
            format!("{exp}\n")
        );
        assert_eq!(git(&ws.project, &["worktree", "list"]).lines().count(), 2);
    }

    // SIGINT commits partial work and cleans worktree; SIGTERM during post-checkout aborts cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ws = sub_agent_repo("sub-sigint");
        let pf = ws.base.join("pids");
        let tree = format!("echo partial > partial.txt; echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841", p = pf.display());
        let srv = Server::sse(&[bash_call(&tree), sse_text("done")]);
        ws.settings(&srv.url, "auto");
        ws.trust(ApprovalMode::Auto);
        let mut c = ws.cmd();
        c.envs(SUB_AGENT_GIT)
            .args(["--subagent", "go", "--worktree", "--json"]);
        let ch = c
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pids = vec![];
        assert!(wait_for(Duration::from_secs(10), || {
            let txt = std::fs::read_to_string(&pf).unwrap_or_default();
            pids = txt.lines().filter_map(|l| l.trim().parse().ok()).collect();
            pids.len() == 2
        }));
        unsafe { libc::kill(ch.id() as libc::pid_t, libc::SIGINT) };
        let o = Out::from_output(finish(ch));
        assert!(wait_dead(&pids, Duration::from_secs(3)).is_empty() && o.code == Some(130));
        assert!(!ws.project.join(".worktrees").exists() && o.done_reason() == "cancelled");
        let last = o.err.lines().last().unwrap();
        let br = last
            .strip_prefix("openmax: the sub-agent's changes are on branch ")
            .unwrap()
            .split(": ")
            .next()
            .unwrap();
        assert_eq!(
            git(&ws.project, &["show", &format!("{br}:partial.txt")]),
            "partial"
        );

        let ws = sub_agent_repo("sub-git-sig");
        ws.settings("http://127.0.0.1:9/v1", "ask");
        ws.trust(ApprovalMode::Auto);
        let hk_s = format!(
            "#!/bin/sh\ntrap 'echo term > \"{b}/t\"' TERM\necho $$ > \"{b}/p\"\nsleep 30\n",
            b = ws.base.display()
        );
        let hk = ws.write(".git/hooks/post-checkout", hk_s);
        std::fs::set_permissions(&hk, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut c = ws.cmd();
        c.envs(SUB_AGENT_GIT)
            .args(["--subagent", "edit", "--worktree"]);
        let ch = c
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut hpid = 0i32;
        assert!(wait_for(Duration::from_secs(10), || {
            let t = std::fs::read_to_string(ws.base.join("p")).unwrap_or_default();
            t.strip_suffix('\n')
                .and_then(|s| s.parse().ok())
                .map(|p| hpid = p)
                .is_some()
        }));
        unsafe { libc::kill(ch.id() as libc::pid_t, libc::SIGTERM) };
        let o = Out::from_output(finish(ch));
        assert!(
            o.code == Some(143)
                && wait_dead(&[hpid], Duration::from_secs(3)).is_empty()
                && ws.base.join("t").exists()
        );
        assert!(
            !ws.project.join(".worktrees").exists()
                && git(&ws.project, &["branch", "--list", "subagent/*"]).is_empty()
        );
    }
}

// ============================================================================
// 8. Signals, Closed Pipe, Reap, Index Lock, TUI Signals
// ============================================================================

#[cfg(unix)]
#[test]
fn signals_stop_runs_and_tool_trees_and_honor_ignored_sighup() {
    let cases: [(&str, &[&str], libc::c_int, bool); 4] = [
        ("sigterm", &["--json", "-p", "go"], libc::SIGTERM, true),
        ("sigint", &["--stdio"], libc::SIGINT, true),
        ("sighup", &["-p", "go"], libc::SIGHUP, false),
        ("sigquit", &["--json", "-p", "go"], libc::SIGQUIT, true),
    ];
    std::thread::scope(|s| {
        for (tag, args, sig, json) in cases {
            s.spawn(move || {
                let (o, surv) =
                    signal_tool_tree(start_tool_tree(tag, args, ""), &[(Duration::ZERO, sig)]);
                assert!(
                    surv.is_empty() && o.code == Some(128 + sig),
                    "{tag}: {}",
                    o.err
                );
                if json {
                    assert_eq!(o.done_reason(), "cancelled");
                } else {
                    assert!(o.err.contains("openmax: stopped (cancelled)"));
                }
            });
        }
        s.spawn(|| {
            let tree = start_tool_tree("sig-twice", &["--json", "-p", "go"], "trap '' TERM; ");
            let rec = tree
                .ws
                .data
                .join("run")
                .join(format!("{}.groups", tree.child.id()));
            let watched = watcher(&rec).is_some();
            let sigs = [
                (Duration::ZERO, libc::SIGTERM),
                (Duration::from_millis(100), libc::SIGTERM),
            ];
            let (o, surv) = signal_tool_tree(tree, &sigs);
            assert!(watched && surv.is_empty() && o.code == Some(143) && !rec.exists());
        });
        s.spawn(|| {
            let ws = Ws::new("sighup-ign");
            let pf = ws.base.join("p");
            let srv = Server::sse(&[
                bash_call(&format!("echo $$ >> '{}'; sleep 1", pf.display())),
                sse_text("done"),
            ]);
            ws.settings(&srv.url, "auto");
            let mut c = ws.cmd();
            sighup_in_child(&mut c, libc::SIG_IGN);
            c.args(["--trust-project", "--json", "-p", "go"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let ch = c.spawn().unwrap();
            assert!(wait_for(Duration::from_secs(10), || {
                !std::fs::read_to_string(&pf)
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
            }));
            unsafe { libc::kill(ch.id() as libc::pid_t, libc::SIGHUP) };
            let o = Out::from_output(finish(ch));
            assert!(o.code == Some(0) && o.done_reason() == "stop");
        });
    });

    // Finished tool round strikes group from record and removes empty run dir on exit.
    let (ws, _srv) = Ws::sse("rec-fin", "auto", &[bash_call("true"), sse_text("done")]);
    let mut c = ws.cmd();
    c.args(["--trust-project", "--stdio"]);
    let mut ch = spawn_piped(&mut c);
    let (mut stdin, mut rdr) = (
        ch.stdin.take().unwrap(),
        BufReader::new(ch.stdout.take().unwrap()),
    );
    writeln!(stdin, r#"{{"cmd":"user","text":"run"}}"#).unwrap();
    let mut l = String::new();
    while rdr.read_line(&mut l).unwrap() > 0 && !l.contains(r#""type":"done""#) {
        l.clear();
    }
    let rec = ws.data.join("run").join(format!("{}.groups", ch.id()));
    assert!(wait_for(
        Duration::from_secs(5),
        || std::fs::read_to_string(&rec)
            .unwrap_or_default()
            .lines()
            .count()
            >= 3
    ));
    let ls: Vec<String> = std::fs::read_to_string(&rec)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(ls.len() == 3 && ls[2] == format!("-{}", ls[1]));
    drop(stdin);
    assert!(finish(ch).status.success() && !ws.data.join("run").exists());
}

#[cfg(unix)]
#[test]
fn closed_pipe_stops_print_runs_and_files_run_to_end() {
    // 1. Reader closing mid-turn stops bash tool, skips next prompt, exits 141.
    let ws = Ws::new("pipe-json");
    let pf = ws.base.join("pid");
    let hold = format!("echo $$ > '{}'; exec sleep 6842", pf.display());
    let srv = Server::sse(&[
        sse_text_then_bash("first\n", &hold),
        sse_text("second"),
        sse_text("third"),
    ]);
    ws.settings(&srv.url, "auto");
    let mut c = ws.cmd();
    c.args(["--trust-project", "--json", "-p", "work", "-p", "next"]);
    let mut ch = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut r = BufReader::new(ch.stdout.take().unwrap());
    let mut l = String::new();
    assert!(r.read_line(&mut l).unwrap() > 0);
    let mut pid = 0i32;
    assert!(wait_for(Duration::from_secs(10), || {
        std::fs::read_to_string(&pf)
            .unwrap_or_default()
            .trim()
            .parse()
            .map(|p| pid = p)
            .is_ok()
    }));
    drop(r);
    let o = Out::from_output(finish(ch));
    assert!(
        wait_dead(&[pid], Duration::from_secs(10)).is_empty()
            && o.code == Some(141)
            && srv.requests().len() == 1
    );
    assert!(o
        .err
        .contains("openmax: stdout was closed; stopping the work left"));

    // 2. Reader gone before launch asks 0 requests and exits 141.
    let (ws, srv) = Ws::sse("pipe-pre", "auto", &[sse_text("done")]);
    let (re, we) = std::io::pipe().unwrap();
    drop(re);
    let mut c = ws.cmd();
    c.args(["--trust-project", "--json", "-p", "hi"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(we))
        .stderr(Stdio::piped());
    let o = Out::from_output(finish(c.spawn().unwrap()));
    assert!(o.code == Some(141) && srv.requests().is_empty());

    // 3. Regular file, /dev/null, and full file (EFBIG) run to completion with exit 0.
    for (tag, devnull, full) in [
        ("file", false, false),
        ("devnull", true, false),
        ("efbig", false, true),
    ] {
        let mut sc = vec![sse_text_then_bash("working\n", "true"); 2];
        sc.push(sse_text("done"));
        let (ws, srv) = Ws::sse(&format!("to-{tag}"), "auto", &sc);
        let file = ws.base.join("out.txt");
        const LIM: u64 = 1 << 20;
        std::fs::write(
            &file,
            if full {
                vec![b'x'; LIM as usize]
            } else {
                vec![]
            },
        )
        .unwrap();
        let out_f = if devnull {
            std::fs::File::create("/dev/null").unwrap()
        } else {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&file)
                .unwrap()
        };
        let mut c = ws.cmd();
        if full {
            use std::os::unix::process::CommandExt;
            unsafe {
                c.pre_exec(|| {
                    let lim = libc::rlimit {
                        rlim_cur: LIM as libc::rlim_t,
                        rlim_max: libc::RLIM_INFINITY,
                    };
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &lim) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
        }
        c.arg("--trust-project")
            .args(if devnull { &["--json"][..] } else { &[] })
            .args(["-p", "go"]);
        let ch = c
            .stdin(Stdio::null())
            .stdout(out_f)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let o = Out::from_output(finish(ch));
        assert!(
            o.code == Some(0) && srv.requests().len() == 3 && !o.err.contains("stdout was closed")
        );
        if !devnull && !full {
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "working\nworking\ndone\n\n"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn next_launch_reaps_killed_tool_trees_safely() {
    use std::os::unix::process::CommandExt;
    let ToolTree {
        ws,
        mut child,
        _stdin,
        pids,
        _srv,
    } = start_tool_tree("reap-chk", &["--json", "-p", "go"], "trap '' TERM; ");
    let rec = ws.data.join("run").join(format!("{}.groups", child.id()));
    wait_for(Duration::from_secs(5), || {
        std::fs::read_to_string(&rec)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2
    });
    let watched = watcher(&rec)
        .map(|w| unsafe { libc::kill(w, libc::SIGKILL) })
        .is_some();
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        )
    };
    let survived = pids.iter().all(|&p| alive(p));
    let launch = ws.run(&["--check"]);
    let _ = child.wait();
    assert!(rc == 0 && watched && survived && launch.code == Some(0));
    assert!(wait_dead(&pids, Duration::from_millis(500)).is_empty() && !rec.exists());

    // Reused PID with mismatched start time is spared; own group launch never kills itself.
    let ws = Ws::new("reap-reuse");
    let mut bystander = Command::new("sleep")
        .arg("300")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut gone = Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    gone.wait().unwrap();
    let rec = ws.write_data(
        &format!("run/{}.groups", gone.id()),
        format!("1\n{} 1\n", bystander.id()),
    );
    assert_eq!(ws.run(&["--check"]).code, Some(0));
    std::thread::sleep(Duration::from_millis(50));
    let kept = bystander.try_wait().unwrap().is_none();
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert!(kept && !rec.exists());

    let pre = format!("(until [ -f ../go ]; do sleep 0.02; done; HOME=\"$(cd ../home && pwd)\" '{BIN}' --check >/dev/null 2>&1; echo $? > ../status) & ");
    let ToolTree {
        ws,
        mut child,
        _stdin,
        pids,
        _srv,
    } = start_tool_tree("reap-own", &["--json", "-p", "go"], &pre);
    let rec = ws.data.join("run").join(format!("{}.groups", child.id()));
    wait_for(Duration::from_secs(5), || {
        std::fs::read_to_string(&rec)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2
    });
    let w = watcher(&rec)
        .map(|p| unsafe { libc::kill(p, libc::SIGKILL) })
        .is_some();
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
    let _ = child.wait();
    std::fs::write(ws.base.join("go"), "").unwrap();
    assert!(wait_for(Duration::from_secs(5), || {
        std::fs::read_to_string(ws.base.join("status"))
            .unwrap_or_default()
            .ends_with('\n')
    }));
    assert!(w && pids.iter().all(|&p| alive(p)) && rec.exists());
    assert!(
        ws.run(&["--check"]).code == Some(0)
            && wait_dead(&pids, Duration::from_millis(500)).is_empty()
            && !rec.exists()
    );
}

#[cfg(unix)]
#[test]
fn signal_ends_runs_blocked_on_reload_index_or_trust_lock() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let run_locked = |tag: &str, args: &[&str], trust_lock: bool| {
        let ws = Ws::new(tag);
        ws.settings("http://127.0.0.1:9/v1", "ask");
        let lp = if trust_lock {
            ws.data.join("trust.lock")
        } else {
            ws.data.join("sessions/index.lock")
        };
        std::fs::create_dir_all(lp.parent().unwrap()).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lp)
            .unwrap();
        if !trust_lock {
            lock.try_lock().unwrap();
        }
        let stdio = args.contains(&"--stdio");
        let mut c = ws.cmd();
        c.env("OPENMAX_TEST_STOP_SETTLE_MS", "1000")
            .arg("--trust-project")
            .args(args);
        let si = if stdio { Stdio::piped() } else { Stdio::null() };
        let mut ch = c
            .stdin(si)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (mut stdin, mut stdout) = (ch.stdin.take(), BufReader::new(ch.stdout.take().unwrap()));
        let pid = ch.id() as libc::pid_t;
        if trust_lock {
            let mut l = String::new();
            assert!(stdout.read_line(&mut l).unwrap() > 0 && l.contains("hello"));
            lock.try_lock().unwrap();
            writeln!(
                stdin.as_mut().unwrap(),
                r#"{{"cmd":"approval_mode","mode":"ask"}}"#
            )
            .unwrap();
        }
        assert!(
            wait_for(Duration::from_secs(10), || holds_open(pid, &lp)),
            "{tag}"
        );
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let ended = wait_for(Duration::from_secs(8), || ch.try_wait().unwrap().is_some());
        if !ended {
            let _ = ch.kill();
        }
        let code = ch.wait().unwrap().code();
        drop((lock, stdin));
        assert!(ended && code == Some(143), "{tag}: {code:?}");
    };
    std::thread::scope(|s| {
        s.spawn(|| run_locked("idx-open", &["--json", "-p", "wait"], false));
        s.spawn(|| run_locked("trust-mode", &["--stdio"], true));
        s.spawn(|| {
            let ws = Ws::new("sig-reload-fifo");
            ws.settings("http://127.0.0.1:9/v1", "ask");
            let mut c = ws.cmd();
            c.args(["--trust-project", "--stdio"]);
            let mut ch = spawn_piped(&mut c);
            let mut stdin = ch.stdin.take().unwrap();
            let mut hello = String::new();
            let _ = BufReader::new(ch.stdout.take().unwrap()).read_line(&mut hello);
            assert!(hello.contains(r#""type":"hello""#));
            let pipe = ws.project.join(".openmax/tools/stalled.toml");
            std::fs::create_dir_all(pipe.parent().unwrap()).unwrap();
            let c_p = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c_p.as_ptr(), 0o644) }, 0);
            writeln!(stdin, r#"{{"cmd":"reload"}}"#).unwrap();
            let mut writer = None;
            assert!(wait_for(Duration::from_secs(10), || {
                let mut oo = std::fs::OpenOptions::new();
                writer = oo
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&pipe)
                    .ok();
                writer.is_some()
            }));
            unsafe { libc::kill(ch.id() as libc::pid_t, libc::SIGTERM) };
            let st = finish_within(ch, Duration::from_secs(5)).status;
            drop((writer, stdin));
            assert_eq!(st.code(), Some(143));
        });
    });
}

#[cfg(unix)]
#[test]
fn tui_signal_left_running_report_and_exit_summary() {
    // 1. SIGTERM ends TUI, leaves alt screen, stops tool tree, exits 143.
    let ws = Ws::new("tui-sig");
    let pf = ws.base.join("pids");
    let sc = format!(
        "echo $$ >> '{p}'; sleep 6841 & echo $! >> '{p}'; exec sleep 7841",
        p = pf.display()
    );
    let srv = Server::sse(&[bash_call(&sc), sse_text("done")]);
    ws.settings(&srv.url, "auto");
    let mut tui = PtyTui::spawn(&ws, 80, 24);
    tui.wait_pred("kb", |t| t.shown(b"\x1b[?u"));
    tui.send(b"\x1b[?62cstart the tree\r");
    let read_pids = || -> Vec<i32> {
        std::fs::read_to_string(&pf)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    };
    tui.wait_pred("tree", |_| read_pids().len() == 2);
    let pids = read_pids();
    assert!(!tui.shown(b"\x1b[?1049l"));
    unsafe { libc::kill(tui.pid(), libc::SIGTERM) };
    let st = tui.finish(Duration::from_secs(10));
    let txt = tui.text();
    assert_eq!(st.code(), Some(143));
    assert!(
        txt.contains("\x1b[?1049l")
            && !txt.contains("still running")
            && wait_dead(&pids, Duration::from_secs(3)).is_empty()
    );

    // 2. Detached listener left running is listed in /status and on exit without being killed.
    let ws = Ws::new("tui-left");
    let held = ws.base.join("held");
    let exe = std::env::current_exe().unwrap();
    let sc = format!("OPENMAX_TEST_HELD='{}' perl -MPOSIX -e 'fork and exit; POSIX::setsid(); exec @ARGV' '{}' --exact a_listener_held_for_the_tui_test --ignored </dev/null >/dev/null 2>&1", held.display(), exe.display());
    let srv = Server::sse(&[bash_call(&sc), sse_text("Launched")]);
    ws.settings(&srv.url, "auto");
    let mut tui = PtyTui::spawn(&ws, 60, 24);
    let holder = || -> Option<(i32, u16)> {
        let t = std::fs::read_to_string(&held).ok()?;
        let (p, pt) = t.trim().split_once(' ')?;
        Some((p.parse().ok()?, pt.parse().ok()?))
    };
    tui.wait_pred("kb", |t| t.shown(b"\x1b[?u"));
    tui.send(b"\x1b[?62cstart\r");
    tui.wait_pred("listener", |_| holder().is_some());
    tui.wait_pred("launched", |t| t.shown(b"Launched"));
    let (pid, port) = holder().unwrap();
    tui.send(b"/status\r");
    let stop_str = format!("kill{pid}");
    tui.wait_pred("/status", |t| {
        let sc = t.screen.lock().unwrap();
        let (mut vis, mut it) = (Vec::new(), sc.iter().copied().peekable());
        while let Some(b) = it.next() {
            if b == 0x1b && it.next_if_eq(&b'[').is_some() {
                while it.next().is_some_and(|x| !(0x40..=0x7e).contains(&x)) {}
            } else if b != b' ' {
                vis.push(b);
            }
        }
        vis.windows(stop_str.len())
            .any(|w| w == stop_str.as_bytes())
    });
    unsafe { libc::kill(tui.pid(), libc::SIGTERM) };
    let st = tui.finish(Duration::from_secs(30));
    let still_up = alive(pid);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(150));
    let txt = tui.text();
    assert!(st.code() == Some(143) && still_up);
    let rep = txt
        .split_once("openmax: still running, started by this run's commands:")
        .unwrap()
        .1;
    let row = rep.lines().nth(1).unwrap_or("");
    assert!(
        row.starts_with(&format!("  pid {pid}  "))
            && row
                .trim_end()
                .ends_with(&format!(", listening on TCP {port}"))
    );
    assert_eq!(
        rep.lines().nth(2).unwrap_or("").trim_end(),
        format!("openmax: to stop them: kill {pid}")
    );

    // 3. /quit prints plain last answer, diff count, and --session resume cmd (silent if unsaved).
    let ans = "Wrote the notes.\n\n\u{1b}]0;title\u{7}Read them with `cat notes.md`.";
    let sc = [
        sse_call(
            "write_file",
            json!({"path":"notes.md","content":"a\nb\nc\n"}),
        ),
        sse_text(ans),
    ];
    let (ws, _srv) = Ws::sse("tui-summary", "auto", &sc);
    let run_quit = |keys: &[u8], wait: Option<&[u8]>| {
        let mut tui = PtyTui::spawn(&ws, 60, 24);
        tui.wait_pred("kb", |t| t.shown(b"\x1b[?u"));
        tui.send(b"\x1b[?62c");
        tui.send(keys);
        if let Some(w) = wait {
            tui.wait_pred("wait", |t| t.shown(w));
        }
        tui.send(b"/quit\r");
        let code = tui.finish(Duration::from_secs(30)).code();
        std::thread::sleep(Duration::from_millis(100));
        (
            tui.text().rsplit_once("\x1b[?1049l").unwrap().1.to_string(),
            code,
        )
    };
    let (sh, code) = run_quit(b"", None);
    assert_eq!(code, Some(0));
    assert!(!sh
        .lines()
        .any(|l| l.contains("openmax:") && !l.contains("trusted project")));
    let (sh, code) = run_quit(b"write\r", Some(b"notes.md`."));
    assert_eq!(code, Some(0));
    let mut ids = Vec::new();
    for e in std::fs::read_dir(ws.data.join("sessions"))
        .unwrap()
        .flatten()
    {
        if let Some(id) = e
            .file_name()
            .to_str()
            .and_then(|s| s.strip_suffix(".messages.json"))
        {
            ids.push(id.to_string());
        }
    }
    let after = sh.split_once("openmax: the last answer:").unwrap().1;
    assert!(!after.contains('\u{1b}') && !after.contains('\u{7}'));
    let ls: Vec<&str> = after
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        ls,
        [
            "Wrote the notes.",
            "Read them with `cat notes.md`.",
            "openmax: the edit and write tools changed 1 file, +3 −0",
            &format!("openmax: resume this session: {BIN} --session {}", ids[0]),
        ]
    );
}

#[test]
#[ignore = "child process for tui_signal_left_running_report_and_exit_summary"]
fn a_listener_held_for_the_tui_test() {
    let Some(file) = std::env::var_os("OPENMAX_TEST_HELD") else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let partial = PathBuf::from(&file).with_extension("partial");
    std::fs::write(&partial, format!("{} {port}\n", std::process::id())).unwrap();
    std::fs::rename(&partial, &file).unwrap();
    std::thread::sleep(Duration::from_secs(60));
}
