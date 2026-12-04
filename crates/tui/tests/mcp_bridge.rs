#![allow(clippy::disallowed_methods)]

mod common;

use std::io::{BufRead, Write};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{finish_within, json_parse, spawn_piped, sse_call, sse_text, Server, Ws, BIN};
use serde_json::{json, Value};

const FIXTURE: &str = "--mcp-fixture";
const TESTS: [(&str, fn()); 4] = [
    ("proxy_tool_from_the_spec", proxy_tool_from_the_spec),
    ("call_and_protocol_errors", call_and_protocol_errors),
    ("timeout_kills_stalled", timeout_kills_stalled),
    ("paginated_list", paginated_list),
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(FIXTURE) {
        return serve(&args[1..]);
    }
    let (mut filters, mut skips, mut exact, mut ignored) = (vec![], vec![], false, false);
    let mut threads = std::env::var("RUST_TEST_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0);
    let mut it = args.iter().map(String::as_str);
    while let Some(w) = it.next() {
        match w {
            "--exact" => exact = true,
            "--ignored" => ignored = true,
            "--skip" => skips.extend(it.next()),
            "--test-threads" => {
                threads = it.next().and_then(|s| s.parse::<usize>().ok()).filter(|&n| n > 0);
            }
            "--color" | "--format" | "--logfile" | "--shuffle-seed" | "-Z" => {
                it.next();
            }
            _ if w.starts_with("--skip=") => skips.push(&w[7..]),
            _ if w.starts_with("--test-threads=") => {
                threads = w[15..].parse::<usize>().ok().filter(|&n| n > 0);
            }
            _ if w.starts_with('-') => {}
            f => filters.push(f),
        }
    }
    let hit = |n: &str, f: &str| if exact { n == f } else { n.contains(f) };
    let keep = |&(n, _): &(&str, fn())| {
        let matched = filters.is_empty() || filters.iter().any(|f| hit(n, f));
        !ignored && matched && !skips.iter().any(|f| hit(n, f))
    };
    let selected: Vec<_> = TESTS.into_iter().filter(keep).collect();
    if args.iter().any(|a| a == "--list") {
        for (name, _) in &selected {
            println!("{name}: test");
        }
        return;
    }
    println!("\nrunning {} tests", selected.len());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = threads.unwrap_or(selected.len()).min(selected.len()).max(1);
    let results = std::sync::Mutex::new(vec![("", false); selected.len()]);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(&(n, f)) = selected.get(idx) else {
                    break;
                };
                let ok = std::thread::spawn(f).join().is_ok();
                results.lock().unwrap()[idx] = (n, ok);
            });
        }
    });
    let res = results.into_inner().unwrap();
    let failed = res.iter().filter(|(_, ok)| !ok).count();
    for (name, ok) in &res {
        println!("test {name} ... {}", if *ok { "ok" } else { "FAILED" });
    }
    let st = if failed == 0 { "ok" } else { "FAILED" };
    println!(
        "\ntest result: {st}. {} passed; {failed} failed\n",
        res.len() - failed
    );
    if failed > 0 {
        std::process::exit(101);
    }
}

fn serve(args: &[String]) {
    let mode = args.first().map(String::as_str).unwrap_or("basic");
    eprintln!("fixture {mode}: serving");
    let save_pid = || {
        if let Some(p) = args.get(1) {
            std::fs::write(p, std::process::id().to_string()).unwrap();
        }
    };
    if mode == "silent" {
        save_pid();
        return std::thread::sleep(Duration::from_secs(120));
    }
    let stdin = std::io::stdin();
    let (mut lines, mut out, mut init) = (stdin.lock().lines(), std::io::stdout().lock(), false);
    while let Some(Ok(line)) = lines.next() {
        let msg = json_parse(&line);
        assert_eq!(msg["jsonrpc"], "2.0", "{line}");
        let id = msg["id"].clone();
        let ok = |r: Value| json!({"jsonrpc":"2.0","id":id,"result":r});
        let err =
            |c: i64, m: String| json!({"jsonrpc":"2.0","id":id,"error":{"code":c,"message":m}});
        let method = msg["method"].as_str().unwrap_or_default();
        let reply = match method {
            "initialize" => match mode {
                "exits" => std::process::exit(3),
                "malformed" => {
                    writeln!(out, "this line is not JSON-RPC").unwrap();
                    out.flush().unwrap();
                    continue;
                }
                _ => {
                    let v = msg["params"]["protocolVersion"]
                        .as_str()
                        .unwrap_or_default();
                    let ver = if mode == "unsupported" {
                        "2099-01-01"
                    } else {
                        v
                    };
                    let r = ok(
                        json!({"protocolVersion":ver,"capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1.0.0"}}),
                    );
                    if mode == "stalled" {
                        send(&mut out, &r);
                        save_pid();
                        return std::thread::sleep(Duration::from_secs(30));
                    }
                    r
                }
            },
            "notifications/initialized" => {
                init = true;
                continue;
            }
            _ if !init => err(-32600, format!("{method} before notifications/initialized")),
            "tools/list" => match (mode, msg["params"]["cursor"].as_str()) {
                ("paged", None) => ok(json!({"tools":[tool("alpha")],"nextCursor":"page-2"})),
                ("paged", Some("page-2")) => {
                    ok(json!({"tools":[tool("beta"),tool("gamma")],"nextCursor":"page-3"}))
                }
                ("paged", Some("page-3")) => ok(json!({"tools":[tool("delta")]})),
                (_, None) => ok(json!({"tools":[
                    {"name":"echo","description":"Echo the text back\nwith the server's view of its environment",
                     "inputSchema":{"type":"object","properties":{"text":{"type":"string"},"repeat":{"type":"integer"}},"required":["text"]}},
                    {"name":"fail","description":"Always reports an error","inputSchema":{"type":"object"}},
                ]})),
                (_, Some(c)) => err(-32602, format!("unknown cursor {c}")),
            },
            "tools/call" => {
                let note = json!({"jsonrpc":"2.0","method":"notifications/message","params":{"level":"info","data":"working"}});
                let ping = json!({"jsonrpc":"2.0","id":"fixture-ping","method":"ping"});
                send(&mut out, &note);
                send(&mut out, &ping);
                let pong = json_parse(&lines.next().unwrap().unwrap());
                if pong != json!({"jsonrpc":"2.0","id":"fixture-ping","result":{}}) {
                    send(&mut out, &err(-32603, format!("bad ping reply: {pong}")));
                    continue;
                }
                let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "unset".into());
                match msg["params"]["name"].as_str().unwrap_or_default() {
                    _ if mode == "numeric-content" => ok(json!({"content": 123})),
                    "echo" => {
                        let t = msg["params"]["arguments"]["text"]
                            .as_str()
                            .unwrap_or_default();
                        let txt = format!(
                            "echo: {t}; NOTES_TOKEN={}; NOT_GRANTED={}",
                            env("NOTES_TOKEN"),
                            env("NOT_GRANTED")
                        );
                        ok(
                            json!({"content":[{"type":"text","text":txt},{"type":"image","mimeType":"image/png","data":"aGk="}]}),
                        )
                    }
                    "fail" => ok(
                        json!({"content":[{"type":"text","text":"the fail tool always fails"}],"isError":true}),
                    ),
                    other => err(-32602, format!("unknown tool: {other}")),
                }
            }
            other => err(-32601, format!("method not found: {other}")),
        };
        send(&mut out, &reply);
    }
}

fn tool(name: &str) -> Value {
    json!({"name": name, "description": format!("The {name} tool"), "inputSchema": {"type": "object"}})
}
fn send(out: &mut impl Write, msg: &Value) {
    writeln!(out, "{msg}").unwrap();
    out.flush().unwrap();
}
fn fixture() -> String {
    std::env::current_exe().unwrap().display().to_string()
}

struct Run {
    code: Option<i32>,
    out: String,
    err: String,
    elapsed: Duration,
}

fn run_stdin(mut cmd: Command, stdin: &str) -> Run {
    let start = Instant::now();
    let mut child = spawn_piped(&mut cmd);
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let o = finish_within(child, Duration::from_secs(60));
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    Run {
        code: o.status.code(),
        out,
        err,
        elapsed: start.elapsed(),
    }
}

fn bridge(flags: &[&str], fargs: &[&str], stdin: &str) -> Run {
    let ws = Ws::bare("mcp-bridge");
    let mut cmd = ws.cmd();
    cmd.env_remove("NOTES_TOKEN").env_remove("NOT_GRANTED");
    cmd.args(flags)
        .arg("--")
        .arg(fixture())
        .arg(FIXTURE)
        .args(fargs);
    run_stdin(cmd, stdin)
}

fn fenced(text: &str, lang: &str) -> String {
    let open = format!("```{lang}\n");
    let start = text.find(&open).unwrap() + open.len();
    text[start..start + text[start..].find("```").unwrap()].to_string()
}

fn proxy_tool_from_the_spec() {
    let ws = Ws::bare("mcp-proxy");
    let spec = ws.run(&["--spec", "mcp"]);
    assert_eq!(spec.code, Some(0), "{}", spec.err);

    let lines = fenced(&spec.out, "sh");
    let server = format!("'{}' {FIXTURE} basic", fixture().replace('\'', r"'\''"));
    let script = lines.replace("notes-server --stdio", &server);
    assert_ne!(script, lines);
    let bin = ws.base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(BIN, bin.join("openmax")).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut sh = Command::new("sh");
    sh.args(["-c", &script])
        .current_dir(&ws.project)
        .env("PATH", path)
        .env("HOME", &ws.home);
    assert!(sh
        .env_remove("OPENMAX_SESSION")
        .output()
        .unwrap()
        .status
        .success());

    let skill = ws.read(".agents/skills/notes/SKILL.md");
    assert!(skill.starts_with("---\nname: notes\ndescription: "));
    assert!(skill.contains("\n- echo(text: string, repeat?: integer): Echo the text back with the server's view of its environment\n"));
    assert!(skill.contains("\n- fail(): Always reports an error\n"));
    assert!(!skill.contains("fixture basic: serving"));

    let manifest = fenced(&spec.out, "toml");
    let esc = |w: String| format!("\"{}\"", w.replace('\\', r"\\").replace('"', "\\\""));
    let words = [fixture(), FIXTURE.into(), "basic".into()]
        .map(esc)
        .join(", ");
    let rewritten = manifest.replace("\"notes-server\", \"--stdio\"", &words);
    assert_ne!(rewritten, manifest);
    ws.write(".openmax/tools/notes.toml", rewritten);

    let check = ws.run(&["--check"]);
    assert_eq!(check.code, Some(0), "{}", check.out);
    assert!(check
        .out
        .lines()
        .any(|l| l.starts_with("ok: 1 tool, 1 skill")));
    assert!(
        !check.out.contains("skills/notes") && !check.out.lines().any(|l| l.starts_with("err"))
    );

    let args = json!({"tool":"echo","arguments":{"text":"hello from the model"}});
    let srv = Server::sse(&[sse_call("notes", args), sse_text("done")]);
    ws.settings(&srv.url, "auto");
    let mut turn = ws.cmd();
    turn.args(["--trust-project", "-p", "use the notes server"]);
    turn.env("NOTES_TOKEN", "granted-token")
        .env("NOT_GRANTED", "leaked");
    assert_eq!(run_stdin(turn, "").code, Some(0));

    let req1 = srv.requests_json();
    let msgs = req1[1]["messages"].as_array().unwrap();
    let res = msgs.iter().find(|m| m["role"] == "tool").unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(res.contains(
        "echo: hello from the model; NOTES_TOKEN=[redacted NOTES_TOKEN]; NOT_GRANTED=unset"
    ));
    assert!(res.contains("[image image/png, 2 bytes]") && res.contains("fixture basic: serving"));
    assert!(!res.contains("exit code"));
}

fn call_and_protocol_errors() {
    let (mc, ml) = ("--mcp-call", "--mcp-list");
    let call_x = r#"{"tool":"echo","arguments":{"text":"x"}}"#;
    let big = format!("{call_x}{}}}", " ".repeat((64 << 20) - call_x.len()));
    let c_fail = r#"{"tool":"fail","arguments":{}}"#;
    let c_nope = r#"{"tool":"nope","arguments":{}}"#;
    let c_bad = r#"{"tool":"echo","args":{"text":"x"}}"#;
    let exited = "exited (exit status: 3) before answering initialize";
    let num = "content is a number, not an array: 123";
    let cases = [
        (mc, "basic", c_fail, 1, "the fail tool always fails", true),
        (mc, "basic", c_nope, 1, "unknown tool: nope", true),
        (mc, "basic", c_bad, 2, "'args'", false),
        (mc, "basic", big.as_str(), 2, "64 MiB", false),
        (ml, "malformed", "", 1, "this line is not JSON-RPC", true),
        (ml, "unsupported", "", 1, "2099-01-01", true),
        (ml, "exits", "", 1, exited, true),
        (mc, "numeric-content", call_x, 1, num, true),
    ];
    for (flag, mode, stdin, code, needle, started) in cases {
        let r = bridge(&[flag], &[mode], stdin);
        assert_eq!(r.code, Some(code), "{mode}: {}", r.err);
        assert!(
            r.out.is_empty() && r.err.contains(needle),
            "{mode}: {}",
            r.err
        );
        assert_eq!(r.err.contains("serving"), started, "{mode}: {}", r.err);
    }
    let ok = bridge(&[mc], &["basic"], call_x);
    assert_eq!(ok.code, Some(0), "{}", ok.err);
    let exp = "echo: x; NOTES_TOKEN=unset; NOT_GRANTED=unset\n[image image/png, 2 bytes]\n";
    assert_eq!(ok.out, exp);
    assert!(ok.err.contains("fixture basic: serving"));
}

fn timeout_kills_stalled() {
    let big = json!({"tool": "echo", "arguments": {"text": "x".repeat(1 << 20)}}).to_string();
    let cases = [
        ("silent", "--mcp-list", "", "initialize"),
        ("stalled", "--mcp-call", big.as_str(), "tools/call"),
    ];
    for (mode, flag, stdin, method) in cases {
        let ws = Ws::bare(mode);
        let pf = ws.project.join("pid");
        let r = bridge(
            &["--mcp-timeout", "1", flag],
            &[mode, pf.to_str().unwrap()],
            stdin,
        );
        assert_eq!(r.code, Some(1), "{mode}: {}", r.err);
        assert!(r
            .err
            .contains(&format!("did not answer {method} within 1s")));
        assert!(r.elapsed < Duration::from_secs(15));
        let pid = common::read_pids(&pf)[0];
        assert!(!common::alive(pid), "{mode} server outlived the run");
    }
}

fn paginated_list() {
    let r = bridge(&["--mcp-list"], &["paged"], "");
    assert_eq!(r.code, Some(0), "{}", r.err);
    let lines: Vec<&str> = r.out.lines().filter(|l| l.starts_with("- ")).collect();
    let exp = [
        "- alpha(): The alpha tool",
        "- beta(): The beta tool",
        "- gamma(): The gamma tool",
        "- delta(): The delta tool",
    ];
    assert_eq!(lines, exp);

    let r = bridge(&["--mcp-list", "--json"], &["paged"], "");
    assert_eq!(r.code, Some(0), "{}", r.err);
    let tools = json_parse(&r.out);
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta", "gamma", "delta"]);
}
