#![allow(clippy::disallowed_methods)]
mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::{
    chat_sse_answer, close, drive_turn, harness_notes, parse_bodies, recording_http_script,
    serve_requests, stop_reason, TempWorkspace, WireReply,
};
use open_max_core::{
    client::{ChatClient, StreamDelta},
    config::{ApprovalMode, ReasoningEffort, Settings},
    providers::{self, WireApi},
    state::CancelToken,
    types::{AgentEvent, ChatMessage},
};
use serde_json::{json, Value};

fn completed(wire: WireApi) -> String {
    match wire {
        WireApi::Anthropic => unreachable!(),
        WireApi::ChatCompletions => format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]})),
        WireApi::Responses => format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ok"}]}]}})
        ),
    }
}

fn tools() -> String {
    json!([{"type":"function","function":{"name":"inspect","description":"Read a path",
        "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}}}]).to_string()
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
        std::fs::write(dir.join("providers.json"), json!({"providers":{"fixture":{"base_url":base,"api_key":"fixture-only","wire_api":"responses"}}}).to_string()).unwrap();
        settings.provider = Some("fixture".into());
    }
    let endpoint = providers::resolve(&settings, dir).unwrap();
    assert_eq!(endpoint.reasoning_effort, effort);
    let client = ChatClient::from_endpoint(&endpoint);
    assert_eq!(client.reasoning_effort, effort);
    client
}

async fn run_checkpoint(
    effort: Option<&str>,
    max_tokens: usize,
    wire: Option<&str>,
    replies: Vec<WireReply>,
) -> (Vec<u64>, Vec<AgentEvent>) {
    let (url, requests) = recording_http_script(replies).await;
    let ws = TempWorkspace::new("effort-checkpoint");
    let mut settings = json!({"provider": "fixture", "model": "m", "max_tokens": max_tokens});
    if let Some(level) = effort {
        settings["reasoning_effort"] = json!(level);
    }
    let mut provider = json!({"base_url": url, "api_key": "fixture-key", "models": [{"id": "m", "context_tokens": 1_048_576, "max_tokens": 131_072}]});
    if let Some(w) = wire {
        provider["wire_api"] = json!(w);
    }
    ws.write_settings(settings);
    ws.write_providers(json!({"providers": {"fixture": provider}}));
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "solve").await;
    close(&core, &id).await;
    let field = if wire == Some("responses") { "max_output_tokens" } else { "max_tokens" };
    let limits = parse_bodies(&requests).iter().map(|b| b[field].as_u64().unwrap()).collect();
    (limits, events)
}

#[tokio::test]
async fn explicit_effort_uses_each_protocol_without_changing_other_request_fields() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let ws = TempWorkspace::bare("effort");
        let levels = [None, Some("none"), Some("minimal"), Some("low"), Some("medium"), Some("high"), Some("xhigh"), Some("max")];
        let (base, server) = serve_requests(levels.iter().map(|_| (200, "text/event-stream", completed(wire))).collect(), "", usize::MAX, 10).await;
        let messages = [ChatMessage::system("fixture instructions"), ChatMessage::user("fixture task")];
        for level in levels {
            let effort = level.map(|v| serde_json::from_value(json!(v)).unwrap());
            let c = client(&ws.root, &base, wire, effort);
            let res = tokio::time::timeout(Duration::from_secs(3), c.stream_chat(&messages, c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |_| {})).await.unwrap().unwrap();
            assert_eq!(res.content, "ok");
        }
        let mut default = None;
        for (req, level) in server.await.unwrap().into_iter().zip(levels) {
            let mut body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!((body["temperature"].as_f64(), body["model"].as_str()), (Some(0.25), Some("fixture-model")));
            match wire {
                WireApi::Anthropic => unreachable!(),
                WireApi::ChatCompletions => {
                    assert_eq!(req.path, "/chat/completions");
                    assert!(body.get("reasoning").is_none());
                    assert_eq!(body.get("reasoning_effort").and_then(Value::as_str), level);
                    body.as_object_mut().unwrap().remove("reasoning_effort");
                    assert_eq!(body["messages"], json!([{"role":"system","content":"fixture instructions"},{"role":"user","content":"fixture task"}]));
                    assert_eq!(body["tools"], serde_json::from_str::<Value>(&tools()).unwrap());
                    assert_eq!(body["tool_choice"], "auto");
                }
                WireApi::Responses => {
                    assert_eq!(req.path, "/responses");
                    assert!(body.get("reasoning_effort").is_none());
                    assert_eq!(body.get("reasoning"), level.map(|l| json!({"effort": l})).as_ref());
                    body.as_object_mut().unwrap().remove("reasoning");
                    assert_eq!(body["input"][0], json!({"role":"developer","content":"fixture instructions"}));
                    assert_eq!((body["input"][1]["type"].as_str(), body["input"][1]["tools"][0]["name"].as_str()), (Some("additional_tools"), Some("inspect")));
                    assert_eq!(body["input"][2], json!({"role":"user","content":"fixture task"}));
                }
            }
            if let Some(d) = &default { assert_eq!(&body, d); } else { default = Some(body); }
        }
    }
}

#[tokio::test]
async fn retry_preserves_the_exact_request_body_and_explicit_effort() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let ws = TempWorkspace::bare("effort-retry");
        let (base, server) = serve_requests(
            vec![(503, "text/event-stream", json!({"error":{"message":"temporarily unavailable"}}).to_string()), (200, "text/event-stream", completed(wire))],
            "",
            usize::MAX,
            10,
        )
        .await;
        let c = client(&ws.root, &base, wire, Some(ReasoningEffort::High));
        let mut retries = 0;
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            c.stream_chat(&[ChatMessage::user("fixture task")], c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| {
                if matches!(d, StreamDelta::Retry { .. }) { retries += 1; }
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!((res.content.as_str(), retries), ("ok", 1));
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].body, reqs[1].body);
    }
}

#[tokio::test]
async fn incompatible_endpoint_refuses_explicit_effort_before_request_serialization() {
    let ws = TempWorkspace::bare("effort-incompat");
    let mut settings = Settings {
        base_url: "https://api.anthropic.com/v1".into(),
        api_key: Some("fixture-only".into()),
        model: "fixture-model".into(),
        context_tokens: Some(8192),
        ..Settings::default()
    };
    assert!(providers::resolve(&settings, &ws.root).is_ok());
    settings.reasoning_effort = Some(ReasoningEffort::High);
    assert!(matches!(providers::resolve(&settings, &ws.root), Err(providers::ResolveError::ReasoningEffort(_))));
    let mut c = ChatClient::new(settings.base_url, settings.api_key, settings.model, None, 128);
    c.reasoning_effort = settings.reasoning_effort;
    let err = c.stream_chat(&[ChatMessage::user("fixture task")], c.reply_reserve, "not-json", Arc::new(CancelToken::default()), |_| {}).await.err().unwrap();
    assert!(err.contains("reasoning"), "{err}");
}

#[tokio::test]
async fn custom_endpoint_rejections_keep_the_backend_error_without_changing_effort() {
    for wire in [WireApi::ChatCompletions, WireApi::Responses] {
        let ws = TempWorkspace::bare("effort-reject");
        let message = "fixture model does not support the requested effort";
        let (base, server) = serve_requests(vec![(400, "text/event-stream", json!({"error":{"message":message}}).to_string())], "", usize::MAX, 10).await;
        let c = client(&ws.root, &base, wire, Some(ReasoningEffort::High));
        let err = tokio::time::timeout(Duration::from_secs(3), c.stream_chat(&[ChatMessage::user("fixture task")], c.reply_reserve, "[]", Arc::new(CancelToken::default()), |_| {})).await.unwrap().err().unwrap();
        assert!(err.contains("400") && err.contains(message), "{err}");
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 1);
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(if wire == WireApi::Responses { &body["reasoning"]["effort"] } else { &body["reasoning_effort"] }, "high");
    }
}

#[tokio::test]
async fn soft_checkpoint_4k_starts_all_efforts_at_4k_and_falls_back_on_refusal() {
    let sse_ok = chat_sse_answer("done");
    let refused = (400, "application/json", json!({"error":{"message":"max_tokens exceeds server limit"}}).to_string());

    for (effort, expected) in [
        (Some("low"), 131_072), (Some("medium"), 131_072), (Some("high"), 131_072),
        (Some("xhigh"), 131_072), (Some("max"), 131_072), (Some("minimal"), 4_096), (None, 4_096),
    ] {
        let (limits, events) = run_checkpoint(effort, 4_096, None, vec![sse_ok.clone()]).await;
        assert_eq!(limits, vec![expected], "{effort:?}");
        assert_eq!(stop_reason(&events), "stop");
    }
    assert_eq!(run_checkpoint(Some("high"), 12_288, None, vec![sse_ok.clone()]).await.0, vec![12_288]);
    for effort in [Some("low"), Some("max")] {
        let (limits, events) = run_checkpoint(effort, 4_096, None, vec![refused.clone(), sse_ok.clone()]).await;
        assert_eq!(limits, vec![131_072, 65_536], "{effort:?}");
        assert_eq!(stop_reason(&events), "stop");
    }
}

#[tokio::test]
async fn soft_effort_sends_full_ceiling_and_evicts_circular_thought_on_repeated_cuts() {
    let json_reply = |body: Value| (200u16, "application/json", body.to_string());
    let cut_thought = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "reasoning_content": "thinking..."}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used - 1}}
    }));
    let cut_call = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "write_file", "arguments": "{\"path\":\"a.txt\",\"content\":\"cut"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used}
    }));
    let ok_call = json_reply(json!({
        "choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": "", "tool_calls": [{"id": "c2", "type": "function", "function": {"name": "list_dir", "arguments": "{\"path\":\".\"}"}}]}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 50}
    }));
    let done = json_reply(json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "done"}}], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}));

    for effort in ["low", "medium", "high"] {
        let (limits, events) = run_checkpoint(Some(effort), 4096, None, vec![cut_thought(131_072), cut_thought(131_072), ok_call.clone(), done.clone()]).await;
        assert_eq!(limits, vec![131_072, 131_072, 131_072, 131_072], "{effort}");
        let notes: Vec<&str> = harness_notes(&events).into_iter().filter(|t| t.starts_with("[reply cut:")).collect();
        assert_eq!(notes.len(), 2, "{effort}: {notes:?}");
        assert!(notes[0].contains("max_tokens (131072) in reasoning before any tool call; emit your tool call now with minimal extra reasoning."));
        assert!(notes[1].contains("circular thought was not retained") && notes[1].contains("short script or tool call"));
        assert_eq!(stop_reason(&events), "stop");

        let (call_limits, call_events) = run_checkpoint(Some(effort), 4096, None, vec![cut_call(131_072), ok_call.clone(), done.clone()]).await;
        assert_eq!(call_limits, vec![131_072, 131_072, 131_072], "{effort}");
        assert_eq!(stop_reason(&call_events), "stop");
    }

    let cut_text = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "x".repeat(used as usize * 4)}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": 0}}
    }));
    let (mixed_limits, mixed_events) = run_checkpoint(Some("high"), 4096, None, vec![cut_text(131_072), cut_thought(131_072), ok_call.clone(), done.clone()]).await;
    assert_eq!(mixed_limits, vec![131_072, 131_072, 131_072, 131_072]);
    assert_eq!(stop_reason(&mixed_events), "stop");

    let cut_hidden = |used: u64| json_reply(json!({
        "choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": "Checking..."}}],
        "usage": {"prompt_tokens": 100, "completion_tokens": used, "completion_tokens_details": {"reasoning_tokens": used.saturating_sub(10)}}
    }));
    let (hidden_limits, hidden_events) = run_checkpoint(Some("high"), 4096, None, vec![cut_hidden(131_072), cut_hidden(131_072), ok_call, done]).await;
    assert_eq!(hidden_limits, vec![131_072, 131_072, 131_072, 131_072]);
    assert_eq!(stop_reason(&hidden_events), "stop");
}

#[tokio::test]
async fn high_effort_unkept_thought_keeps_full_ceiling_with_honest_note() {
    let sse = |ev: Value| (200u16, "text/event-stream", format!("data: {ev}\n\n"));
    let cut_unkept = |used: u64| sse(json!({
        "type": "response.incomplete",
        "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": [], "usage": {"input_tokens": 100, "output_tokens": used, "output_tokens_details": {"reasoning_tokens": used - 1}}}
    }));
    let ok_call = sse(json!({"type": "response.completed", "response": {"status": "completed", "output": [{"type": "function_call", "call_id": "call_1", "name": "list_dir", "arguments": "{\"path\":\".\"}"}], "usage": {"input_tokens": 100, "output_tokens": 50}}}));
    let done = sse(json!({"type": "response.completed", "response": {"status": "completed", "output": [{"type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "done"}]}], "usage": {"input_tokens": 100, "output_tokens": 10}}}));

    let (limits, events) = run_checkpoint(Some("high"), 4096, Some("responses"), vec![cut_unkept(131_072), cut_unkept(131_072), ok_call, done]).await;
    assert_eq!(limits, vec![131_072, 131_072, 131_072, 131_072]);
    let notes: Vec<&str> = harness_notes(&events).into_iter().filter(|t| t.starts_with("[reply cut:")).collect();
    assert_eq!(notes, vec![
        "[reply cut: it reached max_tokens (131072) in reasoning before any tool call and was not retained; skip long deliberation and emit your tool call now.]",
        "[reply cut: it reached max_tokens (131072) in reasoning before any tool call and was not retained; skip long deliberation and emit your tool call now.]",
    ]);
    assert_eq!(stop_reason(&events), "stop");
}

#[tokio::test]
async fn undeclared_soft_effort_starts_at_65k_and_steps_down_on_400() {
    let refused = (400, "application/json", json!({"error":{"message":"max_tokens exceeds server limit"}}).to_string());
    let (url, requests) = recording_http_script(vec![refused, chat_sse_answer("done"), chat_sse_answer("done2")]).await;
    let ws = TempWorkspace::new("effort-undeclared-65k");
    ws.write_settings(json!({
        "base_url": url,
        "model": "undeclared-thinker",
        "context_tokens": 1_048_576,
        "reasoning_effort": "high"
    }));
    ws.trust(ApprovalMode::Auto);
    let (core, mut rx, id) = ws.core_session();
    let events = drive_turn(&core, &mut rx, &id, &ws.project, "solve").await;
    assert_eq!(stop_reason(&events), "stop");
    let events2 = drive_turn(&core, &mut rx, &id, &ws.project, "follow up").await;
    close(&core, &id).await;
    let limits: Vec<u64> = parse_bodies(&requests).iter().map(|b| b["max_tokens"].as_u64().unwrap()).collect();
    assert_eq!(limits, vec![65_536, 32_768, 32_768]);
    assert_eq!(stop_reason(&events2), "stop");
}
