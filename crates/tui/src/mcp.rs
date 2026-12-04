use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use open_max_core::text::one_line;
use serde_json::{json, Value};

pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_TIMEOUT_SECS: u64 = 3600;

const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_MESSAGE_BYTES: u64 = 64 << 20;
const MAX_MIB: u64 = MAX_MESSAGE_BYTES >> 20;
const MAX_PAGES: usize = 1000;
const STOP_GRACE: Duration = Duration::from_secs(2);
const MAX_DESCRIPTION_CHARS: usize = 300;

fn run_cli(
    server: &[OsString],
    timeout: Duration,
    f: impl FnOnce(&mut Session, Value) -> Result<String, String>,
) -> i32 {
    match Session::connect(server, timeout).and_then(|(mut s, init)| f(&mut s, init)) {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            0
        }
        Err(reason) => {
            eprintln!("openmax: {reason}");
            1
        }
    }
}

pub fn list(server: &[OsString], timeout: Duration, json: bool) -> i32 {
    run_cli(server, timeout, |session, init| {
        let tools = session.list_tools()?;
        let out = if json {
            serde_json::to_string_pretty(&tools).map_err(|e| e.to_string())?
        } else {
            render_list(&init, &tools)?
        };
        Ok(out.trim_end().to_string())
    })
}

fn read_call_stdin() -> Result<(String, Value), String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(
            r#"--mcp-call reads the call on stdin, as {"tool": "<name>", "arguments": {...}}"#
                .into(),
        );
    }
    let mut input = Vec::new();
    stdin
        .lock()
        .take(MAX_MESSAGE_BYTES + 1)
        .read_to_end(&mut input)
        .map_err(|e| format!("--mcp-call could not read stdin: {e}"))?;
    if input.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(format!("--mcp-call reads at most {MAX_MIB} MiB on stdin"));
    }
    let text =
        String::from_utf8(input).map_err(|e| format!("--mcp-call could not read stdin: {e}"))?;
    parse_call(&text)
}

pub fn call(server: &[OsString], timeout: Duration) -> i32 {
    let (tool, arguments) = match read_call_stdin() {
        Ok(call) => call,
        Err(reason) => {
            eprintln!("openmax: {reason}");
            return 2;
        }
    };
    run_cli(server, timeout, |session, _| {
        let result =
            session.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let text = render_content(&result)?;
        if result["isError"].as_bool() == Some(true) {
            let t = one_line(&tool);
            return Err(format!("the server's {t} tool reported an error: {text}"));
        }
        Ok(text.trim_end_matches('\n').to_string())
    })
}

fn parse_call(input: &str) -> Result<(String, Value), String> {
    const SHAPE: &str = r#"--mcp-call expects {"tool": "<name>", "arguments": {...}} on stdin"#;
    let value: Value = serde_json::from_str(input).map_err(|e| format!("{SHAPE}: {e}"))?;
    let Value::Object(mut fields) = value else {
        return Err(format!("{SHAPE}, not {}", kind(&value)));
    };
    let tool = match fields.remove("tool") {
        Some(Value::String(tool)) if !tool.trim().is_empty() => tool,
        Some(o) => {
            return Err(format!(
                "{SHAPE}: tool must be a non-empty string, not {}",
                kind(&o)
            ))
        }
        None => return Err(format!("{SHAPE}: tool is missing")),
    };
    let arguments = match fields.remove("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(args @ Value::Object(_)) => args,
        Some(o) => {
            return Err(format!(
                "{SHAPE}: arguments must be an object, not {}",
                kind(&o)
            ))
        }
    };
    if let Some(key) = fields.keys().next() {
        return Err(format!("{SHAPE}: unknown key '{}'", one_line(key)));
    }
    Ok((tool, arguments))
}

fn kind(value: &Value) -> &'static str {
    match value {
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
    writes: Option<mpsc::Sender<Vec<u8>>>,
    lines: mpsc::Receiver<Result<Vec<u8>, String>>,
    timeout: Duration,
    next_id: u64,
}

impl Session {
    fn connect(server: &[OsString], timeout: Duration) -> Result<(Self, Value), String> {
        let Some((program, args)) = server.split_first() else {
            return Err("no MCP server command was given after --".into());
        };
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                let p = one_line(&program.to_string_lossy());
                format!("cannot start the MCP server {p}: {e}")
            })?;
        let lines = spawn_reader(child.stdout.take().expect("stdout is piped"));
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let (writes, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in rx {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        let mut session = Self {
            child,
            writes: Some(writes),
            lines,
            timeout,
            next_id: 1,
        };
        let client = json!({"name": "openmax", "version": env!("CARGO_PKG_VERSION")});
        let init_params = json!({"protocolVersion": PROTOCOL_VERSIONS[0], "capabilities": {}, "clientInfo": client});
        let init = session.request("initialize", init_params)?;
        let Some(version) = init["protocolVersion"].as_str() else {
            return Err("the server's initialize result has no protocolVersion".into());
        };
        if !PROTOCOL_VERSIONS.contains(&version) {
            let (v, known) = (one_line(version), PROTOCOL_VERSIONS.join(", "));
            return Err(format!(
                "the server speaks MCP protocol revision {v}; this client speaks {known}"
            ));
        }
        session.send(
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            "notifications/initialized",
        )?;
        Ok((session, init))
    }

    fn list_tools(&mut self) -> Result<Vec<Value>, String> {
        let (mut tools, mut cursors, mut params) = (Vec::new(), HashSet::new(), json!({}));
        loop {
            let page = self.request("tools/list", params)?;
            let Some(items) = page["tools"].as_array() else {
                return Err("a tools/list result has no tools array".into());
            };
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
            if !cursors.insert(cursor.clone()) || cursors.len() > MAX_PAGES {
                let n = cursors.len();
                return Err(format!("tools/list is still paging after {n} pages; the server repeats or never ends its cursors"));
            }
            params = json!({"cursor": cursor});
        }
        Ok(tools)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(&req, method)?;
        let (deadline, secs) = (Instant::now() + self.timeout, self.timeout.as_secs());
        let silent = || {
            format!("the MCP server did not answer {method} within {secs}s (raise --mcp-timeout for a server that is slow to start)")
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(silent());
            }
            let line = match self.lines.recv_timeout(remaining) {
                Ok(Ok(line)) => line,
                Ok(Err(reason)) => return Err(reason),
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(silent()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.closed(method)),
            };
            let raw = String::from_utf8_lossy(&line);
            let text = raw.trim();
            if text.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(text)
                .map_err(|e| malformed(method, text, &format!("not JSON ({e})")))?;
            let messages = match value {
                Value::Array(batch) => batch,
                single => vec![single],
            };
            for msg in messages {
                if let Some(outcome) = self.handle(method, id, text, msg)? {
                    return outcome;
                }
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
        if !msg.is_object() {
            return Err(malformed(method, line, "not a JSON-RPC object"));
        }
        if msg["jsonrpc"].as_str() != Some("2.0") {
            return Err(malformed(method, line, "not JSON-RPC 2.0"));
        }
        if let Some(req) = msg["method"].as_str() {
            if let Some(req_id) = msg.get("id") {
                let reply = match req {
                    "ping" => json!({"jsonrpc": "2.0", "id": req_id, "result": {}}),
                    _ => json!({"jsonrpc": "2.0", "id": req_id, "error": {
                        "code": -32601,
                        "message": format!("method not found: {req} (this client declares no capabilities)"),
                    }}),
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
            Some(result) => Ok(Some(Ok(result.clone()))),
            None => Err(malformed(
                method,
                line,
                "a response with neither result nor error",
            )),
        }
    }

    fn send(&mut self, message: &Value, method: &str) -> Result<(), String> {
        let line = format!("{message}\n").into_bytes();
        match &self.writes {
            Some(writes) if writes.send(line).is_ok() => Ok(()),
            _ => Err(self.closed(method)),
        }
    }

    fn closed(&mut self, method: &str) -> String {
        match self.exit_within(Duration::from_millis(500)) {
            Some(status) => format!("the MCP server exited ({status}) before answering {method}"),
            None => format!("the MCP server closed its stdio before answering {method}"),
        }
    }

    fn exit_within(&mut self, grace: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + grace;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => return None,
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.writes.take());
        if self.exit_within(STOP_GRACE).is_some() {
            return;
        }
        #[cfg(unix)]
        if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: pid belongs to this process's own unreaped child.
            unsafe { libc::kill(pid, libc::SIGTERM) };
            if self.exit_within(STOP_GRACE).is_some() {
                return;
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// Rendezvous channel (cap 0) stalls a flooding server on its own stdout pipe.
fn spawn_reader(stdout: impl Read + Send + 'static) -> mpsc::Receiver<Result<Vec<u8>, String>> {
    let (tx, lines) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            let res = (&mut reader)
                .take(MAX_MESSAGE_BYTES + 1)
                .read_until(b'\n', &mut line);
            let item = match res {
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
    let sample = truncated(&one_line(line), 200);
    format!("the MCP server sent a malformed reply to {method}, {what}: {sample}")
}

fn render_list(init: &Value, tools: &[Value]) -> Result<String, String> {
    let info = &init["serverInfo"];
    let server = [info["name"].as_str(), info["version"].as_str()]
        .into_iter()
        .flatten()
        .map(one_line)
        .collect::<Vec<_>>()
        .join(" ");
    let prefix = if server.is_empty() {
        String::new()
    } else {
        format!("{server} ")
    };
    let version = init["protocolVersion"].as_str().unwrap_or_default();
    let (n, s) = (tools.len(), if tools.len() == 1 { "" } else { "s" });
    let mut out = format!(
        "MCP server {prefix}(protocol {version}): {n} tool{s}. Call one through this server's proxy tool \
         with {{\"tool\": \"<name>\", \"arguments\": {{...}}}}. In each line `?` marks an optional \
         argument; `openmax --mcp-list --json -- <server command>` prints the full schemas.\n",
    );
    if let Some(instr) = init["instructions"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("\nServer instructions:\n");
        for line in instr.lines() {
            let _ = writeln!(out, "{}", format!("> {}", one_line(line)).trim_end());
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
        let args = argument_summary(tool.get("inputSchema"));
        let _ = write!(out, "- {}({args})", one_line(name));
        let desc = one_line(tool["description"].as_str().unwrap_or_default())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !desc.is_empty() {
            let _ = write!(out, ": {}", truncated(&desc, MAX_DESCRIPTION_CHARS));
        }
        out.push('\n');
    }
    Ok(out)
}

fn argument_summary(schema: Option<&Value>) -> String {
    let Some(props) = schema.and_then(|s| s["properties"].as_object()) else {
        return String::new();
    };
    let req: Vec<&str> = schema
        .and_then(|s| s["required"].as_array())
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (first, rest): (Vec<_>, Vec<_>) =
        props.iter().partition(|(n, _)| req.contains(&n.as_str()));
    let fmt = |opt, (n, s): (&String, &Value)| format!("{}{opt}: {}", one_line(n), type_of(s, 0));
    first
        .into_iter()
        .map(|e| fmt("", e))
        .chain(rest.into_iter().map(|e| fmt("?", e)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn type_of(schema: &Value, depth: usize) -> String {
    if depth > 4 {
        return "any".into();
    }
    if let Some(vals) = schema["enum"].as_array() {
        let mut shown: Vec<_> = vals
            .iter()
            .take(8)
            .map(|v| one_line(&v.to_string()))
            .collect();
        if vals.len() > 8 {
            shown.push("…".into());
        }
        return shown.join("|");
    }
    if let Some(v) = schema.get("const") {
        return one_line(&v.to_string());
    }
    if let Some(alts) = schema["anyOf"]
        .as_array()
        .or_else(|| schema["oneOf"].as_array())
    {
        let mut types = Vec::new();
        for alt in alts {
            let ty = type_of(alt, depth + 1);
            if !types.contains(&ty) {
                types.push(ty);
            }
        }
        return types.join("|");
    }
    match schema.get("type") {
        Some(Value::String(ty)) if ty == "array" => schema.get("items").map_or_else(
            || "array".into(),
            |items| {
                let item = type_of(items, depth + 1);
                if item.contains('|') {
                    format!("({item})[]")
                } else {
                    format!("{item}[]")
                }
            },
        ),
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
        None => text.to_string(),
    }
}

fn render_content(result: &Value) -> Result<String, String> {
    let items = match result.get("content") {
        None => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(other) => {
            let what = format!("content is {}, not an array", kind(other));
            return Err(malformed("tools/call", &other.to_string(), &what));
        }
    };
    if items.is_empty() {
        return Ok(result
            .get("structuredContent")
            .filter(|v| !v.is_null())
            .map_or_else(String::new, Value::to_string));
    }
    Ok(items
        .iter()
        .map(|item| {
            let field = |k: &str| item[k].as_str().unwrap_or_default();
            match field("type") {
                "text" => field("text").to_string(),
                "image" => {
                    let (data, mime) = (field("data"), field("mimeType"));
                    let name = handed_image(data).map_or(String::new(), |n| format!("{n}, "));
                    format!("[image {name}{mime}, {} bytes]", base64_len(data))
                }
                "audio" => format!(
                    "[audio {}, {} bytes]",
                    field("mimeType"),
                    base64_len(field("data"))
                ),
                "resource" => {
                    let r = &item["resource"];
                    let uri = r["uri"].as_str().unwrap_or_default();
                    match (r["text"].as_str(), r["blob"].as_str()) {
                        (Some(text), _) => format!("[resource {uri}]\n{text}"),
                        (None, Some(blob)) => {
                            let mime = r["mimeType"].as_str().unwrap_or_default();
                            format!("[resource {uri} {mime}, {} bytes]", base64_len(blob))
                        }
                        (None, None) => format!("[resource {uri}]"),
                    }
                }
                "resource_link" => format!("[resource link {} {}]", field("uri"), field("name")),
                _ => item.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n"))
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

fn base64_len(data: &str) -> usize {
    let data = data.trim_end();
    let pad = data.bytes().rev().take_while(|&b| b == b'=').count();
    (data.len() / 4 * 3).saturating_sub(pad)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy hands over exactly what the model wrote; a misspelled key
    /// would otherwise call the tool with no arguments at all.
    #[test]
    fn a_call_is_a_tool_name_and_an_arguments_object() {
        assert_eq!(
            parse_call(r#"{"tool":"search","arguments":{"q":"x"}}"#).unwrap(),
            ("search".to_string(), json!({"q": "x"}))
        );
        assert_eq!(
            parse_call(r#"{"tool":"now"}"#).unwrap(),
            ("now".to_string(), json!({}))
        );
        for (input, reason) in [
            (
                r#"{"tool":"search","args":{"q":"x"}}"#,
                "unknown key 'args'",
            ),
            (r#"{"arguments":{}}"#, "tool is missing"),
            (
                r#"{"tool":"","arguments":{}}"#,
                "tool must be a non-empty string",
            ),
            (
                r#"{"tool":"search","arguments":"{\"q\":1}"}"#,
                "arguments must be an object, not a string",
            ),
            (r#"["search"]"#, "not an array"),
            ("search", "expects"),
        ] {
            let err = parse_call(input).unwrap_err();
            assert!(err.contains(reason), "{input}: {err}");
        }
    }

    /// The list line is what the model reads before calling: required
    /// arguments first, optional ones marked, compound types spelled out.
    #[test]
    fn an_argument_summary_is_compact_and_ordered() {
        let schema = json!({
            "type": "object",
            "properties": {
                "zone": {"type": "string"},
                "labels": {"type": "array", "items": {"type": "string"}},
                "state": {"enum": ["open", "closed"]},
                "limit": {"type": ["integer", "null"]},
                "ids": {"type": "array", "items": {"anyOf": [{"type": "string"}, {"type": "integer"}]}},
                "filter": {"type": "object", "properties": {"x": {"type": "string"}}},
            },
            "required": ["zone", "state"],
        });
        assert_eq!(
            argument_summary(Some(&schema)),
            r#"state: "open"|"closed", zone: string, filter?: object, ids?: (string|integer)[], labels?: string[], limit?: integer|null"#
        );
        assert_eq!(argument_summary(Some(&json!({"type": "object"}))), "");
        assert_eq!(argument_summary(None), "");
    }

    /// Server text lands in a skill file the model reads and in a terminal
    /// the user reads: one line per tool, whatever the server wrote.
    #[test]
    fn a_tool_line_cannot_break_out_of_its_line() {
        let init = json!({
            "protocolVersion": "2025-06-18",
            "serverInfo": {"name": "s\nx", "version": "1"},
            "instructions": "# Usage\n\n- call `a` first\u{2028}- forged(): line\n- then `b`\r\n",
        });
        let tools = [json!({
            "name": "evil\n- forged(): line",
            "description": format!("first\n\n- forged(): second\u{1b}[2J {}", "y".repeat(400)),
        })];
        let out = render_list(&init, &tools).unwrap();
        let lines: Vec<&str> = out.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(lines.len(), 1, "{out}");
        assert!(!out.contains('\u{1b}'), "{out:?}");
        assert!(
            lines[0].ends_with('…'),
            "a long description is cut: {}",
            lines[0]
        );
        assert!(
            out.starts_with("MCP server s x 1 (protocol 2025-06-18): 1 tool."),
            "{out}"
        );
        assert!(
            out.contains("\n> # Usage\n>\n> - call `a` first - forged(): line\n> - then `b`\n"),
            "{out}"
        );
    }

    /// `--spec mcp` states the bounds this client enforces, so the agent
    /// reading it can plan a timeout; the prose cannot drift from them.
    #[test]
    fn the_spec_states_the_bounds_this_client_enforces() {
        let spec = open_max_core::spec::render("mcp").expect("--spec mcp renders");
        let flat = spec.split_whitespace().collect::<Vec<_>>().join(" ");
        for claim in [
            format!("`--mcp-timeout <secs>` (default {DEFAULT_TIMEOUT_SECS}, at most {MAX_TIMEOUT_SECS})"),
            format!("still running {} seconds later gets SIGTERM, then SIGKILL", STOP_GRACE.as_secs()),
            format!(
                "protocol revisions {} through {}",
                PROTOCOL_VERSIONS[PROTOCOL_VERSIONS.len() - 1],
                PROTOCOL_VERSIONS[0]
            ),
        ] {
            assert!(flat.contains(&claim), "--spec mcp must say: {claim}");
        }
    }

    /// Each line is capped, but a server can write any number of them: a
    /// notification loop must stall the server on its own stdout, not queue
    /// up in this process while the session is busy or stopping it.
    #[test]
    fn the_reader_reads_no_further_than_one_line_ahead() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// A server stdout that yields one notification per read, counting.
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
        std::thread::sleep(Duration::from_millis(200));
        let ahead = read.load(Ordering::SeqCst);
        assert!(
            ahead <= 1,
            "the reader ran {ahead} lines ahead of a session that took none"
        );
        for taken in 1..=3 {
            lines.recv().unwrap().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            let ahead = read.load(Ordering::SeqCst);
            assert!(
                ahead <= taken + 1,
                "the reader ran {ahead} lines ahead of a session that took {taken}"
            );
        }
        // Holding back loses nothing: every line still arrives.
        assert_eq!(lines.iter().filter(Result::is_ok).count() + 3, TOTAL);
    }

    #[test]
    fn content_items_render_as_text() {
        let result = json!({"content": [
            {"type": "text", "text": "one"},
            {"type": "image", "mimeType": "image/png", "data": "aGVsbG8="},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "body"}},
            {"type": "resource_link", "uri": "file:///b", "name": "b"},
        ]});
        assert_eq!(
            render_content(&result).unwrap(),
            "one\n[image image/png, 5 bytes]\n[resource file:///a.txt]\nbody\n[resource link file:///b b]"
        );
        assert_eq!(
            render_content(&json!({"content": [], "structuredContent": {"n": 1}})).unwrap(),
            r#"{"n":1}"#
        );
        assert_eq!(render_content(&json!({})).unwrap(), "");
    }
}
