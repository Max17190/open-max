#![allow(clippy::disallowed_methods)]
mod common;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use open_max_core::{
    client::{ChatClient, StreamDelta},
    config::{ReasoningEffort, Settings},
    providers::{self, WireApi},
    state::CancelToken,
    types::ChatMessage,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("openmax-effort-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Request {
    path: String,
    body: Vec<u8>,
}

async fn serve(replies: Vec<(u16, String)>) -> (String, tokio::task::JoinHandle<Vec<Request>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let job = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
            let mut records = Vec::new();
            for (status, reply) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0; 4096];
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]);
                        let length: usize = head.lines().find_map(|line| {
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                                .map(|value| value.trim().parse().unwrap())
                        }).unwrap();
                        if bytes.len() >= end + 4 + length {
                            records.push(Request {
                                path: head.split_whitespace().nth(1).unwrap().into(),
                                body: bytes[end + 4..end + 4 + length].to_vec(),
                            });
                            break;
                        }
                    }
                }
                socket.write_all(format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len(),
                ).as_bytes()).await.unwrap();
            }
            records
        }).await.expect("request fixture did not finish")
    });
    (base, job)
}

fn completed(wire: WireApi) -> String {
    match wire {
        WireApi::Anthropic => unreachable!("native Messages has a separate integration suite"),
        WireApi::ChatCompletions => format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]
            })
        ),
        WireApi::Responses => format!(
            "event: response.completed\ndata: {}\n\n",
            json!({
                "type":"response.completed","response":{"status":"completed","output":[{
                    "type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ok"}]
                }]}
            })
        ),
    }
}

fn tools() -> String {
    json!([{"type":"function","function":{"name":"inspect","description":"Read a path",
        "parameters":{"type":"object","properties":{"path":{"type":"string"}},
            "required":["path"],"additionalProperties":false}}}])
    .to_string()
}

fn client(dir: &Path, base: &str, wire: WireApi, effort: Option<ReasoningEffort>) -> ChatClient {
    let mut settings = Settings {
        base_url: base.into(),
        api_key: Some("fixture-only".into()),
        model: "fixture-model".into(),
        context_tokens: Some(8192),
        max_tokens: 128,
        temperature: Some(0.25),
        reasoning_effort: effort,
        ..Settings::default()
    };
    if wire == WireApi::Responses {
        std::fs::write(
            dir.join("providers.json"),
            json!({"providers":{"fixture":{
                "base_url":base,"api_key":"fixture-only","wire_api":"responses"
            }}})
            .to_string(),
        )
        .unwrap();
        settings.provider = Some("fixture".into());
    }
    let endpoint = providers::resolve(&settings, dir).unwrap();
    assert_eq!(endpoint.reasoning_effort, effort);
    let client = ChatClient::from_endpoint(&endpoint);
    assert_eq!(client.reasoning_effort, effort);
    client
}

#[tokio::test]
async fn explicit_effort_uses_each_protocol_without_changing_other_request_fields() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let scratch = Scratch::new();
        let levels = [
            None,
            Some("none"),
            Some("minimal"),
            Some("low"),
            Some("medium"),
            Some("high"),
            Some("xhigh"),
            Some("max"),
        ];
        let (base, server) = serve(levels.iter().map(|_| (200, completed(wire))).collect()).await;
        let messages = [
            ChatMessage::system("fixture instructions"),
            ChatMessage::user("fixture task"),
        ];
        for level in levels {
            let effort = level.map(|value| serde_json::from_value(json!(value)).unwrap());
            let client = client(&scratch.0, &base, wire, effort);
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                client.stream_chat(&messages, client.reply_reserve, &tools(), Arc::new(CancelToken::default()), |_| {}),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(result.content, "ok");
        }
        let records = server.await.unwrap();
        let mut default = None;
        for (request, level) in records.into_iter().zip(levels) {
            let mut body: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["temperature"], 0.25);
            assert_eq!(body["model"], "fixture-model");
            match wire {
                WireApi::Anthropic => unreachable!("native Messages has a separate integration suite"),
                WireApi::ChatCompletions => {
                    assert_eq!(request.path, "/chat/completions");
                    assert!(body.get("reasoning").is_none());
                    if let Some(level) = level {
                        assert_eq!(body["reasoning_effort"], level);
                    } else {
                        assert!(body.get("reasoning_effort").is_none());
                    }
                    body.as_object_mut().unwrap().remove("reasoning_effort");
                    assert_eq!(
                        body["messages"],
                        json!([
                            {"role":"system","content":"fixture instructions"},
                            {"role":"user","content":"fixture task"}
                        ])
                    );
                    assert_eq!(body["tools"], serde_json::from_str::<Value>(&tools()).unwrap());
                    assert_eq!(body["tool_choice"], "auto");
                }
                WireApi::Responses => {
                    assert_eq!(request.path, "/responses");
                    assert!(body.get("reasoning_effort").is_none());
                    if let Some(level) = level {
                        assert_eq!(body["reasoning"], json!({"effort":level}));
                    } else {
                        assert!(body.get("reasoning").is_none());
                    }
                    body.as_object_mut().unwrap().remove("reasoning");
                    assert_eq!(
                        body["input"][0],
                        json!({"role":"developer","content":"fixture instructions"})
                    );
                    assert_eq!(body["input"][1]["type"], "additional_tools");
                    assert_eq!(body["input"][1]["tools"][0]["name"], "inspect");
                    assert_eq!(body["input"][2], json!({"role":"user","content":"fixture task"}));
                }
            }
            if let Some(default) = &default {
                assert_eq!(&body, default);
            } else {
                default = Some(body);
            }
        }
    }
}

#[tokio::test]
async fn retry_preserves_the_exact_request_body_and_explicit_effort() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let scratch = Scratch::new();
        let (base, server) = serve(vec![
            (503, json!({"error":{"message":"temporarily unavailable"}}).to_string()),
            (200, completed(wire)),
        ])
        .await;
        let client = client(&scratch.0, &base, wire, Some(ReasoningEffort::High));
        let mut retries = 0;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.stream_chat(
                &[ChatMessage::user("fixture task")], client.reply_reserve,
                &tools(),
                Arc::new(CancelToken::default()),
                |delta| {
                    if matches!(delta, StreamDelta::Retry { .. }) {
                        retries += 1;
                    }
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.content, "ok");
        assert_eq!(retries, 1);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
    }
}

#[tokio::test]
async fn incompatible_endpoint_refuses_explicit_effort_before_request_serialization() {
    let scratch = Scratch::new();
    let mut settings = Settings {
        base_url: "https://api.anthropic.com/v1".into(),
        api_key: Some("fixture-only".into()),
        model: "fixture-model".into(),
        context_tokens: Some(8192),
        ..Settings::default()
    };
    assert!(providers::resolve(&settings, &scratch.0).is_ok());
    settings.reasoning_effort = Some(ReasoningEffort::High);
    assert!(matches!(
        providers::resolve(&settings, &scratch.0),
        Err(providers::ResolveError::ReasoningEffort(_))
    ));
    let mut client = ChatClient::new(settings.base_url, settings.api_key, settings.model, None, 128);
    client.reasoning_effort = settings.reasoning_effort;
    // Invalid tools also fail before transport if the endpoint preflight regresses.
    let error = client
        .stream_chat(
            &[ChatMessage::user("fixture task")], client.reply_reserve,
            "not-json",
            Arc::new(CancelToken::default()),
            |_| {},
        )
        .await
        .err()
        .unwrap();
    assert!(error.contains("reasoning"), "{error}");
}

#[tokio::test]
async fn custom_endpoint_rejections_keep_the_backend_error_without_changing_effort() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let scratch = Scratch::new();
        let message = "fixture model does not support the requested effort";
        let (base, server) = serve(vec![(400, json!({"error":{"message":message}}).to_string())]).await;
        let client = client(&scratch.0, &base, wire, Some(ReasoningEffort::High));
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            client.stream_chat(
                &[ChatMessage::user("fixture task")], client.reply_reserve,
                "[]",
                Arc::new(CancelToken::default()),
                |_| {},
            ),
        )
        .await
        .unwrap()
        .err()
        .unwrap();
        assert!(error.contains("400") && error.contains(message), "{error}");
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            if wire == WireApi::Responses {
                &body["reasoning"]["effort"]
            } else {
                &body["reasoning_effort"]
            },
            "high"
        );
    }
}

#[tokio::test]
async fn high_effort_raises_default_first_ask_and_falls_back_to_reserve_on_refusal() {
    use open_max_core::{config::ApprovalMode, sessions, state::Core, types::AgentEvent};

    let sse_ok = (
        200u16,
        "text/event-stream",
        format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"delta":{"content":"done"},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
        ),
    );
    let refused = (
        400u16,
        "application/json",
        json!({"error":{"message":"max_tokens exceeds server limit"}}).to_string(),
    );

    let run_case = |effort: Option<&'static str>, replies: Vec<(u16, &'static str, String)>| async move {
        let (url, requests) = common::recording_http_script(replies).await;
        let scratch = Scratch::new();
        let (data, project) = (scratch.0.join("data"), scratch.0.join("project"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let mut settings = json!({"provider": "fixture", "model": "m", "max_tokens": 4096});
        if let Some(level) = effort {
            settings["reasoning_effort"] = json!(level);
        }
        sessions::write_atomic(&data.join("settings.json"), settings.to_string()).unwrap();
        sessions::write_atomic(
            &data.join("providers.json"),
            json!({"providers":{"fixture":{"base_url":url,"api_key":"fixture-key","models":[{"id":"m","context_tokens":1_048_576,"max_tokens":131_072}]}}}).to_string(),
        ).unwrap();
        open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
        let (core, mut rx) = Core::new(data).unwrap();
        let id = sessions::create(&core, project.display().to_string()).unwrap().id;
        let events = common::drive_turn(&core, &mut rx, &id, &project, "solve").await;
        common::close(&core, &id).await;
        let limits: Vec<u64> = requests.lock().unwrap().iter()
            .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
            .collect();
        (limits, events)
    };

    // High, Medium, and Low open at 12,288; Minimal/unset stay at 4096; a 400 refusal falls back to 4096.
    let (high_limits, high_events) = run_case(Some("high"), vec![sse_ok.clone()]).await;
    assert_eq!(high_limits, vec![12_288]);
    assert!(high_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let (med_limits, _) = run_case(Some("medium"), vec![sse_ok.clone()]).await;
    assert_eq!(med_limits, vec![12_288]);

    let (low_limits, _) = run_case(Some("low"), vec![sse_ok.clone()]).await;
    assert_eq!(low_limits, vec![12_288]);

    let (min_limits, _) = run_case(Some("minimal"), vec![sse_ok.clone()]).await;
    assert_eq!(min_limits, vec![4096]);

    let (low_fallback_limits, _) = run_case(Some("low"), vec![refused.clone(), sse_ok.clone()]).await;
    assert_eq!(low_fallback_limits, vec![12_288, 4096]);

    let (fallback_limits, fallback_events) = run_case(Some("max"), vec![refused, sse_ok]).await;
    assert_eq!(fallback_limits, vec![12_288, 4096]);
    assert!(fallback_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}

#[tokio::test]
async fn high_effort_caps_thought_raises_at_double_while_giving_calls_full_room() {
    use open_max_core::{config::ApprovalMode, sessions, state::Core, types::AgentEvent};

    let json_reply = |body: Value| (200u16, "application/json", body.to_string());
    let cut_thought = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": "thinking..."}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
    }));
    let cut_call = json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"a.txt\",\"content\":\"cut"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 12_288}
    }));
    let ok_call = json_reply(json!({
        "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 50}
    }));
    let done = json_reply(json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}
    }));

    let run = |effort: &'static str, replies: Vec<(u16, &'static str, String)>| async move {
        let (url, requests) = common::recording_http_script(replies).await;
        let scratch = Scratch::new();
        let (data, project) = (scratch.0.join("data"), scratch.0.join("project"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        sessions::write_atomic(&data.join("settings.json"), json!({"provider": "fixture", "model": "m", "max_tokens": 4096, "reasoning_effort": effort}).to_string()).unwrap();
        sessions::write_atomic(
            &data.join("providers.json"),
            json!({"providers":{"fixture":{"base_url":url,"api_key":"fixture-key","models":[{"id":"m","context_tokens":1_048_576,"max_tokens":131_072}]}}}).to_string(),
        ).unwrap();
        open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
        let (core, mut rx) = Core::new(data).unwrap();
        let id = sessions::create(&core, project.display().to_string()).unwrap().id;
        let events = common::drive_turn(&core, &mut rx, &id, &project, "solve").await;
        common::close(&core, &id).await;
        let limits: Vec<u64> = requests.lock().unwrap().iter()
            .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_tokens"].as_u64().unwrap())
            .collect();
        (limits, events)
    };

    // High kept pure-thought cuts: cut #1 stays 12,288, cut #2 raises to 24,576 (keeping thought),
    // cut #3 hits 49,152 cumulative -> evicts & raises to 49,152, cut #4 stays capped at 49,152, uncut snaps back to 12,288.
    let (thought_limits, thought_events) = run("high", vec![
        cut_thought(12_288),
        cut_thought(12_288),
        cut_thought(24_576),
        cut_thought(49_152),
        ok_call.clone(),
        done.clone(),
    ]).await;
    assert_eq!(thought_limits, vec![12_288, 12_288, 24_576, 49_152, 49_152, 12_288]);
    assert!(thought_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    // Medium kept pure-thought cuts: cut #1 stays 12,288, cut #2 raises to 24,576 (keeping thought),
    // cut #3 reaches 49,152 -> evicts & escalates to 49,152, uncut snaps back to 12,288.
    let (med_limits, med_events) = run("medium", vec![
        cut_thought(12_288),
        cut_thought(12_288),
        cut_thought(24_576),
        ok_call.clone(),
        done.clone(),
    ]).await;
    assert_eq!(med_limits, vec![12_288, 12_288, 24_576, 49_152, 12_288]);
    let med_notes: Vec<&str> = med_events.iter().filter_map(|e| match e {
        AgentEvent::HarnessNote { text, .. } if text.starts_with("[reply cut:") => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(med_notes.len(), 3, "{med_notes:?}");
    assert!(med_notes[0].contains("continue from where it stopped, then act."), "cut #1 keeps partial thought calmly: {}", med_notes[0]);
    assert!(med_notes[1].contains("24576") && !med_notes[1].contains("circular thought was not retained"), "cut #2 raises to 24,576 while retaining thought: {}", med_notes[1]);
    assert!(med_notes[2].contains("circular thought was not retained") && med_notes[2].contains("49152"), "cut #3 evicts at 49,152 cumulative: {}", med_notes[2]);
    assert!(med_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    // A cut tool call still receives full 4x reply_room (49,152) for one retry, then returns to 12,288.
    let (call_limits, call_events) = run("high", vec![cut_call.clone(), ok_call.clone(), done.clone()]).await;
    assert_eq!(call_limits, vec![12_288, 49_152, 12_288]);
    assert!(call_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    // Low opens at 12,288, escalates pure-thought cuts 12,288 -> 24,576 -> 49,152, gives cut tool calls 4x reply_room (49,152),
    // and snaps back to 12,288 without latching.
    let (low_thought_limits, low_thought_events) = run("low", vec![
        cut_thought(12_288),
        cut_thought(12_288),
        cut_thought(24_576),
        ok_call.clone(),
        done.clone(),
    ]).await;
    assert_eq!(low_thought_limits, vec![12_288, 12_288, 24_576, 49_152, 12_288]);
    assert!(low_thought_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    let (low_call_limits, low_call_events) = run("low", vec![cut_call, ok_call.clone(), done.clone()]).await;
    assert_eq!(low_call_limits, vec![12_288, 49_152, 12_288]);
    assert!(low_call_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    // Switching from cut text (escalated to 98,304) to a kept cut pure thought clamps the next ask back to 12,288.
    let cut_text = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "x".repeat(used as usize * 4)}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": 0}}
    }));
    let (mixed_limits, mixed_events) = run("high", vec![
        cut_text(12_288),
        cut_text(49_152),
        cut_thought(98_304),
        ok_call.clone(),
        done.clone(),
    ]).await;
    assert_eq!(mixed_limits, vec![12_288, 49_152, 98_304, 12_288, 12_288]);
    assert!(mixed_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));

    // Hidden reasoning (>70% reasoning tokens, no returned reasoning field) with a short saved text fragment
    // escalates up to 2 steps (24,576 -> 49,152, never 98k), snaps back to 12,288 on uncut, and recovers cleanly.
    let cut_hidden_thought_with_text = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "Checking..."}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used.saturating_sub(10)}}
    }));
    let (hidden_limits, hidden_events) = run("high", vec![
        cut_hidden_thought_with_text(12_288),
        cut_hidden_thought_with_text(24_576),
        cut_hidden_thought_with_text(49_152),
        ok_call,
        done,
    ]).await;
    assert_eq!(hidden_limits, vec![12_288, 24_576, 49_152, 49_152, 12_288]);
    assert!(hidden_events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}

#[tokio::test]
async fn high_effort_unkept_thought_escalates_twice_to_49k_with_honest_note() {
    use open_max_core::{config::ApprovalMode, sessions, state::Core, types::AgentEvent};

    let sse = |ev: Value| (200u16, "text/event-stream", format!("data: {ev}\n\n"));
    let cut_unkept = |used: u64| sse(json!({
        "type": "response.incomplete",
        "response": {
            "status": "incomplete",
            "incomplete_details": {"reason": "max_output_tokens"},
            "output": [],
            "usage": {"input_tokens": 100, "output_tokens": used, "output_tokens_details": {"reasoning_tokens": used - 1}}
        }
    }));
    let ok_call = sse(json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "output": [{"type": "function_call", "call_id": "call_1", "name": "list_dir", "arguments": "{\"path\":\".\"}"}],
            "usage": {"input_tokens": 100, "output_tokens": 50}
        }
    }));
    let done = sse(json!({
        "type": "response.completed",
        "response": {
            "status": "completed",
            "output": [{"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "done"}]}],
            "usage": {"input_tokens": 100, "output_tokens": 10}
        }
    }));

    let (url, requests) = common::recording_http_script(vec![
        cut_unkept(12_288),
        cut_unkept(24_576),
        cut_unkept(49_152),
        ok_call,
        done,
    ]).await;
    let scratch = Scratch::new();
    let (data, project) = (scratch.0.join("data"), scratch.0.join("project"));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    sessions::write_atomic(&data.join("settings.json"), json!({"provider": "fixture", "model": "m", "max_tokens": 4096, "reasoning_effort": "high"}).to_string()).unwrap();
    sessions::write_atomic(
        &data.join("providers.json"),
        json!({"providers":{"fixture":{"base_url":url,"api_key":"fixture-key","wire_api":"responses","models":[{"id":"m","context_tokens":1_048_576,"max_tokens":131_072}]}}}).to_string(),
    ).unwrap();
    open_max_core::trust::grant_trust(&data, &project, ApprovalMode::Auto).unwrap();
    let (core, mut rx) = Core::new(data).unwrap();
    let id = sessions::create(&core, project.display().to_string()).unwrap().id;
    let events = common::drive_turn(&core, &mut rx, &id, &project, "solve").await;
    common::close(&core, &id).await;

    let limits: Vec<u64> = requests.lock().unwrap().iter()
        .map(|b| serde_json::from_str::<Value>(b).unwrap()["max_output_tokens"].as_u64().unwrap())
        .collect();
    assert_eq!(limits, vec![12_288, 24_576, 49_152, 49_152, 12_288]);
    let notes: Vec<&str> = events.iter().filter_map(|e| match e {
        AgentEvent::HarnessNote { text, .. } if text.starts_with("[reply cut:") => Some(text.as_str()),
        _ => None,
    }).collect();
    assert_eq!(notes, vec![
        "[reply cut: it reached max_tokens (12288) before any tool call and was not retained; the next reply may be up to 24576 tokens: skip long deliberation and act now.]",
        "[reply cut: it reached max_tokens (24576) before any tool call and was not retained; the next reply may be up to 49152 tokens: skip long deliberation and act now.]",
        "[reply cut: it reached max_tokens (49152) before any tool call and was not retained; skip long deliberation and act now.]",
    ]);
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Done { stop_reason } if stop_reason == "stop")));
}
