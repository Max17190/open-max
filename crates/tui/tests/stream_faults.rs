#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{finish, json_parse, no_proxy, read_request, run_cmd, spawn_piped, wait_for, Out, Ws};
use open_max_core::types::ChatMessage;
use serde_json::value::RawValue;
use serde_json::{json, Value};

const TRUNC_STUB: &str =
    "The provider stream ended before this call could run; it was not executed.";
const INCOMPLETE: &str =
    "provider response was interrupted or exceeded client limits; the reply above is incomplete";
const STREAM_ENDED: &str = "the stream ended before the reply finished";
const RESTARTED: &str = ") and is asked for again from its start";
const SILENCE: &str = "the endpoint sent nothing for 1s";
const SSE_HEAD: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n";
const JSON_TYPE: &str = "Content-Type: application/json\r\n";
const OVERLOADED: &str = r#"{"error":{"code":503,"message":"overloaded mid-reply"},"choices":[{"index":0,"delta":{},"finish_reason":"error"}]}"#;
const DONE: &str = "data: [DONE]\n\n";
const STEER: &str = r#"{"cmd":"user","text":"use the v2 API"}"#;
const WAIT_MARKER: &str = "1' >> ran.log; while [ ! -f gate ]; do sleep 0.01; done; echo '";

#[derive(Clone, Copy, Debug)]
enum Framing {
    Close,
    ShortLen,
    Chunked,
}

type Custom = Box<dyn FnOnce(&mut TcpStream, &AtomicBool) -> bool + Send>;

enum Step {
    Ok(String),
    Cut(Vec<u8>, usize, Framing, Vec<usize>),
    Status(&'static str, &'static str, String),
    Raw(Vec<u8>),
    Hold(Option<String>),
    Custom(Custom),
}

fn ok(t: &str) -> Step {
    Step::Ok(sse_text(t))
}
fn ok_call(id: &str, m: &str) -> Step {
    Step::Ok(sse_call(id, m))
}
fn st(s: &'static str, h: &'static str, b: impl Into<String>) -> Step {
    Step::Status(s, h, b.into())
}
fn cut_end(b: String) -> Step {
    let n = b.len();
    Step::Cut(b.into_bytes(), n, Framing::Close, vec![])
}
fn put(s: &mut TcpStream, b: &[u8]) {
    let _ = s.write_all(b);
    let _ = s.flush();
}
/// A prompt the app refuses the moment it reads it.
const EMPTY_PROMPT: &str = r#"{"cmd":"user","text":" "}"#;

fn gated(open: &Arc<AtomicBool>, then: String) -> Step {
    let open = open.clone();
    Step::Custom(Box::new(move |s, stop| {
        while !open.load(Ordering::SeqCst) {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        put(
            s,
            format!("{SSE_HEAD}Content-Length: {}\r\n\r\n{then}", then.len()).as_bytes(),
        );
        false
    }))
}

struct FaultServer {
    url: String,
    arrivals: Arc<Mutex<Vec<(Instant, String)>>>,
    replied: Arc<Mutex<Vec<Instant>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FaultServer {
    fn start(script: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let replied = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, began, stopping) = (arrivals.clone(), replied.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let (mut script, mut held) = (script.into_iter(), Vec::new());
            while !stopping.load(Ordering::SeqCst) {
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let Some(body) = read_request(&mut stream) else {
                    continue;
                };
                let n = {
                    let mut g = seen.lock().unwrap();
                    g.push((Instant::now(), body));
                    g.len()
                };
                let step = script.next().unwrap_or_else(|| {
                    st(
                        "400 Bad Request",
                        JSON_TYPE,
                        format!(r#"{{"error":{{"message":"unscripted {n}"}}}}"#),
                    )
                });
                began.lock().unwrap().push(Instant::now());
                if serve(&mut stream, step, &stopping) {
                    held.push(stream);
                }
            }
        });
        Self {
            url,
            arrivals,
            replied,
            stop,
            handle: Some(handle),
        }
    }
    fn bodies(&self) -> Vec<String> {
        self.arrivals
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| b.clone())
            .collect()
    }
    fn count(&self) -> usize {
        self.arrivals.lock().unwrap().len()
    }
    fn gap_after(&self, i: usize) -> Duration {
        let t = self.replied.lock().unwrap()[i];
        self.arrivals.lock().unwrap()[i + 1].0.duration_since(t)
    }
}

impl Drop for FaultServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve(s: &mut TcpStream, step: Step, stop: &AtomicBool) -> bool {
    match step {
        Step::Ok(b) => put(
            s,
            format!("{SSE_HEAD}Content-Length: {}\r\n\r\n{b}", b.len()).as_bytes(),
        ),
        Step::Cut(body, at, f, pieces) => {
            let head = match f {
                Framing::Close => format!("{SSE_HEAD}\r\n"),
                Framing::ShortLen => format!("{SSE_HEAD}Content-Length: {}\r\n\r\n", body.len()),
                Framing::Chunked => format!(
                    "{SSE_HEAD}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    body.len()
                ),
            };
            put(s, head.as_bytes());
            if pieces.is_empty() {
                let _ = s.write_all(&body[..at]);
            } else {
                let _ = s.set_nodelay(true);
                let mut p = 0;
                for sz in pieces {
                    let end = (p + sz).min(at);
                    if s.write_all(&body[p..end]).is_err() || end == at {
                        return false;
                    }
                    p = end;
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = s.write_all(&body[p..at]);
            }
        }
        Step::Status(status, hdrs, body) => {
            let n = body.len();
            put(s, format!("HTTP/1.1 {status}\r\n{hdrs}Connection: close\r\nContent-Length: {n}\r\n\r\n{body}").as_bytes());
        }
        Step::Raw(b) => put(s, &b),
        Step::Hold(prefix) => {
            if let Some(p) = prefix {
                put(s, format!("{SSE_HEAD}\r\n{p}").as_bytes());
            }
            return true;
        }
        Step::Custom(f) => return f(s, stop),
    }
    false
}

fn data(c: &Value) -> String {
    format!("data: {c}\n\n")
}
fn chunk(delta: Value, fin: Value) -> Value {
    json!({"choices":[{"index":0,"delta":delta,"finish_reason":fin}]})
}
fn content(t: &str) -> String {
    data(&chunk(json!({"content": t}), Value::Null))
}
fn fin_chunk(r: &str) -> String {
    data(&chunk(json!({}), json!(r)))
}
fn bash_args(m: &str) -> String {
    json!({"command": format!("printf '%s\\n' '{m}' >> ran.log # ✓ 日本語")}).to_string()
}
fn call(id: &str, m: &str) -> String {
    let tc = json!([{"index":0,"id":id,"type":"function","function":{"name":"bash","arguments":bash_args(m)}}]);
    data(&chunk(json!({"tool_calls": tc}), Value::Null))
}
fn sse_text(t: &str) -> String {
    format!("{}{}{DONE}", content(t), fin_chunk("stop"))
}
fn sse_call(id: &str, m: &str) -> String {
    format!("{}{}{DONE}", call(id, m), fin_chunk("tool_calls"))
}
fn usage(n: u64) -> String {
    data(&json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":n}}))
}
fn json_reply(text: Option<&str>, calls: &[(&str, &str)], fin: &str) -> String {
    let mut msg = json!({"role": "assistant", "content": text});
    if !calls.is_empty() {
        let mk = |(id, m): &(&str, &str)| json!({"id":id,"type":"function","function":{"name":"bash","arguments":bash_args(m)}});
        msg["tool_calls"] = json!(calls.iter().map(mk).collect::<Vec<_>>());
    }
    json!({"id":"1","object":"chat.completion","choices":[{"index":0,"message":msg,"finish_reason":fin}],"usage":{"prompt_tokens":20,"completion_tokens":5}}).to_string()
}

struct Env {
    tag: String,
    ctx: String,
    ws: Ws,
    srv: FaultServer,
    fast: bool,
}

impl Env {
    fn new(tag: &str, script: Vec<Step>) -> Self {
        Self::cfg(tag, "", script)
    }
    fn cfg(tag: &str, extra: &str, script: Vec<Step>) -> Self {
        let (ws, srv) = (Ws::new(tag), FaultServer::start(script));
        let u = &srv.url;
        let cfg = format!(
            r#"{{"base_url":"{u}","model":"stub-model","approval_mode":"auto","context_tokens":16384{extra}}}"#
        );
        ws.write_data("settings.json", cfg);
        Self {
            tag: tag.into(),
            ctx: tag.into(),
            ws,
            srv,
            fast: false,
        }
    }
    fn fast(mut self) -> Self {
        self.fast = true;
        self
    }
    fn idle(tag: &str, script: Vec<Step>) -> Self {
        let e = Self::new(tag, script);
        let p = json!({"providers":{"stub":{"base_url":e.srv.url,"idle_timeout_secs":1}}});
        e.ws.write_data("providers.json", p.to_string());
        e.ws.write_data("settings.json", r#"{"provider":"stub","model":"stub-model","approval_mode":"auto","context_tokens":16384}"#);
        e
    }
    fn cmd(&self) -> std::process::Command {
        let mut c = self.ws.cmd();
        no_proxy(&mut c);
        if self.fast {
            c.env("OPENMAX_TEST_BACKOFF_UNIT_MS", "1");
        }
        c
    }
    fn raw(&self, args: &[&str]) -> Out {
        run_cmd(self.cmd().args(args))
    }
    fn transcript(&self, sid: &str) -> std::path::PathBuf {
        self.ws
            .data
            .join("sessions")
            .join(format!("{sid}.messages.json"))
    }
    fn ran(&self) -> String {
        std::fs::read_to_string(self.ws.project.join("ran.log")).unwrap_or_default()
    }
    fn run(&self, args: &[&str], prompts: &[&str], before: &[u8], ctx: &str) -> Run {
        let first = self.srv.count();
        let mut c = self.cmd();
        c.args(args).arg("--json");
        for p in prompts {
            c.args(["-p", p]);
        }
        let out = run_cmd(&mut c);
        let events = out.events();
        let sid = events[0]["session_id"].as_str().unwrap().to_string();
        let after = std::fs::read(self.transcript(&sid)).unwrap_or_default();
        let reqs = self.srv.bodies()[first..].to_vec();
        Run {
            ctx: ctx.into(),
            prompt: prompts[0].into(),
            code: out.code,
            events,
            stdout: out.out,
            stderr: out.err,
            sid,
            before: before.to_vec(),
            after,
            reqs,
        }
    }
    fn first(&self, prompt: &str) -> Run {
        let r = self.run(&["--trust-project"], &[prompt], &[], &self.ctx);
        check_contract(&r);
        r
    }
    fn resume(&self, first: &Run, before: &[u8]) -> Run {
        let p = format!("resume after {}", self.tag);
        let ctx = format!("{} (resume)", self.ctx);
        let r = self.run(&["--continue"], &[&p], before, &ctx);
        check_contract(&r);
        check_resume(first, &r);
        r
    }
    fn req_msgs(&self) -> Vec<Vec<Value>> {
        self.srv
            .bodies()
            .iter()
            .map(|b| json_parse(b)["messages"].as_array().unwrap().clone())
            .collect()
    }
    fn saved(&self, ev: &[Value]) -> Vec<ChatMessage> {
        let sid = ev[0]["session_id"].as_str().unwrap();
        parse_transcript(&std::fs::read(self.transcript(sid)).unwrap(), &self.ctx)
    }
    fn stdio(
        &self,
        ready: &dyn Fn() -> bool,
        cmds: &[&str],
        on_ev: &str,
        act: &mut dyn FnMut(&mut std::process::ChildStdin),
    ) -> Vec<Value> {
        let mut c = self.cmd();
        c.args(["--trust-project", "--stdio"]);
        let mut child = spawn_piped(&mut c);
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut next = || -> Value {
            let mut l = String::new();
            assert!(stdout.read_line(&mut l).unwrap() > 0, "stdio closed");
            json_parse(&l)
        };
        assert_eq!(next()["type"], "hello");
        writeln!(stdin, r#"{{"cmd":"user","text":"go"}}"#).unwrap();
        if !cmds.is_empty() {
            assert!(
                wait_for(Duration::from_secs(20), ready),
                "steer point missed"
            );
            for cmd in cmds {
                writeln!(stdin, "{cmd}").unwrap();
            }
            stdin.flush().unwrap();
        }
        let (mut evs, mut fired) = (Vec::new(), false);
        loop {
            let ev = next();
            let k = ev["type"].as_str().unwrap_or("").to_string();
            evs.push(ev);
            if !fired && k == on_ev {
                act(&mut stdin);
                fired = true;
            }
            if k == "done" {
                break;
            }
        }
        drop(stdin);
        let _ = finish(child);
        let bad = |e: &Value| {
            e["type"] == "protocol_error"
                && e["message"].as_str().is_some_and(|m| m.contains("steer"))
        };
        assert!(!evs.iter().any(bad), "{}: a steer was refused: {evs:?}", self.tag);
        evs
    }
    /// Sends `cmds` while the first reply is held and releases it once the
    /// app has taken them all. Commands are taken in order and an empty
    /// prompt is refused at once, so that refusal after them is the proof:
    /// releasing on an earlier event could let the reply end the turn first.
    fn gated_stdio(&self, open: &Arc<AtomicBool>, cmds: &[&str]) -> Vec<Value> {
        let cmds = [cmds, &[EMPTY_PROMPT]].concat();
        self.stdio(&|| self.srv.count() > 0, &cmds, "protocol_error", &mut |_| {
            open.store(true, Ordering::SeqCst)
        })
    }
}

struct Run {
    ctx: String,
    prompt: String,
    code: Option<i32>,
    events: Vec<Value>,
    stdout: String,
    stderr: String,
    sid: String,
    before: Vec<u8>,
    after: Vec<u8>,
    reqs: Vec<String>,
}

impl Run {
    fn log(&self) -> String {
        format!(
            "{}\nexit {:?}\n{}\n{}",
            self.ctx, self.code, self.stdout, self.stderr
        )
    }
    fn count(&self, k: &str) -> usize {
        self.events.iter().filter(|e| e["type"] == k).count()
    }
    fn stop(&self) -> &str {
        self.events
            .last()
            .and_then(|e| e["stop_reason"].as_str())
            .unwrap_or("")
    }
    fn strs(&self, kind: &str, key: &str) -> Vec<&str> {
        self.events
            .iter()
            .filter(|e| e["type"] == kind)
            .filter_map(|e| e[key].as_str())
            .collect()
    }
    fn msgs(&self) -> Vec<ChatMessage> {
        parse_transcript(&self.after, &self.ctx)
    }
    fn check(&self, code: i32, stop: &str) {
        assert_eq!(self.code, Some(code), "{}", self.log());
        assert_eq!(self.stop(), stop, "{}", self.log());
    }
    fn tail(&self) -> Vec<Value> {
        let strip = |l: &str| {
            let mut v = json_parse(l);
            if let Some(o) = v.as_object_mut() {
                o.remove("effort");
            }
            v
        };
        std::str::from_utf8(&self.after)
            .unwrap()
            .lines()
            .skip(1)
            .map(strip)
            .collect()
    }
}

fn complete_prefix(b: &[u8]) -> &[u8] {
    b.iter()
        .rposition(|&c| c == b'\n')
        .map_or(&[], |i| &b[..=i])
}

fn parse_transcript(b: &[u8], ctx: &str) -> Vec<ChatMessage> {
    assert!(!b.is_empty() && b.ends_with(b"\n"), "{ctx}: non-JSONL");
    let m: Vec<ChatMessage> = std::str::from_utf8(b)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(m[0].role, "system", "{ctx}");
    m
}

fn fields(b: &str) -> BTreeMap<String, Box<RawValue>> {
    serde_json::from_str(b).unwrap()
}

fn check_contract(run: &Run) {
    let log = run.log();
    assert!(
        run.events
            .iter()
            .all(|e| e["session_id"] == run.sid.as_str()),
        "{log}"
    );
    assert_eq!(run.count("done"), 1, "{log}");
    assert_eq!(run.events.last().unwrap()["type"], "done", "{log}");
    let stop = run.stop();
    let exp = match stop {
        "length" | "max_iterations" | "budget_exhausted" | "unverified" => 4,
        "error" => 1,
        _ if run.count("error") > 0 => 1,
        _ => 0,
    };
    assert_eq!(run.code, Some(exp), "{log}");
    let pos = |k: &str| run.events.iter().rposition(|e| e["type"] == k);
    if matches!(stop, "error" | "truncated") {
        assert!(pos("error").is_some(), "{log}");
    }
    if stop == "truncated" {
        assert!(
            pos("message_done").is_some() && pos("message_done") < pos("error"),
            "{log}"
        );
    }

    let msgs = run.msgs();
    let kept = complete_prefix(&run.before);
    assert!(run.after.starts_with(kept), "{log}");
    let mut i = 0;
    while i < msgs.len() {
        assert_ne!(msgs[i].role, "tool", "{log}");
        let calls = &msgs[i].tool_calls;
        i += 1;
        for c in calls.iter().flatten() {
            let r = msgs
                .get(i)
                .filter(|r| r.role == "tool")
                .unwrap_or_else(|| panic!("{log}"));
            assert_eq!(r.tool_call_id.as_deref(), Some(c.id.as_str()), "{log}");
            i += 1;
        }
    }

    let opens: Vec<usize> = run
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| e["type"] == "budget")
        .map(|(i, _)| i)
        .collect();
    for (w, &open) in opens.iter().enumerate() {
        let win = &run.events[open + 1..opens.get(w + 1).copied().unwrap_or(run.events.len())];
        let mut streamed = false;
        for ev in win {
            if ev["type"] == "token" {
                streamed = true;
            } else if ev["type"] == "retry" && streamed {
                assert!(ev["reason"].as_str().unwrap().ends_with(RESTARTED), "{log}");
                streamed = false;
            }
        }
        let rpos = win
            .iter()
            .rposition(|e| e["type"] == "retry")
            .map_or(0, |i| i + 1);
        let fin: Vec<_> = win.iter().filter(|e| e["type"] == "message_done").collect();
        assert_eq!(
            win.iter().filter(|e| e["type"] == "tool_start").count(),
            win.iter().filter(|e| e["type"] == "tool_end").count(),
            "{log}"
        );
        assert!(fin.len() <= 1, "{log}");
        if let Some(m) = fin.first() {
            let toks: String = win[rpos..]
                .iter()
                .filter(|e| e["type"] == "token")
                .map(|e| e["text"].as_str().unwrap())
                .collect();
            assert_eq!(toks, m["text"].as_str().unwrap(), "{log}");
        }
    }

    let mut attempts = Vec::new();
    for ev in &run.events {
        if ev["type"] == "budget" {
            attempts.push(1usize);
        } else if ev["type"] == "retry" {
            let n = attempts.last_mut().unwrap();
            *n += 1;
            assert_eq!(ev["attempt"], *n, "{log}");
        }
    }
    assert_eq!(run.reqs.len(), attempts.iter().sum::<usize>(), "{log}");
    let (mut at, mut prev) = (0, None::<&str>);
    for n in attempts {
        let first = run.reqs[at].as_str();
        if let Some(p) = prev {
            let (a, b) = (fields(p), fields(first));
            for (k, v) in a.iter().filter(|(k, _)| k.as_str() != "messages") {
                assert_eq!(v.get(), b[k].get(), "{k}: {log}");
            }
            let (old, new) = (a["messages"].get(), b["messages"].get());
            let stem = format!("{},", &old[..old.len() - 1]);
            assert!(new.starts_with(&stem) && new.len() > stem.len(), "{log}");
        }
        for resend in &run.reqs[at + 1..at + n] {
            assert_eq!(resend, first, "{log}");
        }
        prev = Some(&run.reqs[at + n - 1]);
        at += n;
    }
}

fn check_resume(first: &Run, resumed: &Run) {
    let log = resumed.log();
    assert_eq!(resumed.sid, first.sid, "{log}");
    let kept = parse_transcript(complete_prefix(&resumed.before), &log);
    let sent = json_parse(&resumed.reqs[0]);
    let msgs = sent["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), kept.len() + 1, "{log}");
    for (s, k) in msgs.iter().zip(&kept) {
        assert_eq!(s["role"].as_str(), Some(k.role.as_str()), "{log}");
        if k.tool_calls.is_none() {
            assert_eq!(s["content"].as_str(), k.content.as_deref(), "{log}");
        }
    }
    assert_eq!(msgs.last().unwrap()["content"], resumed.prompt, "{log}");
    assert_eq!(
        fields(&resumed.reqs[0])["tools"].get(),
        fields(&first.reqs[0])["tools"].get()
    );
    assert_eq!(
        resumed.msgs().last().unwrap().content.as_deref(),
        Some("resumed"),
        "{log}"
    );
}

struct Stream {
    marker: String,
    cid: String,
    bytes: Vec<u8>,
    ends: Vec<usize>,
    kinds: Vec<u8>,
    texts: Vec<String>,
}

impl Stream {
    fn build(tag: &str, with_text: bool) -> Self {
        let (marker, cid) = (format!("{tag}:é🦀"), format!("call_{tag}"));
        let args = bash_args(&marker);
        let (i1, i2) = (args.find('é').unwrap(), args.find(".log").unwrap());
        let mut parts: Vec<(u8, String, String)> = Vec::new();
        if with_text {
            parts.push((1, "Writing ".into(), content("Writing ")));
            parts.push((1, "✓ 日本語 🦀 é".into(), content("✓ 日本語 🦀 é")));
        }
        let tc0 = json!([{"index":0,"id":cid,"type":"function","function":{"name":"bash","arguments":&args[..i1]}}]);
        let tc1 = json!([{"index":0,"function":{"arguments":&args[i1..i2]}}]);
        let tc2 = json!([{"index":0,"function":{"arguments":&args[i2..]}}]);
        parts.push((
            2,
            args[..i1].into(),
            data(&chunk(json!({"tool_calls": tc0}), Value::Null)),
        ));
        parts.push((
            3,
            args[i1..i2].into(),
            data(&chunk(json!({"tool_calls": tc1}), Value::Null)),
        ));
        parts.push((
            3,
            args[i2..].into(),
            data(&chunk(json!({"tool_calls": tc2}), Value::Null)),
        ));
        parts.push((4, String::new(), fin_chunk("tool_calls")));
        if with_text {
            parts.push((5, String::new(), usage(7)));
        }
        parts.push((4, String::new(), DONE.into()));
        let (mut bytes, mut ends, mut kinds, mut texts) = (vec![], vec![], vec![], vec![]);
        for (k, val, raw) in parts {
            ends.push(bytes.len() + raw.len() - 1);
            bytes.extend_from_slice(raw.as_bytes());
            kinds.push(k);
            texts.push(val);
        }
        Self {
            marker,
            cid,
            bytes,
            ends,
            kinds,
            texts,
        }
    }
    fn oracle(&self, k: usize) -> (u8, String, Option<String>) {
        let (mut text, mut args, mut opened) = (String::new(), String::new(), false);
        for i in 0..self.ends.len() {
            if self.ends[i] > k {
                break;
            }
            match self.kinds[i] {
                4 => return (0, String::new(), None),
                1 => text.push_str(&self.texts[i]),
                2 => {
                    opened = true;
                    args.push_str(&self.texts[i]);
                }
                3 => args.push_str(&self.texts[i]),
                _ => {}
            }
        }
        if text.is_empty() {
            return (1, String::new(), None);
        }
        let rec = if serde_json::from_str::<Value>(&args).is_ok() {
            args
        } else {
            "{}".into()
        };
        (2, text, opened.then_some(rec))
    }
}

fn run_cut(
    id: usize,
    t: &Stream,
    k: usize,
    f: Framing,
    pieces: Vec<usize>,
    recover: bool,
) -> &'static str {
    let (kind, text, call_args) = t.oracle(k);
    let cut = || Step::Cut(t.bytes.clone(), k, f, pieces.clone());
    let rec = kind == 2 && recover;
    let full = || Step::Ok(String::from_utf8(t.bytes.clone()).unwrap());
    let script = match kind {
        0 => vec![cut(), ok("done"), ok("resumed")],
        2 if !rec => vec![cut(), cut(), cut(), ok("resumed")],
        _ => vec![cut(), full(), ok("done"), ok("resumed")],
    };
    let mut env = Env::new(&format!("cut-{id}-{k}"), script).fast();
    env.ctx = format!("id={id} k={k}/{} {f:?} kind={kind}", t.bytes.len());
    let run = env.first("go");
    let log = run.log();
    match kind {
        0 | 1 => {
            run.check(0, "stop");
            assert_eq!(env.ran(), format!("{}\n", t.marker), "{log}");
            assert_eq!(run.count("tool_start"), 1, "{log}");
            assert_eq!(run.count("retry"), usize::from(kind == 1), "{log}");
            if kind == 1 && matches!(f, Framing::Close) {
                assert!(
                    run.strs("retry", "reason")[0].contains(STREAM_ENDED),
                    "{log}"
                );
            }
        }
        2 if rec => {
            run.check(0, "stop");
            assert_eq!(env.ran(), format!("{}\n", t.marker), "{log}");
            let rs = run.strs("retry", "reason");
            assert!(
                rs.len() == 1
                    && rs[0].starts_with("the reply was cut short (")
                    && rs[0].ends_with(RESTARTED),
                "{log}"
            );
        }
        _ => {
            run.check(1, "truncated");
            assert!(
                env.ran().is_empty() && run.count("retry") == 2 && run.reqs.len() == 3,
                "{log}"
            );
            assert_eq!(run.strs("message_done", "text"), [text.as_str()], "{log}");
            let err = match call_args {
                Some(_) => format!("{INCOMPLETE}, so the 1 tool call it carried did not run"),
                None => INCOMPLETE.into(),
            };
            assert_eq!(run.strs("error", "message"), [err.as_str()], "{log}");
            let msgs = run.msgs();
            if let Some(a_str) = &call_args {
                let (a, tr) = (&msgs[msgs.len() - 2], &msgs[msgs.len() - 1]);
                let tc = &a.tool_calls.as_ref().unwrap()[0];
                assert!(
                    a.content.as_deref() == Some(text.as_str())
                        && tc.id == t.cid
                        && tc.function.arguments == *a_str
                );
                assert_eq!(tr.content.as_deref(), Some(TRUNC_STUB), "{log}");
            } else {
                let last = msgs.last().unwrap();
                assert!(
                    last.content.as_deref() == Some(text.as_str()) && last.tool_calls.is_none(),
                    "{log}"
                );
            }
        }
    }
    env.resume(&run, &run.after);
    if rec {
        return "cut-retried";
    }
    match (kind, call_args.is_some()) {
        (0, _) => "finished",
        (1, _) => "resent",
        (_, true) => "trunc-call",
        _ => "trunc-text",
    }
}

fn shape(events: &[Value]) -> Vec<(&str, Value)> {
    let mut out: Vec<(&str, Value)> = Vec::new();
    for e in events {
        let k = e["type"].as_str().unwrap();
        if k == "token" {
            if let Some(("token", Value::String(prev))) = out.last_mut() {
                prev.push_str(e["text"].as_str().unwrap());
                continue;
            }
        }
        let p = match k {
            "token" | "message_done" | "harness_note" => e["text"].clone(),
            "tool_start" => json!([e["call_id"], e["name"], e["args"]]),
            "tool_end" => json!([e["call_id"], e["ok"], e["output"]]),
            "done" => e["stop_reason"].clone(),
            "error" => e["message"].clone(),
            "retry" => json!([e["attempt"], e["reason"]]),
            _ => Value::Null,
        };
        out.push((k, p));
    }
    out
}

fn sent_pairs(reqs: &[Vec<Value>], idx: usize) -> Vec<(Option<&str>, Option<&str>)> {
    reqs[idx]
        .iter()
        .map(|m| (m["role"].as_str(), m["content"].as_str()))
        .collect()
}

fn assert_disk_matches(
    env: &Env,
    ev: &[Value],
    sent: &[(Option<&str>, Option<&str>)],
    reply: &str,
) -> Vec<ChatMessage> {
    let saved = env.saved(ev);
    let disk: Vec<_> = saved
        .iter()
        .map(|m| (Some(m.role.as_str()), m.content.as_deref()))
        .collect();
    assert_eq!(&disk[..disk.len() - 1], sent);
    assert_eq!(disk.last().unwrap().1, Some(reply));
    saved
}

#[test]
fn stream_cuts_across_offsets_framings_and_tool_only_streams() {
    let t = Stream::build("s", true);
    let utf8_mid = (1..t.ends[5]).find(|&i| t.bytes[i] & 0xC0 == 0x80).unwrap();
    let cases = [
        (t.ends[0] - 5, Framing::Close, vec![], false),
        (t.ends[0], Framing::ShortLen, vec![], false),
        (t.ends[1] + 5, Framing::Chunked, vec![5, 7, 11], true),
        (t.ends[2] + 5, Framing::Close, vec![], false),
        (t.ends[3], Framing::ShortLen, vec![], true),
        (t.ends[4], Framing::Chunked, vec![], false),
        (utf8_mid, Framing::Close, vec![3, 4, 5], false),
        (t.ends[5], Framing::ShortLen, vec![], false),
        (t.bytes.len(), Framing::Chunked, vec![], false),
    ];
    let classes = Mutex::new(BTreeSet::new());
    std::thread::scope(|s| {
        for (i, (k, f, p, rec)) in cases.into_iter().enumerate() {
            let (t, classes) = (&t, &classes);
            s.spawn(move || {
                classes.lock().unwrap().insert(run_cut(i, t, k, f, p, rec));
            });
        }
    });
    assert_eq!(
        classes.into_inner().unwrap(),
        BTreeSet::from([
            "finished",
            "trunc-call",
            "trunc-text",
            "resent",
            "cut-retried"
        ])
    );

    let tb = Stream::build("b", false);
    let b_cls = Mutex::new(BTreeSet::new());
    let b_cases = [
        (tb.ends[1], Framing::Close),
        (tb.ends[2], Framing::ShortLen),
        (tb.ends[3], Framing::Chunked),
    ];
    std::thread::scope(|s| {
        for (i, (k, f)) in b_cases.into_iter().enumerate() {
            let (tb, b_cls) = (&tb, &b_cls);
            s.spawn(move || {
                b_cls
                    .lock()
                    .unwrap()
                    .insert(run_cut(100 + i, tb, k, f, vec![], false));
            });
        }
    });
    assert_eq!(
        b_cls.into_inner().unwrap(),
        BTreeSet::from(["finished", "resent"])
    );
}

#[test]
fn chunk_fragmentation_and_mid_reply_error_retry() {
    let t = Stream::build("frag", true);
    let pieces: Vec<usize> = std::iter::repeat_n([3, 7, 1, 11, 5], 40)
        .flatten()
        .collect();
    let full = Step::Ok(String::from_utf8(t.bytes.clone()).unwrap());
    let frag = Step::Cut(t.bytes.clone(), t.bytes.len(), Framing::ShortLen, pieces);
    let r1 = Env::new("w-frag", vec![full, ok("done")]).first("go");
    let e2 = Env::new("f-frag", vec![frag, ok("done")]);
    let r2 = e2.first("go");
    assert_eq!(e2.ran(), format!("{}\n", t.marker));
    assert_eq!(shape(&r2.events), shape(&r1.events));
    assert_eq!(r2.tail(), r1.tail());

    let failed = format!(
        "{}{}data: {OVERLOADED}\n\n{DONE}",
        content("partial "),
        call("e1", "never")
    );
    let f = || Step::Ok(failed.clone());
    let env = Env::new("err-recover", vec![f(), ok("whole"), ok("resumed")]).fast();
    let run = env.first("go");
    run.check(0, "stop");
    assert!(run.reqs.len() == 2 && run.reqs[0] == run.reqs[1] && env.ran().is_empty());
    assert_eq!(run.strs("message_done", "text"), ["whole"]);
    let exp = "the reply failed partway (backend reported an error (503): overloaded mid-reply) and is asked for again from its start";
    assert_eq!(run.strs("retry", "reason"), [exp]);
    env.resume(&run, &run.after);

    let env = Env::new("err-persist", vec![f(), f(), f(), ok("resumed")]).fast();
    let run = env.first("go");
    run.check(1, "error");
    assert!(
        run.reqs.len() == 3
            && run.count("message_done") + run.count("tool_start") == 0
            && env.ran().is_empty()
    );
    assert_eq!(
        run.strs("error", "message"),
        ["backend reported an error (503): overloaded mid-reply"]
    );
    assert_eq!(run.msgs().last().map(|m| m.role.as_str()), Some("user"));
    env.resume(&run, &run.after);
}

#[test]
fn a_capped_call_without_arguments_does_not_run() {
    let manifest = "name = \"write_marker\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo last >> ran.log\"]\nmutating = true\n";
    for (tag, reason, comp, stream, allowed) in [
        ("length", "length", 5, true, false),
        ("reported-cap", "tool_calls", 32, false, false),
        ("normal", "tool_calls", 5, true, true),
    ] {
        let calls = json!([
            {"index":0,"id":"first","type":"function","function":{"name":"bash","arguments":bash_args("first")}},
            {"index":1,"id":"last","type":"function","function":{"name":"write_marker"}},
        ]);
        let u = json!({"prompt_tokens":20,"completion_tokens":comp});
        let reply = if stream {
            let c1 = data(&chunk(json!({"tool_calls":calls}), Value::Null));
            let c3 = data(&json!({"choices":[],"usage":u}));
            Step::Ok(format!("{c1}{}{c3}{DONE}", fin_chunk(reason)))
        } else {
            let b = json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":reason}],"usage":u});
            st("200 OK", JSON_TYPE, b.to_string())
        };
        let env = Env::cfg(tag, r#","max_tokens":32"#, vec![reply, ok("done")]);
        env.ws.write(".openmax/tools/marker.toml", manifest);
        let run = env.first("run the tools");
        assert_eq!(env.ran(), if allowed { "first\nlast\n" } else { "first\n" });
        assert_eq!(run.stop(), "stop");
        let wire = json_parse(&run.reqs[1]);
        let msgs = wire["messages"].as_array().unwrap();
        let last = msgs.last().unwrap();
        assert_eq!(last["tool_call_id"], "last");
        assert_eq!(
            msgs[msgs.len() - 3]["tool_calls"][1]["function"]["arguments"],
            "{}"
        );
        if !allowed {
            assert!(last["content"]
                .as_str()
                .unwrap()
                .starts_with("Error: Not run: your reply reached the output limit"));
        }
    }
}

#[test]
fn http_transport_and_rate_limit_faults() {
    let slow = r#"{"error":{"message":"slow down"}}"#;
    let s500 = st(
        "500 Internal Server Error",
        JSON_TYPE,
        r#"{"error":{"message":"upstream exploded"}}"#,
    );
    let c503 = Step::Ok(format!("data: {OVERLOADED}\n\n{DONE}"));
    let s429 = st("429 Too Many Requests", JSON_TYPE, slow);
    let s429_2 = st(
        "429 Too Many Requests",
        "Content-Type: application/json\r\nRetry-After: 2\r\n",
        slow,
    );
    let s429_61 = st(
        "429 Too Many Requests",
        "Content-Type: application/json\r\nRetry-After: 61\r\n",
        slow,
    );
    let s429_q = st(
        "429 Too Many Requests",
        JSON_TYPE,
        r#"{"error":{"message":"out of credit","type":"insufficient_quota"}}"#,
    );
    let h500 = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n";
    let cut500 = Step::Raw(format!("{h500}{{\"error\":{{\"mes").into_bytes());
    let retry_cases = [
        (
            "status-500",
            s500,
            "500 Internal Server Error: upstream exploded",
            Some(8),
            950u64,
        ),
        (
            "chunk-503",
            c503,
            "error (503): overloaded mid-reply",
            Some(14),
            950,
        ),
        (
            "closed",
            Step::Raw(vec![]),
            "connection closed before message completed",
            None,
            0,
        ),
        (
            "429-floor",
            s429,
            "429 Too Many Requests: slow down",
            None,
            950,
        ),
        (
            "429-2s",
            s429_2,
            "429 Too Many Requests: slow down",
            None,
            1950,
        ),
    ];
    let fatal_cases = [
        ("cut-500", cut500, "backend returned 500 Internal Server Error: response body failed:"),
        ("429-61", s429_61, "backend returned 429 Too Many Requests: slow down (the server asks for a retry after 61s)"),
        ("429-quota", s429_q, "backend returned 429 Too Many Requests: out of credit"),
    ];
    std::thread::scope(|s| {
        for (tag, fault, reason, max_att, min_ms) in retry_cases {
            s.spawn(move || {
                let env = Env::new(tag, vec![fault, ok("recovered"), ok("resumed")]);
                let run = env.first("go");
                run.check(0, "stop");
                assert!(run.reqs.len() == 2 && run.strs("retry", "reason")[0].contains(reason));
                if let Some(m) = max_att {
                    assert_eq!(
                        run.events.iter().find(|e| e["type"] == "retry").unwrap()["max_attempts"],
                        m
                    );
                }
                if min_ms > 0 {
                    assert!(env.srv.gap_after(0) >= Duration::from_millis(min_ms));
                }
                assert_eq!(
                    run.msgs().iter().filter(|m| m.role == "assistant").count(),
                    1
                );
                env.resume(&run, &run.after);
            });
        }
        for (tag, fault, err) in fatal_cases {
            s.spawn(move || {
                let env = Env::new(tag, vec![fault, ok("resumed")]);
                let run = env.first("go");
                run.check(1, "error");
                assert!(
                    run.count("retry") == 0
                        && run.reqs.len() == 1
                        && run.strs("error", "message")[0].starts_with(err)
                );
                env.resume(&run, &run.after);
            });
        }
    });
}

#[test]
fn one_shot_json_sse_terminators_and_call_edge_cases() {
    let ans = "a bare answer ✓ 🦀";
    let term_cases = [
        (
            "finish-stop",
            cut_end(format!("{}{}", content("all"), fin_chunk("stop"))),
            "",
        ),
        (
            "finish-length",
            cut_end(format!("{}{}", content("cap"), fin_chunk("length"))),
            "",
        ),
        (
            "finish-calls",
            cut_end(format!("{}{}", call("f1", "fc"), fin_chunk("tool_calls"))),
            "fc\n",
        ),
        (
            "done-only",
            Step::Ok(format!("{}{DONE}", content("all"))),
            "",
        ),
        (
            "done-calls",
            Step::Ok(format!("{}{DONE}", call("d1", "dc"))),
            "dc\n",
        ),
    ];
    let bare_cases = [
        ("json", JSON_TYPE, ""),
        ("plain", "Content-Type: text/plain\r\n", "\n"),
        ("sse", "Content-Type: text/event-stream\r\n", "\n"),
    ];
    std::thread::scope(|s| {
        for (label, hdrs, nl) in bare_cases {
            s.spawn(move || {
                let r1 = format!("{}{nl}", json_reply(None, &[("j1", label)], "tool_calls"));
                let r2 = format!("{}{nl}", json_reply(Some(ans), &[], "stop"));
                let env = Env::new(
                    &format!("bare-{label}"),
                    vec![
                        st("200 OK", hdrs, r1),
                        st("200 OK", hdrs, r2),
                        ok("resumed"),
                    ],
                );
                let run = env.first("go");
                run.check(0, "stop");
                assert_eq!(env.ran(), format!("{label}\n"));
                assert_eq!(run.strs("message_done", "text"), ["", ans]);
                env.resume(&run, &run.after);
            });
        }
        s.spawn(|| {
            let body = json_reply(None, &[("j1", "never")], "tool_calls");
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 300\r\nConnection: close\r\n\r\n";
            let env = Env::new("one-shot-cut", vec![Step::Raw(format!("{head}{}", &body[..20]).into_bytes()), ok("resumed")]);
            let run = env.first("go");
            run.check(1, "error");
            assert!(run.count("retry") + run.count("tool_start") == 0 && env.ran().is_empty());
            assert!(run.strs("error", "message")[0].contains("response body failed"));
            env.resume(&run, &run.after);
        });
        for (tag, reply, ran) in term_cases {
            s.spawn(move || {
                let mut script = vec![reply];
                if !ran.is_empty() || tag == "finish-length" {
                    script.push(ok("after"));
                }
                script.push(ok("resumed"));
                let env = Env::new(tag, script);
                let run = env.first("go");
                run.check(0, "stop");
                assert!(run.count("retry") == 0 && env.ran() == ran);
                env.resume(&run, &run.after);
            });
        }
        s.spawn(|| {
            let bad = format!(
                "{}{}data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\"\n\n{DONE}",
                content("kept"),
                fin_chunk("stop")
            );
            let env = Env::new("corrupt-usage", vec![Step::Ok(bad), ok("resumed")]);
            let run = env.first("go");
            run.check(0, "stop");
            assert!(
                run.count("retry") + run.count("usage") == 0
                    && run.msgs().last().unwrap().content.as_deref() == Some("kept")
            );
            env.resume(&run, &run.after);
        });
        s.spawn(|| {
            let sec = format!("{}{}", content("again "), call("dup", "2"));
            let r2 = Step::Ok(format!("{sec}{}{DONE}", fin_chunk("tool_calls")));
            let env = Env::new(
                "dup",
                vec![ok_call("dup", "1"), r2, ok("third"), ok("resumed")],
            );
            let run = env.first("go");
            run.check(0, "stop");
            assert_eq!(env.ran(), "1\n2\n");
            assert_eq!(
                run.events
                    .iter()
                    .filter(|e| e["type"] == "tool_end" && e["call_id"] == "dup")
                    .count(),
                2
            );
            env.resume(&run, &run.after);

            let c = || cut_end(sec.clone());
            let env = Env::new(
                "dup-cut",
                vec![ok_call("dup", "1"), c(), c(), c(), ok("resumed")],
            )
            .fast();
            let run = env.first("go");
            run.check(1, "truncated");
            let last = run.msgs().pop().unwrap();
            assert!(
                env.ran() == "1\n"
                    && last.content.as_deref() == Some(TRUNC_STUB)
                    && last.tool_call_id.as_deref() == Some("dup")
            );
            env.resume(&run, &run.after);
        });
        s.spawn(|| {
            let args = [bash_args("i1"), bash_args("i2")];
            let piece = |head: bool| {
                let mk = |(id, a): (&str, &String)| {
                    let (f, r) = a.split_at(a.find(">>").unwrap());
                    json!({"id":id,"type":"function","function":{"name":"bash","arguments":if head { f } else { r }}})
                };
                let cs: Vec<Value> = [("i1", &args[0]), ("i2", &args[1])].into_iter().map(mk).collect();
                data(&chunk(json!({"tool_calls": cs}), Value::Null))
            };
            let body = format!("{}{}{}{DONE}", piece(true), piece(false), fin_chunk("tool_calls"));
            let env = Env::new("interleaved", vec![Step::Ok(body), ok("after"), ok("resumed")]);
            let run = env.first("go");
            run.check(0, "stop");
            let mut ran: Vec<_> = env.ran().lines().map(str::to_string).collect();
            ran.sort();
            assert_eq!(ran, ["i1", "i2"]);
            env.resume(&run, &run.after);
        });
    });
}

#[test]
fn steer_reaches_next_request_respects_gates_cancel_budget_and_mode_changes() {
    const WINDOW: usize = 16384;
    const ASK: &str = r#"{"cmd":"approval_mode","mode":"ask"}"#;

    // 1. Two steers + empty steer refused (the one `gated_stdio` ends with); ordered between tool_end and next budget.
    let open = Arc::new(AtomicBool::new(false));
    let env = Env::new(
        "steer",
        vec![gated(&open, sse_call("c1", "1")), ok("steered")],
    );
    let s_two = r#"{"cmd":"user","text":"and keep v1 working"}"#;
    let ev = env.gated_stdio(&open, &[STEER, s_two]);
    let at =
        |k: &str, f: &str, v: &str| ev.iter().position(|e| e["type"] == k && e[f] == v).unwrap();
    let (te, s1, s2, ans) = (
        at("tool_end", "call_id", "c1"),
        at("steer_accepted", "text", "use the v2 API"),
        at("steer_accepted", "text", "and keep v1 working"),
        at("message_done", "text", "steered"),
    );
    let b2 = ev.iter().rposition(|e| e["type"] == "budget").unwrap();
    assert!(
        te < s1 && s1 < s2 && s2 < b2 && b2 < ans && ev.last().unwrap()["stop_reason"] == "stop"
    );
    assert_eq!(
        ev.iter()
            .filter(|e| e["type"] == "protocol_error" && e["message"] == "user text is empty")
            .count(),
        1
    );
    let reqs = env.req_msgs();
    let tail = &reqs[1][reqs[1].len() - 3..];
    assert!(
        tail[0]["tool_call_id"] == "c1"
            && tail[1]["content"] == "use the v2 API"
            && tail[2]["content"] == "and keep v1 working"
    );

    // 2. Steer during text answer triggers one more request unless max_agent_iterations=1.
    for (cap, nreq) in [("", 2), (r#","max_agent_iterations":1"#, 1)] {
        let open = Arc::new(AtomicBool::new(false));
        let env = Env::cfg(
            "steer-stop",
            cap,
            vec![gated(&open, sse_text("first")), ok("steered")],
        );
        let ev = env.gated_stdio(&open, &[STEER]);
        assert_eq!(ev.last().unwrap()["stop_reason"], "stop");
        assert_eq!(env.req_msgs().len(), nreq);
        assert_eq!(ev.iter().any(|e| e["type"] == "steer_accepted"), nreq == 2);
    }

    // 3. Steer with prompt expansion gated by user_prompt_submit (blocked or cancelled).
    for (gate, stop) in [
        ("echo 'no v2 here'; exit 1", "stop"),
        ("touch gate-started; sleep 20", "cancelled"),
    ] {
        let open = Arc::new(AtomicBool::new(false));
        let env = Env::new(
            "steer-gate",
            vec![gated(&open, sse_text("first")), ok("again")],
        );
        let sc = format!("if grep -q 'v2 API'; then {gate}; fi; exit 0");
        let h = format!(
            "event = \"user_prompt_submit\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", {sc:?}]\n"
        );
        env.ws.write(".openmax/hooks/gate.toml", h);
        env.ws
            .write(".agents/prompts/api.md", "use the $ARGUMENTS API\n");
        let started = env.ws.project.join("gate-started");
        let ev = env.stdio(
            &|| env.srv.count() > 0,
            &[r#"{"cmd":"user","text":"/api v2"}"#, EMPTY_PROMPT],
            "protocol_error",
            &mut |stdin| {
                open.store(true, Ordering::SeqCst);
                if stop == "cancelled" {
                    assert!(wait_for(Duration::from_secs(20), || started.exists()));
                    writeln!(stdin, r#"{{"cmd":"cancel"}}"#).unwrap();
                }
            },
        );
        assert!(ev.last().unwrap()["stop_reason"] == stop && env.req_msgs().len() == 1);
        assert!(!ev
            .iter()
            .any(|e| e["type"] == "steer_accepted" || e["type"] == "error"));
        assert_eq!(
            ev.iter()
                .any(|e| e["type"] == "steer_blocked" && e["reason"] == "no v2 here"),
            stop == "stop"
        );
    }

    // 4. Cancel during tool drops waiting steer; budget_exhausted carries accepted steer into --continue once.
    let env = Env::new(
        "steer-cancel",
        vec![ok_call("c1", WAIT_MARKER), ok("steered")],
    );
    let gate = env.ws.project.join("gate");
    let ev = env.stdio(
        &|| env.ran().contains('1'),
        &[STEER, EMPTY_PROMPT, r#"{"cmd":"cancel"}"#],
        "protocol_error",
        &mut |_| std::fs::write(&gate, "").unwrap(),
    );
    assert!(
        ev.last().unwrap()["stop_reason"] == "cancelled"
            && !ev.iter().any(|e| e["type"] == "steer_accepted")
    );
    assert!(!env
        .saved(&ev)
        .iter()
        .any(|m| m.content.as_deref() == Some("use the v2 API")));

    let open = Arc::new(AtomicBool::new(false));
    let capped = format!(
        "{}{}{}{DONE}",
        call("c1", "1"),
        fin_chunk("tool_calls"),
        usage(WINDOW as u64)
    );
    let env = Env::cfg(
        "steer-budget",
        &format!(r#","max_agent_tokens":{WINDOW}"#),
        vec![gated(&open, capped), ok("answered")],
    );
    let ev = env.gated_stdio(&open, &[STEER]);
    assert_eq!(ev.last().unwrap()["stop_reason"], "budget_exhausted");
    assert_eq!(
        env.run(&["--continue"], &["go on"], &[], "after budget")
            .stop(),
        "stop"
    );
    let reqs = env.req_msgs();
    let sent = sent_pairs(&reqs, 1);
    let tool = reqs[1]
        .iter()
        .position(|m| m["tool_call_id"] == "c1")
        .unwrap();
    let steer = sent
        .iter()
        .position(|m| *m == (Some("user"), Some("use the v2 API")))
        .unwrap();
    let prompt = sent
        .iter()
        .position(|m| *m == (Some("user"), Some("go on")))
        .unwrap();
    assert!(
        tool + 1 == steer
            && steer < prompt
            && sent
                .iter()
                .filter(|m| m.1 == Some("use the v2 API"))
                .count()
                == 1
    );

    // 5. Mode change (ask) with steer and during blocking turn_end refusal.
    let env = Env::new(
        "steer-mode",
        vec![ok_call("c1", WAIT_MARKER), ok("steered")],
    );
    let h = "event = \"user_prompt_submit\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"if grep -q 'v2 API'; then touch steer-judged; fi; exit 0\"]\n";
    env.ws.write(".openmax/hooks/gate.toml", h);
    let gate = env.ws.project.join("gate");
    // The gate opens on the mode change's own event, which the binary prints
    // once the mode is saved and live, and it handles the steer sent ahead
    // of it first: a budget event is already waiting to be read by then, and
    // would open the gate before either had landed.
    let ev = env.stdio(
        &|| env.ran().contains('1'),
        &[STEER, ASK],
        "approval_mode",
        &mut |_| std::fs::write(&gate, "").unwrap(),
    );
    assert!(
        env.ws.project.join("steer-judged").exists() && ev.last().unwrap()["stop_reason"] == "stop"
    );
    let reqs = env.req_msgs();
    let sent = sent_pairs(&reqs, 1);
    assert_eq!(sent[sent.len() - 2], (Some("user"), Some("use the v2 API")));
    assert!(sent
        .last()
        .unwrap()
        .1
        .is_some_and(|c| c.starts_with("[execution policy: ask")));
    assert_disk_matches(&env, &ev, &sent, "steered");

    let env = Env::new("steer-refusal", vec![ok("first"), ok("steered")]);
    let ref_sc = "if [ ! -f refused ]; then touch refused; while [ ! -f gate ]; do sleep 0.01; done; echo 'run the tests'; exit 1; fi; exit 0";
    let vh = format!("event = \"turn_end\"\nblocking = true\ncommand = \"/bin/sh\"\nargs = [\"-c\", {ref_sc:?}]\n");
    env.ws.write(".openmax/hooks/verify.toml", vh);
    let (gate, refused) = (env.ws.project.join("gate"), env.ws.project.join("refused"));
    let ev = env.stdio(&|| refused.exists(), &[ASK], "approval_mode", &mut |_| {
        std::fs::write(&gate, "").unwrap()
    });
    assert_eq!(ev.last().unwrap()["stop_reason"], "stop");
    let reqs = env.req_msgs();
    let sent = sent_pairs(&reqs, 1);
    let disk = assert_disk_matches(&env, &ev, &sent, "steered");
    assert_eq!(
        disk.iter()
            .filter(|m| m.content.as_deref() == Some("run the tests"))
            .count(),
        1
    );
    let pos = sent
        .iter()
        .position(|m| m.1 == Some("run the tests"))
        .unwrap();
    assert!(sent[pos + 1]
        .1
        .is_some_and(|c| c.starts_with("[execution policy: ask")));
}

#[test]
fn idle_timeout_resends_or_truncates_by_progress() {
    let reas = |t: &str| data(&chunk(json!({"reasoning_content": t}), Value::Null));
    let fresh = format!(
        "{}{}{}{DONE}",
        reas("fresh"),
        content("thought twice"),
        fin_chunk("stop")
    );
    let ka = Step::Custom(Box::new(|stream, _| {
        put(stream, format!("{SSE_HEAD}\r\n").as_bytes());
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(250));
            put(stream, b": keepalive\n\n");
        }
        put(stream, sse_text("kept").as_bytes());
        false
    }));
    let fin = format!("{}{}", content("whole"), fin_chunk("stop"));
    let cases = [
        (
            "idle-no-status",
            vec![Step::Hold(None), ok("ok"), ok("resumed")],
            0,
            "stop",
            Some(format!("request failed: {SILENCE}")),
            None,
        ),
        (
            "idle-reason",
            vec![
                Step::Hold(Some(reas("abandoned"))),
                Step::Ok(fresh),
                ok("resumed"),
            ],
            0,
            "stop",
            Some(SILENCE.into()),
            Some("fresh"),
        ),
        (
            "idle-text",
            vec![Step::Hold(Some(content("partial"))), ok("resumed")],
            1,
            "truncated",
            None,
            None,
        ),
        (
            "idle-fin",
            vec![Step::Hold(Some(fin)), ok("resumed")],
            0,
            "stop",
            None,
            None,
        ),
        ("idle-ka", vec![ka, ok("resumed")], 0, "stop", None, None),
    ];
    std::thread::scope(|s| {
        for (tag, script, code, stop, retry, reasoning) in cases {
            s.spawn(move || {
                let env = Env::idle(tag, script);
                let run = env.first("go");
                run.check(code, stop);
                match retry {
                    Some(r) => assert_eq!(run.strs("retry", "reason"), [r.as_str()]),
                    None => assert_eq!(run.count("retry"), 0),
                }
                if let Some(exp_r) = reasoning {
                    assert_eq!(run.strs("thinking", "text"), ["abandoned", exp_r]);
                    assert_eq!(
                        run.msgs().pop().unwrap().reasoning_content.as_deref(),
                        Some(exp_r)
                    );
                }
                env.resume(&run, &run.after);
            });
        }
    });
}

#[test]
fn ceilings_prompt_chaining_named_sessions_and_retry_accounting() {
    // 1. Failed / capped prompt skips later prompts.
    let half = || cut_end(content("half"));
    let env = Env::new("chain", vec![half(), half(), half()]).fast();
    let run = env.run(&["--trust-project"], &["first", "second"], &[], "chain");
    check_contract(&run);
    run.check(1, "truncated");
    assert!(!run
        .msgs()
        .iter()
        .any(|m| m.content.as_deref() == Some("second")));

    for (reason, used, code, turns, reqs) in [("length", 32u64, 4, 1, 5), ("stop", 22, 0, 2, 2)] {
        let reply = format!(
            "{}{}{}{DONE}",
            content("first"),
            fin_chunk(reason),
            usage(used)
        );
        let mut script: Vec<Step> = (turns..=reqs).map(|_| Step::Ok(reply.clone())).collect();
        script.push(ok("second answer"));
        let env = Env::cfg(reason, r#","max_tokens":32"#, script);
        let run = env.run(&["--trust-project"], &["first", "second"], &[], reason);
        assert!(run.code == Some(code) && run.reqs.len() == reqs && run.count("done") == turns);
        assert_eq!(
            run.msgs()
                .iter()
                .any(|m| m.content.as_deref() == Some("second")),
            turns == 2
        );
    }

    // 2. Iteration & token ceilings exit 4, preserve settings, and resume cleanly.
    const WINDOW: usize = 16384;
    let env = Env::cfg(
        "cap",
        r#","max_agent_iterations":1"#,
        vec![ok_call("cap1", "capped"), ok("resumed")],
    );
    let run = env.first("go");
    run.check(4, "max_iterations");
    assert_eq!(env.ran(), "capped\n");
    env.resume(&run, &run.after);

    let w_str = WINDOW.to_string();
    for (flag, val, stop) in [
        ("--max-agent-iterations", "1", "max_iterations"),
        ("--max-agent-tokens", w_str.as_str(), "budget_exhausted"),
    ] {
        let reply = format!(
            "{}{}{}{DONE}",
            call("c1", "1"),
            fin_chunk("tool_calls"),
            usage(WINDOW as u64)
        );
        for json in [true, false] {
            let env = Env::new("ceil", vec![Step::Ok(reply.clone()), ok("past")]);
            let before = std::fs::read(env.ws.data.join("settings.json")).unwrap();
            let mut args = vec!["--trust-project", flag, val, "-p", "go"];
            if json {
                args.push("--json");
            }
            let out = env.raw(&args);
            assert!(
                out.code == Some(4)
                    && env.srv.count() == 1
                    && std::fs::read(env.ws.data.join("settings.json")).unwrap() == before
            );
            if json {
                assert_eq!(out.done_reason(), stop);
            } else {
                assert!(
                    out.err.contains(&format!("openmax: stopped ({stop}):"))
                        && out.err.contains(flag)
                );
            }
        }
    }

    // 3. Named --session resume, refusals, and torn JSONL tail recovery.
    let env = Env::new(
        "named",
        vec![
            ok("first"),
            ok("second"),
            ok("latest"),
            ok("named"),
            ok("other"),
        ],
    );
    let first = env.first("first q");
    let second = env.run(&[], &["second q"], &[], "newer");
    assert_eq!(
        env.run(&["--continue"], &["latest q"], &second.after, "latest")
            .sid,
        second.sid
    );
    let named = env.run(
        &["--session", &first.sid],
        &["named q"],
        &first.after,
        "named",
    );
    named.check(0, "stop");
    assert!(
        named.sid == first.sid
            && named.reqs[0].contains("first")
            && !named.reqs[0].contains("second q")
    );

    let mut c = env.cmd();
    c.args(["--stdio", "--session", &first.sid]);
    let mut child = spawn_piped(&mut c);
    writeln!(child.stdin.take().unwrap(), r#"{{"cmd":"quit"}}"#).unwrap();
    let lines = Out::from_output(finish(child)).events();
    assert!(
        lines[0]["session_id"] == first.sid
            && lines[0]["continued"] == true
            && lines[1]["messages"].to_string().contains("named")
    );

    let other = env.ws.base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let other_sid = env
        .ws
        .run_in(&other, &["--trust-project", "--json", "-p", "go"])
        .events()[0]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tr = env.transcript(&first.sid);
    let refuse = |args: &[&str], said: &str| {
        let out = env.ws.run(args);
        assert!(
            out.code == Some(2) && out.err.contains(said) && out.out.is_empty(),
            "{args:?}: {}",
            out.err
        );
    };
    refuse(
        &["--session", "no-such-session", "-p", "go"],
        "does not exist in this project",
    );
    refuse(
        &["--session", &other_sid, "--json", "-p", "go"],
        "belongs to another project",
    );
    let kept = std::fs::read(&tr).unwrap();
    std::fs::remove_file(&tr).unwrap();
    refuse(
        &["--session", &first.sid, "-p", "go"],
        "has no saved transcript to resume",
    );
    std::fs::write(&tr, b"not a message\n").unwrap();
    refuse(&["--session", &first.sid, "-p", "go"], "cannot be resumed:");
    std::fs::write(&tr, kept).unwrap();

    let env = Env::new("torn", vec![ok("whole"), ok("resumed")]);
    let run = env.first("go");
    let mut torn = run.after.clone();
    torn.extend_from_slice(br#"{"role":"assistant","content":"torn mid-wri"#);
    std::fs::write(env.transcript(&run.sid), &torn).unwrap();
    let resumed = env.resume(&run, &torn);
    assert!(
        !resumed.reqs[0].contains("torn mid-wri")
            && !String::from_utf8_lossy(&resumed.after).contains("torn mid-wri")
    );

    // 4. Cut-reply usage accounting, text-mode newline restart, and cancel during retry backoff.
    let whole = format!(
        "{}{}{}{DONE}",
        content("The answer is 42."),
        fin_chunk("stop"),
        usage(7)
    );
    let cut = || {
        cut_end(format!(
            "{}{}{}",
            content("The answer "),
            usage(3),
            content("is")
        ))
    };
    let never = Env::new("never-cut", vec![Step::Ok(whole.clone()), ok("resumed")]).first("go");
    let env = Env::new(
        "cut-once",
        vec![cut(), Step::Ok(whole.clone()), ok("resumed")],
    )
    .fast();
    let run = env.first("go");
    run.check(0, "stop");
    assert_eq!(run.tail(), never.tail());
    let comps: Vec<_> = run
        .events
        .iter()
        .filter(|e| e["type"] == "usage")
        .map(|e| e["completion_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(comps, [3, 7]);
    let ufile = env
        .ws
        .data
        .join("sessions")
        .join(format!("{}.usage.jsonl", run.sid));
    assert_eq!(std::fs::read_to_string(ufile).unwrap().lines().count(), 2);
    env.resume(&run, &run.after);

    let txt = Env::new("cut-txt", vec![cut(), Step::Ok(whole)])
        .fast()
        .raw(&["--trust-project", "-p", "go"]);
    assert!(
        txt.code == Some(0)
            && txt.out.trim_end() == "The answer is\nThe answer is 42."
            && txt.err.contains("retrying (2 of 3)")
    );

    let env = Env::new(
        "cut-cancel",
        vec![
            cut_end(format!("{}{}", content("half"), usage(3))),
            ok("never"),
        ],
    );
    let evs = env.stdio(&|| true, &[], "retry", &mut |stdin| {
        writeln!(stdin, r#"{{"cmd":"cancel"}}"#).unwrap()
    });
    assert!(evs.last().unwrap()["stop_reason"] == "cancelled" && env.srv.count() == 1);
    let c: Vec<_> = evs
        .iter()
        .filter(|e| e["type"] == "usage")
        .map(|e| e["completion_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(c, [3]);
    assert!(!env
        .saved(&evs)
        .iter()
        .any(|m| m.content.as_deref().is_some_and(|t| t.contains("half"))));
}
