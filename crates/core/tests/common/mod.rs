#![allow(dead_code, clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use open_max_core::agent::start_turn;
use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage, ToolCall, ToolCallFunction};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod recording;
pub use recording::recording_http_with;

pub type WireReply = (u16, &'static str, String);

pub struct TempWorkspace {
    pub root: PathBuf,
    pub data: PathBuf,
    pub project: PathBuf,
}

impl TempWorkspace {
    pub fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("omx-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("project")).unwrap();
        let root = root.canonicalize().unwrap();
        Self { data: root.join("data"), project: root.join("project"), root }
    }

    pub fn bare(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("omx-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        Self { data: root.clone(), project: root.clone(), root }
    }

    pub fn write_project(&self, rel: &str, body: impl AsRef<[u8]>) {
        let path = self.project.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    pub fn write_data(&self, rel: &str, body: impl AsRef<[u8]>) {
        let path = self.data.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    pub fn write_settings(&self, settings: Value) {
        self.write_data("settings.json", settings.to_string());
    }

    pub fn write_providers(&self, providers: Value) {
        self.write_data("providers.json", providers.to_string());
    }

    pub fn trust(&self, mode: ApprovalMode) {
        open_max_core::trust::grant_trust(&self.data, &self.project, mode).unwrap();
    }

    pub fn configure_chat(&self, base_url: &str, mode: ApprovalMode, context_tokens: usize) {
        self.write_settings(json!({
            "base_url": base_url,
            "model": "scripted",
            "approval_mode": mode.as_str(),
            "context_tokens": context_tokens,
        }));
        self.trust(mode);
    }

    pub fn configure_provider(&self, base_url: &str, wire_api: &str, settings: Value) {
        self.write_settings(settings);
        self.write_providers(json!({
            "providers": { "fixture": { "base_url": base_url, "api_key": "fixture-key", "wire_api": wire_api } }
        }));
        self.trust(ApprovalMode::Auto);
    }

    pub fn core(&self) -> (Arc<Core>, tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>) {
        Core::new(self.data.clone()).unwrap()
    }

    pub fn core_session(&self) -> (Arc<Core>, tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>, String) {
        let (core, rx) = self.core();
        let id = sessions::create(&core, self.project.display().to_string()).unwrap().id;
        (core, rx, id)
    }

    pub fn init_git(&self) {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(&self.project)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(git(&["add", "."]).status.success());
        assert!(git(&["commit", "-q", "-m", "init"]).status.success());
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub async fn recording_endpoint(responses: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    recording_http(responses, false).await
}

pub async fn recording_responses(responses: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    recording_http(responses, true).await
}

async fn recording_http(responses: Vec<Value>, sse: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    let responses = responses.into_iter().map(|body| {
        let payload = body.to_string();
        if sse {
            (200, "text/event-stream", format!("data: {payload}\n\n"))
        } else {
            (200, "application/json", payload)
        }
    });
    recording_http_script(responses.collect()).await
}

pub async fn recording_http_script(responses: Vec<WireReply>) -> (String, Arc<Mutex<Vec<String>>>) {
    let mut replies = responses.into_iter();
    recording_http_with(replies.len(), move |_| replies.next().unwrap()).await
}

async fn read_http_request(sock: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let (mut buf, mut chunk, mut need) = (Vec::new(), [0u8; 8192], usize::MAX);
    while buf.len() < need {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let (usize::MAX, Some(end)) = (need, buf.windows(4).position(|w| w == b"\r\n\r\n")) {
            let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            need = end + 4 + length;
        }
    }
    let end = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let body_end = need.min(buf.len());
    Some((head, buf[end + 4..body_end].to_vec()))
}

pub struct RecordedRequest {
    pub head: String,
    pub path: String,
    pub body: Vec<u8>,
}

pub async fn serve_requests(
    replies: Vec<WireReply>,
    path_suffix: &str,
    chunk_size: usize,
    timeout_secs: u64,
) -> (String, tokio::task::JoinHandle<Vec<RecordedRequest>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}{path_suffix}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(timeout_secs), async move {
            let mut records = Vec::new();
            for (status, content_type, reply) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (head, body) = read_http_request(&mut sock).await.expect("complete HTTP request");
                let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                records.push(RecordedRequest { head, path, body });
                let ct = if content_type.is_empty() {
                    if reply.starts_with('{') { "application/json" } else { "text/event-stream" }
                } else {
                    content_type
                };
                let header = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                sock.write_all(header.as_bytes()).await.unwrap();
                if chunk_size == usize::MAX || chunk_size == 0 {
                    let _ = sock.write_all(reply.as_bytes()).await;
                } else {
                    for chunk in reply.as_bytes().chunks(chunk_size) {
                        if sock.write_all(chunk).await.is_err() {
                            break;
                        }
                    }
                }
            }
            records
        })
        .await
        .expect("request fixture deadline")
    });
    (base, task)
}

pub async fn recording_http_loop(
    mut reply: impl FnMut(&str) -> (&'static str, &'static str, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let record = bodies.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let Some((_, raw)) = read_http_request(&mut sock).await else { continue };
            let body = String::from_utf8_lossy(&raw).into_owned();
            let (status, ct, payload) = reply(&body);
            record.lock().unwrap().push(body);
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {ct}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), bodies)
}

pub async fn drive_turn(
    core: &Arc<Core>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>,
    session: &str,
    project: &Path,
    text: &str,
) -> Vec<AgentEvent> {
    drive_steered_turn(core, rx, session, project, text, None).await
}

pub async fn drive_steered_turn(
    core: &Arc<Core>,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>,
    session: &str,
    project: &Path,
    text: &str,
    mut steer: Option<&str>,
) -> Vec<AgentEvent> {
    start_turn(Arc::clone(core), session.into(), project.to_path_buf(), text.into()).unwrap();
    let mut events = Vec::new();
    loop {
        let envelope = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("turn finishes within 30s")
            .expect("event channel stays open");
        match &envelope.event {
            AgentEvent::ApprovalRequest { approval_id, .. } => {
                if let Some(text) = steer.take() {
                    core.steer(session, text.into()).unwrap();
                }
                core.respond_approval(approval_id, true);
            }
            AgentEvent::Done { .. } => {
                events.push(envelope.event);
                break;
            }
            _ => {}
        }
        events.push(envelope.event);
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while core.is_running(session) {
        assert!(std::time::Instant::now() < deadline, "session {session} still runs 10s after its Done event");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    events
}

pub async fn close(core: &Core, session: &str) {
    while sessions::detach(core, session).is_err() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub fn note_marker() -> String {
    format!("{}{}", open_max_core::prompt::NOTE_SEPARATOR, open_max_core::prompt::NOTE_HEADER)
}

pub fn chat_text(text: &str) -> Value {
    json!({
        "choices": [{
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop"
        }]
    })
}

pub fn chat_call(id: &str, name: &str, args: Value) -> Value {
    chat_calls(&[(id, name, args)])
}

pub fn chat_calls(calls: &[(&str, &str, Value)]) -> Value {
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| {
            json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": args.to_string() }
            })
        })
        .collect();
    json!({
        "choices": [{
            "message": { "role": "assistant", "content": "", "tool_calls": tool_calls },
            "finish_reason": "tool_calls"
        }]
    })
}

pub fn chat_sse(deltas: &[Value], finish: &str, usage: Value) -> WireReply {
    let mut body = String::new();
    for delta in deltas {
        body.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":delta,"finish_reason":null}]})));
    }
    body.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":{},"finish_reason":finish}]})));
    if !usage.is_null() {
        body.push_str(&format!("data: {}\n\n", json!({"choices":[],"usage":usage})));
    }
    body.push_str("data: [DONE]\n\n");
    (200, "text/event-stream", body)
}

pub fn chat_sse_answer(text: &str) -> WireReply {
    chat_sse(&[json!({"content": text})], "stop", Value::Null)
}

pub fn chat_sse_tool_delta(index: usize, id: &str, name: &str, arguments: &str) -> Value {
    json!({"tool_calls":[{"index":index,"id":id,"type":"function","function":{"name":name,"arguments":arguments}}]})
}

pub fn bad_request_reply(message: &str) -> WireReply {
    (
        400,
        "application/json",
        json!({"object":"error","message":message,"type":"BadRequestError","param":null,"code":400}).to_string(),
    )
}

pub fn length_refusal_reply(window: usize, input: usize, output: usize) -> WireReply {
    let total = input + output;
    bad_request_reply(&format!(
        "Requested token count exceeds the model's maximum context length of {window} tokens. You requested a total of {total} tokens: {input} tokens from the input messages and {output} tokens for the completion. Please reduce the number of tokens in the input messages or the completion to fit within the limit."
    ))
}

pub fn sse_event(value: Value) -> String {
    format!("event: {}\ndata: {value}\n\n", value["type"].as_str().unwrap())
}

pub fn tool_call_msg(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        kind: "function".into(),
        function: ToolCallFunction { name: name.into(), arguments: arguments.into() },
        extra_content: None,
    }
}

pub fn tool_exchange(id: &str, name: &str, arguments: &str, result: impl Into<String>) -> [ChatMessage; 2] {
    [ChatMessage::assistant(None, Some(vec![tool_call_msg(id, name, arguments)])), ChatMessage::tool(id, result)]
}

pub fn parse_bodies(bodies: &Arc<Mutex<Vec<String>>>) -> Vec<Value> {
    bodies.lock().unwrap().iter().map(|b| serde_json::from_str(b).unwrap()).collect()
}

pub fn tool_results(body: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(body).unwrap();
    v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_string())
        .collect()
}

pub fn first_tool_result(body: &str) -> String {
    tool_results(body).into_iter().next().expect("a tool result in transcript")
}

pub fn stop_reason(events: &[AgentEvent]) -> &str {
    match events.last().expect("turn emitted Done") {
        AgentEvent::Done { stop_reason } => stop_reason,
        other => panic!("ended with {other:?}"),
    }
}

pub fn tool_outcomes(events: &[AgentEvent]) -> Vec<(&str, bool, &str)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolEnd { call_id, ok, output, .. } => Some((call_id.as_str(), *ok, output.as_str())),
            _ => None,
        })
        .collect()
}

pub fn harness_notes(events: &[AgentEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::HarnessNote { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub fn error_messages(events: &[AgentEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}
