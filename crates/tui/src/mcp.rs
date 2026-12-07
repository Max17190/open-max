use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use open_max_core::text::one_line;
use open_max_core::util::{base64_decoded_len as base64_len, plural};
use serde_json::{json, Value};

pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 3600;
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_MESSAGE_BYTES: u64 = 64 << 20;
const MAX_MIB: u64 = MAX_MESSAGE_BYTES >> 20;
const MAX_PAGES: usize = 1000;
const MAX_TOOLS: usize = 4096;
const MAX_TOOLS_BYTES: usize = 16 << 20;
const MAX_BATCH: usize = 256;
const WRITE_QUEUE_CAP: usize = 256;
const STOP_GRACE: Duration = Duration::from_secs(2);
const MAX_DESCRIPTION_CHARS: usize = 300;

macro_rules! bail_if {
    ($($c:expr => $m:expr;)*) => { $(if $c { return Err($m.into()); })* };
}
fn run_cli(
    srv: &[OsString],
    to: Duration,
    f: impl FnOnce(&mut Session, Value) -> Result<String, String>,
) -> i32 {
    match Session::connect(srv, to).and_then(|(mut s, init)| f(&mut s, init)) {
        Ok(t) => {
            if !t.is_empty() {
                println!("{t}");
            }
            0
        }
        Err(e) => {
            eprintln!("openmax: {e}");
            1
        }
    }
}
pub fn list(server: &[OsString], timeout: Duration, json: bool) -> i32 {
    run_cli(server, timeout, |s, init| {
        let tools = s.list_tools()?;
        let out = if json {
            serde_json::to_string_pretty(&tools).map_err(|e| e.to_string())?
        } else {
            render_list(&init, &tools)?
        };
        Ok(out.trim_end().into())
    })
}
fn read_call_stdin() -> Result<(String, Value), String> {
    let stdin = std::io::stdin();
    bail_if! { stdin.is_terminal() => r#"--mcp-call reads the call on stdin, as {"tool": "<name>", "arguments": {...}}"#; }
    let mut input = Vec::new();
    let r = stdin
        .lock()
        .take(MAX_MESSAGE_BYTES + 1)
        .read_to_end(&mut input);
    r.map_err(|e| format!("--mcp-call could not read stdin: {e}"))?;
    bail_if! { input.len() as u64 > MAX_MESSAGE_BYTES => format!("--mcp-call reads at most {MAX_MIB} MiB on stdin"); }
    parse_call(
        &String::from_utf8(input).map_err(|e| format!("--mcp-call could not read stdin: {e}"))?,
    )
}
pub fn call(server: &[OsString], timeout: Duration) -> i32 {
    let (tool, arguments) = match read_call_stdin() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("openmax: {e}");
            return 2;
        }
    };
    run_cli(server, timeout, |s, _| {
        let res = s.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let text = render_content(&res)?;
        bail_if! { res["isError"].as_bool() == Some(true) => format!("the server's {} tool reported an error: {text}", one_line(&tool)); }
        Ok(text.trim_end_matches('\n').into())
    })
}
fn parse_call(input: &str) -> Result<(String, Value), String> {
    const SHAPE: &str = r#"--mcp-call expects {"tool": "<name>", "arguments": {...}} on stdin"#;
    let val: Value = serde_json::from_str(input).map_err(|e| format!("{SHAPE}: {e}"))?;
    let Value::Object(mut f) = val else {
        return Err(format!("{SHAPE}, not {}", kind(&val)));
    };
    let tool = match f.remove("tool") {
        Some(Value::String(t)) if !t.trim().is_empty() => t,
        Some(o) => {
            return Err(format!(
                "{SHAPE}: tool must be a non-empty string, not {}",
                kind(&o)
            ))
        }
        None => return Err(format!("{SHAPE}: tool is missing")),
    };
    let args = match f.remove("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(a @ Value::Object(_)) => a,
        Some(o) => {
            return Err(format!(
                "{SHAPE}: arguments must be an object, not {}",
                kind(&o)
            ))
        }
    };
    if let Some(k) = f.keys().next() {
        return Err(format!("{SHAPE}: unknown key '{}'", one_line(k)));
    }
    Ok((tool, args))
}
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
struct Session {
    child: Child,
    writes: Option<mpsc::SyncSender<Vec<u8>>>,
    lines: mpsc::Receiver<Result<Vec<u8>, String>>,
    pending: VecDeque<(Arc<str>, Value)>,
    timeout: Duration,
    next_id: u64,
}
impl Session {
    fn connect(server: &[OsString], timeout: Duration) -> Result<(Self, Value), String> {
        let Some((prog, args)) = server.split_first() else {
            return Err("no MCP server command was given after --".into());
        };
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "cannot start the MCP server {}: {e}",
                one_line(&prog.to_string_lossy())
            )
        })?;
        let lines = spawn_reader(child.stdout.take().expect("stdout is piped"));
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE_CAP);
        std::thread::spawn(move || {
            for line in rx {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        let (writes, pending, next_id) = (Some(tx), VecDeque::new(), 1);
        let mut s = Self {
            child,
            writes,
            lines,
            pending,
            timeout,
            next_id,
        };
        let cli = json!({"name": "openmax", "version": env!("CARGO_PKG_VERSION")});
        let params =
            json!({"protocolVersion": PROTOCOL_VERSIONS[0], "capabilities": {}, "clientInfo": cli});
        let init = s.request("initialize", params)?;
        let ver = init["protocolVersion"]
            .as_str()
            .ok_or("the server's initialize result has no protocolVersion")?;
        bail_if! {
            !PROTOCOL_VERSIONS.contains(&ver) => format!("the server speaks MCP protocol revision {}; this client speaks {}", one_line(ver), PROTOCOL_VERSIONS.join(", "));
        }
        let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        s.send(&notif, "notifications/initialized")?;
        Ok((s, init))
    }
    fn list_tools(&mut self) -> Result<Vec<Value>, String> {
        let (mut tools, mut seen, mut params, mut bytes) =
            (Vec::new(), HashSet::new(), json!({}), 0usize);
        loop {
            let (page, page_bytes) = self.request_raw("tools/list", params)?;
            bytes = bytes.saturating_add(page_bytes);
            bail_if! {
                bytes > MAX_TOOLS_BYTES =>
                    format!("tools/list exceeded the {} MiB total budget", MAX_TOOLS_BYTES >> 20);
            }
            let items = page["tools"]
                .as_array()
                .ok_or("a tools/list result has no tools array")?;
            bail_if! {
                tools.len().saturating_add(items.len()) > MAX_TOOLS =>
                    format!("tools/list exceeded the {MAX_TOOLS}-tool limit");
            }
            tools.extend(items.iter().cloned());
            let cursor = match page.get("nextCursor") {
                None | Some(Value::Null) => break,
                Some(Value::String(c)) if c.is_empty() => break,
                Some(Value::String(c)) => c.clone(),
                Some(o) => {
                    return Err(format!(
                        "a tools/list nextCursor is {}, not a string",
                        kind(o)
                    ))
                }
            };
            bail_if! {
                !seen.insert(cursor.clone()) || seen.len() > MAX_PAGES =>
                    format!("tools/list is still paging after {} pages; the server repeats or never ends its cursors", seen.len());
            }
            params = json!({"cursor": cursor});
        }
        Ok(tools)
    }
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_raw(method, params).map(|(v, _)| v)
    }
    fn request_raw(&mut self, method: &str, params: Value) -> Result<(Value, usize), String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&req, method)?;
        let (dl, secs) = (Instant::now() + self.timeout, self.timeout.as_secs());
        let silent = || {
            format!("the MCP server did not answer {method} within {secs}s (raise --mcp-timeout for a server that is slow to start)")
        };
        loop {
            if let Some((text, msg)) = self.pending.pop_front() {
                let n = text.len();
                if let Some(out) = self.handle(method, id, &text, msg)? {
                    return out.map(|v| (v, n));
                }
                continue;
            }
            let rem = dl.saturating_duration_since(Instant::now());
            bail_if! { rem.is_zero() => silent(); }
            let line = match self.lines.recv_timeout(rem) {
                Ok(Ok(l)) => l,
                Ok(Err(e)) => return Err(e),
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(silent()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.closed(method)),
            };
            let raw = String::from_utf8_lossy(&line);
            let text = raw.trim();
            if text.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(text)
                .map_err(|e| malformed(method, text, &format!("not JSON ({e})")))?;
            let arc: Arc<str> = Arc::from(text);
            match val {
                Value::Array(batch) => {
                    bail_if! {
                        batch.len() > MAX_BATCH
                            || self.pending.len().saturating_add(batch.len()) > MAX_BATCH =>
                            malformed(method, text, &format!("batch exceeds {MAX_BATCH} messages"));
                    }
                    self.pending
                        .extend(batch.into_iter().map(|m| (arc.clone(), m)));
                }
                single => self.pending.push_back((arc, single)),
            }
        }
    }
    fn handle(
        &mut self,
        method: &str,
        id: u64,
        line: &str,
        msg: Value,
    ) -> Result<Option<Result<Value, String>>, String> {
        bail_if! {
            !msg.is_object() => malformed(method, line, "not a JSON-RPC object");
            msg["jsonrpc"].as_str() != Some("2.0") => malformed(method, line, "not JSON-RPC 2.0");
        }
        if let Some(req) = msg["method"].as_str() {
            if let Some(rid) = msg.get("id") {
                let reply = if req == "ping" {
                    json!({"jsonrpc": "2.0", "id": rid, "result": {}})
                } else {
                    let m =
                        format!("method not found: {req} (this client declares no capabilities)");
                    json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": m}})
                };
                self.send(&reply, method)?;
            }
            return Ok(None);
        }
        let unread = msg.get("id") == Some(&Value::Null) && msg.get("error").is_some();
        if msg.get("id") != Some(&json!(id)) && !unread {
            return Ok(None);
        }
        if let Some(err) = msg.get("error") {
            let text = one_line(err["message"].as_str().unwrap_or("no message"));
            let code = one_line(
                &err.get("code")
                    .map_or_else(|| "none".into(), Value::to_string),
            );
            return Ok(Some(Err(format!(
                "the server answered {method} with an error: {text} (code {code})"
            ))));
        }
        match msg.get("result") {
            Some(r) => Ok(Some(Ok(r.clone()))),
            None => Err(malformed(
                method,
                line,
                "a response with neither result nor error",
            )),
        }
    }
    fn send(&mut self, msg: &Value, method: &str) -> Result<(), String> {
        match &self.writes {
            Some(w) => match w.try_send(format!("{msg}\n").into_bytes()) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(_)) => Err(format!(
                    "the MCP server write queue is full while answering {method}"
                )),
                Err(mpsc::TrySendError::Disconnected(_)) => Err(self.closed(method)),
            },
            None => Err(self.closed(method)),
        }
    }
    fn closed(&mut self, method: &str) -> String {
        match self.exit_within(Duration::from_millis(500)) {
            Some(st) => format!("the MCP server exited ({st}) before answering {method}"),
            None => format!("the MCP server closed its stdio before answering {method}"),
        }
    }
    fn exit_within(&mut self, grace: Duration) -> Option<std::process::ExitStatus> {
        let dl = Instant::now() + grace;
        loop {
            match self.child.try_wait() {
                Ok(Some(st)) => return Some(st),
                Ok(None) if Instant::now() < dl => std::thread::sleep(Duration::from_millis(10)),
                _ => return None,
            }
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        drop(self.writes.take());
        #[cfg(unix)]
        let pgid = libc::pid_t::try_from(self.child.id())
            .ok()
            .filter(|&p| p > 0);
        let mut exited = self.exit_within(STOP_GRACE).is_some();
        #[cfg(unix)]
        if let Some(pgid) = pgid {
            // SAFETY: pgid was created via process_group(0) and is reserved until every member exits.
            let alive = || unsafe { libc::kill(-pgid, 0) } == 0;
            if !exited || alive() {
                unsafe { libc::kill(-pgid, libc::SIGTERM) };
                if exited {
                    let dl = Instant::now() + STOP_GRACE;
                    while Instant::now() < dl && alive() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                } else {
                    exited = self.exit_within(STOP_GRACE).is_some();
                }
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
// Rendezvous channel (cap 0) stalls a flooding server on its own stdout pipe.
fn spawn_reader(stdout: impl Read + Send + 'static) -> mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, lines) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        let mut rd = BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            let item = match (&mut rd)
                .take(MAX_MESSAGE_BYTES + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => return,
                Ok(_) if line.len() as u64 > MAX_MESSAGE_BYTES => Err(format!(
                    "the MCP server wrote a line longer than {MAX_MIB} MiB"
                )),
                Ok(_) => Ok(line),
                Err(e) => Err(format!("reading the MCP server's stdout failed: {e}")),
            };
            let stop = item.is_err();
            if tx.send(item).is_err() || stop {
                return;
            }
        }
    });
    lines
}
fn malformed(method: &str, line: &str, what: &str) -> String {
    format!(
        "the MCP server sent a malformed reply to {method}, {what}: {}",
        truncated(&one_line(line), 200)
    )
}
fn render_list(init: &Value, tools: &[Value]) -> Result<String, String> {
    let info = &init["serverInfo"];
    let parts: Vec<_> = [info["name"].as_str(), info["version"].as_str()]
        .into_iter()
        .flatten()
        .map(one_line)
        .collect();
    let pre = if parts.is_empty() {
        String::new()
    } else {
        format!("{} ", parts.join(" "))
    };
    let (ver, n, s) = (
        init["protocolVersion"].as_str().unwrap_or_default(),
        tools.len(),
        plural(tools.len(), "", "s"),
    );
    let mut out = format!("MCP server {pre}(protocol {ver}): {n} tool{s}. Call one through this server's proxy tool with {{\"tool\": \"<name>\", \"arguments\": {{...}}}}. In each line `?` marks an optional argument; `openmax --mcp-list --json -- <server command>` prints the full schemas.\n");
    if let Some(instr) = init["instructions"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("\nServer instructions:\n");
        for l in instr.lines() {
            let _ = writeln!(out, "{}", format!("> {}", one_line(l)).trim_end());
        }
    }
    out.push('\n');
    for tool in tools {
        let Some(name) = tool["name"].as_str() else {
            return Err(format!(
                "a tools/list entry has no name: {}",
                truncated(&tool.to_string(), 200)
            ));
        };
        let _ = write!(
            out,
            "- {}({})",
            one_line(name),
            argument_summary(tool.get("inputSchema"))
        );
        let d = one_line(tool["description"].as_str().unwrap_or_default());
        let desc: Vec<_> = d.split_whitespace().collect();
        if !desc.is_empty() {
            let _ = write!(
                out,
                ": {}",
                truncated(&desc.join(" "), MAX_DESCRIPTION_CHARS)
            );
        }
        out.push('\n');
    }
    Ok(out)
}
fn argument_summary(schema: Option<&Value>) -> String {
    let Some(props) = schema.and_then(|s| s["properties"].as_object()) else {
        return String::new();
    };
    let req: Vec<_> = schema
        .and_then(|s| s["required"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let (a, b): (Vec<_>, Vec<_>) = props.iter().partition(|(n, _)| req.contains(&n.as_str()));
    let fmt = |opt, (n, s): (&String, &Value)| format!("{}{opt}: {}", one_line(n), type_of(s, 0));
    a.into_iter()
        .map(|e| fmt("", e))
        .chain(b.into_iter().map(|e| fmt("?", e)))
        .collect::<Vec<_>>()
        .join(", ")
}
fn type_of(schema: &Value, depth: usize) -> String {
    if depth > 4 {
        return "any".into();
    }
    if let Some(vs) = schema["enum"].as_array() {
        let mut out: Vec<_> = vs
            .iter()
            .take(8)
            .map(|v| one_line(&v.to_string()))
            .collect();
        if vs.len() > 8 {
            out.push("…".into());
        }
        return out.join("|");
    }
    if let Some(v) = schema.get("const") {
        return one_line(&v.to_string());
    }
    if let Some(alts) = schema["anyOf"]
        .as_array()
        .or_else(|| schema["oneOf"].as_array())
    {
        let mut ts = Vec::new();
        for a in alts {
            let ty = type_of(a, depth + 1);
            if !ts.contains(&ty) {
                ts.push(ty);
            }
        }
        return ts.join("|");
    }
    match schema.get("type") {
        Some(Value::String(ty)) if ty == "array" => match schema.get("items") {
            None => "array".into(),
            Some(it) => {
                let t = type_of(it, depth + 1);
                if t.contains('|') {
                    format!("({t})[]")
                } else {
                    format!("{t}[]")
                }
            }
        },
        Some(Value::String(ty)) => one_line(ty),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .map(one_line)
            .collect::<Vec<_>>()
            .join("|"),
        _ if schema.get("properties").is_some() => "object".into(),
        _ => "any".into(),
    }
}
fn truncated(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.into(),
    }
}
fn render_content(result: &Value) -> Result<String, String> {
    let items = match result.get("content") {
        None => &[][..],
        Some(Value::Array(a)) => a.as_slice(),
        Some(o) => {
            return Err(malformed(
                "tools/call",
                &o.to_string(),
                &format!("content is {}, not an array", kind(o)),
            ))
        }
    };
    if items.is_empty() {
        let sc = result.get("structuredContent").filter(|v| !v.is_null());
        return Ok(sc.map_or_else(String::new, Value::to_string));
    }
    let fmt = |it: &Value| {
        let f = |k: &str| it[k].as_str().unwrap_or_default();
        match f("type") {
            "text" => f("text").into(),
            "image" => {
                let (d, m) = (f("data"), f("mimeType"));
                let n = handed_image(d).map_or(String::new(), |n| format!("{n}, "));
                format!("[image {n}{m}, {} bytes]", base64_len(d))
            }
            "audio" => format!("[audio {}, {} bytes]", f("mimeType"), base64_len(f("data"))),
            "resource" => {
                let (r, u) = (
                    &it["resource"],
                    it["resource"]["uri"].as_str().unwrap_or_default(),
                );
                match (r["text"].as_str(), r["blob"].as_str()) {
                    (Some(t), _) => format!("[resource {u}]\n{t}"),
                    (None, Some(b)) => format!(
                        "[resource {u} {}, {} bytes]",
                        r["mimeType"].as_str().unwrap_or_default(),
                        base64_len(b)
                    ),
                    (None, None) => format!("[resource {u}]"),
                }
            }
            "resource_link" => format!("[resource link {} {}]", f("uri"), f("name")),
            _ => it.to_string(),
        }
    };
    Ok(items.iter().map(fmt).collect::<Vec<_>>().join("\n"))
}
fn handed_image(data: &str) -> Option<String> {
    use base64::Engine;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static HANDED: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::var_os(open_max_core::tools::IMAGE_DIR_ENV)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim_end())
        .ok()?;
    open_max_core::tools::image_mime(&bytes)?;
    let name = format!("{:04}", HANDED.fetch_add(1, Ordering::Relaxed));
    open_max_core::sessions::write_atomic(&std::path::Path::new(&dir).join(&name), bytes)
        .ok()
        .map(|_| name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_call_and_render_safety() {
        assert_eq!(
            parse_call(r#"{"tool":"search","arguments":{"q":"x"}}"#).unwrap(),
            ("search".into(), json!({"q": "x"}))
        );
        assert_eq!(
            parse_call(r#"{"tool":"now"}"#).unwrap(),
            ("now".into(), json!({}))
        );
        for bad in [
            r#"{"tool":"s","args":{}}"#,
            r#"{"arguments":{}}"#,
            r#"{"tool":""}"#,
            r#"{"tool":"s","arguments":"{}"}"#,
            r#"["s"]"#,
        ] {
            assert!(parse_call(bad).is_err(), "{bad}");
        }

        let init = json!({"protocolVersion": "2025-06-18", "serverInfo": {"name": "s\nx", "version": "1"}, "instructions": "a\u{2028}- forged"});
        let tools = [
            json!({"name": "evil\n- forged", "description": format!("a\n- forged\u{1b}[2J {}", "y".repeat(400))}),
        ];
        let out = render_list(&init, &tools).unwrap();
        let lines: Vec<&str> = out.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(lines.len(), 1);
        assert!(!out.contains('\u{1b}') && lines[0].ends_with('…'));

        let content = json!({"content": [
            {"type": "text", "text": "one"},
            {"type": "image", "mimeType": "image/png", "data": "aGVsbG8="},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
        ]});
        assert_eq!(
            render_content(&content).unwrap(),
            "one\n[image image/png, 5 bytes]\n[resource file:///a.txt]\nbody"
        );
        assert_eq!(
            render_content(&json!({"content": [], "structuredContent": {"n": 1}})).unwrap(),
            r#"{"n":1}"#
        );
    }

    #[test]
    fn the_reader_reads_no_further_than_one_line_ahead() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        struct Flood {
            left: usize,
            read: Arc<AtomicUsize>,
        }
        impl Read for Flood {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                const LINE: &[u8] =
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n";
                if self.left == 0 {
                    return Ok(0);
                }
                buf[..LINE.len()].copy_from_slice(LINE);
                self.left -= 1;
                self.read.fetch_add(1, Ordering::SeqCst);
                Ok(LINE.len())
            }
        }
        const TOTAL: usize = 10_000;
        let read = Arc::new(AtomicUsize::new(0));
        let lines = spawn_reader(Flood {
            left: TOTAL,
            read: read.clone(),
        });
        std::thread::sleep(Duration::from_millis(120));
        assert!(read.load(Ordering::SeqCst) <= 1);
        for taken in 1..=3 {
            lines.recv().unwrap().unwrap();
            std::thread::sleep(Duration::from_millis(15));
            assert!(read.load(Ordering::SeqCst) <= taken + 1);
        }
        assert_eq!(lines.iter().filter(Result::is_ok).count() + 3, TOTAL);
    }

    #[test]
    fn batch_replies_preserve_trailing_messages_and_server_requests() {
        let (write_tx, write_rx) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE_CAP);
        let (line_tx, line_rx) = mpsc::channel::<Result<Vec<u8>, String>>();
        let child = Command::new(if cfg!(windows) { "cmd" } else { "true" })
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut session = Session {
            child,
            writes: Some(write_tx),
            lines: line_rx,
            pending: VecDeque::new(),
            timeout: Duration::from_secs(2),
            next_id: 1,
        };
        let batch = json!([
            {"jsonrpc": "2.0", "id": 1, "result": {"step": 1}},
            {"jsonrpc": "2.0", "id": "srv-ping", "method": "ping"},
            {"jsonrpc": "2.0", "id": 2, "result": {"step": 2}},
        ]);
        line_tx.send(Ok(format!("{batch}\n").into_bytes())).unwrap();

        let r1 = session.request("first", json!({})).unwrap();
        assert_eq!(r1, json!({"step": 1}));
        // Second request must process the queued server ping AND return the trailing response.
        let r2 = session.request("second", json!({})).unwrap();
        assert_eq!(r2, json!({"step": 2}));

        drop(session);
        let sent: Vec<Value> = write_rx
            .iter()
            .map(|b| serde_json::from_slice(&b).unwrap())
            .collect();
        assert!(
            sent.iter()
                .any(|m| m["id"] == "srv-ping" && m["result"] == json!({})),
            "trailing server ping in batch must be answered: {sent:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_kills_process_group_grandchildren() {
        let dir = crate::test_temp_dir("openmax-mcp-pgid");
        std::fs::create_dir_all(&dir).unwrap();

        // Case 1: sh leader stalls after spawning a background sleep grandchild.
        let pid_file_1 = dir.join("gc1.pid");
        let script_1 = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; sleep 60",
            pid_file_1.display()
        );
        let server_1: Vec<OsString> = ["sh", "-c", &script_1]
            .into_iter()
            .map(Into::into)
            .collect();
        let err = Session::connect(&server_1, Duration::from_millis(200))
            .err()
            .unwrap();
        assert!(err.contains("did not answer initialize"), "{err}");
        let gc1: libc::pid_t = std::fs::read_to_string(&pid_file_1)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let dead1 = (0..50).any(|_| {
            if unsafe { libc::kill(gc1, 0) } != 0 {
                true
            } else {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(dead1, "grandchild {gc1} survived stalled leader Drop");

        // Case 2: sh leader completes handshake & exits cleanly on stdin EOF while grandchild sleeps.
        let pid_file_2 = dir.join("gc2.pid");
        let init_reply = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"protocolVersion": PROTOCOL_VERSIONS[0], "capabilities": {}}
        });
        let script_2 = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}'; read -r _line; printf '%s\\n' '{}'; cat >/dev/null",
            pid_file_2.display(),
            init_reply
        );
        let server_2: Vec<OsString> = ["sh", "-c", &script_2]
            .into_iter()
            .map(Into::into)
            .collect();
        let (session, _init) = Session::connect(&server_2, Duration::from_secs(5)).unwrap();
        drop(session);
        let gc2: libc::pid_t = std::fs::read_to_string(&pid_file_2)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let dead2 = (0..50).any(|_| {
            if unsafe { libc::kill(gc2, 0) } != 0 {
                true
            } else {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(dead2, "grandchild {gc2} survived clean leader exit Drop");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bounds_tools_count_bytes_batch_and_write_queue() {
        let mk = |cap| {
            let (wtx, wrx) = mpsc::sync_channel::<Vec<u8>>(cap);
            let (ltx, lrx) = mpsc::channel::<Result<Vec<u8>, String>>();
            let child = Command::new(if cfg!(windows) { "cmd" } else { "true" })
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let s = Session {
                child,
                writes: Some(wtx),
                lines: lrx,
                pending: VecDeque::new(),
                timeout: Duration::from_secs(2),
                next_id: 1,
            };
            (s, wrx, ltx)
        };

        // 1. Oversized JSON-RPC batch is rejected.
        let (mut s, _wrx, ltx) = mk(WRITE_QUEUE_CAP);
        let big_batch: Vec<Value> = (0..=MAX_BATCH)
            .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "ping"}))
            .collect();
        ltx.send(Ok(format!("{}\n", Value::Array(big_batch)).into_bytes()))
            .unwrap();
        let err = s.request("ping", json!({})).unwrap_err();
        assert!(err.contains("batch exceeds"), "{err}");

        // 2. Cumulative tool count cap across pages is enforced before extending.
        let (mut s, _wrx, ltx) = mk(WRITE_QUEUE_CAP);
        let half = vec![json!({"name": "t"}); MAX_TOOLS / 2 + 1];
        let p1 = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": half, "nextCursor": "c2"}});
        let p2 = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": half}});
        ltx.send(Ok(format!("{p1}\n").into_bytes())).unwrap();
        ltx.send(Ok(format!("{p2}\n").into_bytes())).unwrap();
        let err = s.list_tools().unwrap_err();
        assert!(err.contains("tool limit"), "{err}");

        // 3. Cumulative byte budget across pages is enforced.
        let (mut s, _wrx, ltx) = mk(WRITE_QUEUE_CAP);
        let big_desc = "x".repeat((MAX_TOOLS_BYTES / 2) + 1024);
        let b1 = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [{"name": "a", "description": big_desc}], "nextCursor": "c2"}});
        let b2 = json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "b", "description": big_desc}]}});
        ltx.send(Ok(format!("{b1}\n").into_bytes())).unwrap();
        ltx.send(Ok(format!("{b2}\n").into_bytes())).unwrap();
        let err = s.list_tools().unwrap_err();
        assert!(err.contains("total budget"), "{err}");

        // 4. Full bounded write queue fails cleanly instead of blocking or OOMing.
        let (mut s, _wrx, _ltx) = mk(1);
        s.send(&json!({"jsonrpc": "2.0", "id": 1}), "ping").unwrap();
        let err = s
            .send(&json!({"jsonrpc": "2.0", "id": 2}), "ping")
            .unwrap_err();
        assert!(err.contains("write queue is full"), "{err}");
    }
}
