#![allow(clippy::disallowed_methods)]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{serve_requests, sse_event, tool_call_msg, RecordedRequest, TempWorkspace};
use open_max_core::{
    client::{ChatClient, StreamDelta},
    config::{ReasoningEffort, Settings},
    providers,
    state::CancelToken,
    types::ChatMessage,
};
use serde_json::{json, Value};

async fn serve(replies: Vec<(u16, String)>) -> (String, tokio::task::JoinHandle<Vec<RecordedRequest>>) {
    serve_chunks(replies, 37).await
}

async fn serve_chunks(replies: Vec<(u16, String)>, chunk_size: usize) -> (String, tokio::task::JoinHandle<Vec<RecordedRequest>>) {
    serve_requests(replies.into_iter().map(|(s, b)| (s, "", b)).collect(), "/v1", chunk_size, 15).await
}

fn start() -> String {
    sse_event(json!({"type":"message_start","message":{"id":"msg-fixture","type":"message","role":"assistant","model":"fixture-model","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":0,"cache_creation_input_tokens":3,"cache_read_input_tokens":4}}}))
}

fn end(reason: &str) -> String {
    sse_event(json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":7}})) + &sse_event(json!({"type":"message_stop"}))
}

fn blk_start(index: usize, content_block: Value) -> String {
    sse_event(json!({"type":"content_block_start","index":index,"content_block":content_block}))
}

fn blk_delta(index: usize, delta: Value) -> String {
    sse_event(json!({"type":"content_block_delta","index":index,"delta":delta}))
}

fn blk_stop(index: usize) -> String {
    sse_event(json!({"type":"content_block_stop","index":index}))
}

fn thinking_block(index: usize, text: &str, sig: &str) -> String {
    blk_start(index, json!({"type":"thinking","thinking":"","signature":""}))
        + &blk_delta(index, json!({"type":"thinking_delta","thinking":text}))
        + &blk_delta(index, json!({"type":"signature_delta","signature":sig}))
        + &blk_stop(index)
}

fn tool_block(index: usize, id: &str, name: &str, chunks: &[&str], closed: bool) -> String {
    let mut s = blk_start(index, json!({"type":"tool_use","id":id,"name":name,"input":{}}));
    for c in chunks {
        s += &blk_delta(index, json!({"type":"input_json_delta","partial_json":c}));
    }
    if closed {
        s += &blk_stop(index);
    }
    s
}

fn text_response() -> String {
    start()
        + &blk_start(0, json!({"type":"text","text":""}))
        + &blk_delta(0, json!({"type":"text_delta","text":"verified"}))
        + &blk_stop(0)
        + &end("end_turn")
}

fn tool_response() -> String {
    start()
        + &thinking_block(0, "inspect first", "fixture-signature")
        + &tool_block(1, "call-fixture", "inspect", &["{\"path\":", "\"note.txt\"}"], true)
        + &end("tool_use")
}

fn json_message(blocks: Vec<Value>, reason: &str) -> String {
    json!({"type":"message","role":"assistant","content":blocks,"stop_reason":reason,"usage":{"input_tokens":1,"output_tokens":2}}).to_string()
}

fn tools() -> String {
    json!([{"type":"function","function":{"name":"inspect","description":"Read a path","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]).to_string()
}

fn client(ws: &TempWorkspace, base: &str, effort: Option<ReasoningEffort>) -> ChatClient {
    ws.write_providers(json!({"providers":{"native":{"base_url":base,"api_key":"fixture-native-key","wire_api":"anthropic"}}}));
    let settings = Settings {
        provider: Some("native".into()),
        model: "fixture-model".into(),
        context_tokens: Some(8192),
        max_tokens: 128,
        temperature: Some(0.25),
        reasoning_effort: effort,
        ..Settings::default()
    };
    ChatClient::from_endpoint(&providers::resolve(&settings, &ws.root).unwrap())
}

async fn run(c: &ChatClient, messages: &[ChatMessage]) -> Result<open_max_core::client::CompletionResult, String> {
    tokio::time::timeout(Duration::from_secs(5), c.stream_chat(messages, c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |_| {}))
        .await
        .expect("native completion deadline")
}

#[tokio::test]
async fn native_effort_auth_and_default_omission_preserve_request_content() {
    let ws = TempWorkspace::bare("native-messages");
    let levels = [None, Some(ReasoningEffort::Low), Some(ReasoningEffort::Medium), Some(ReasoningEffort::High), Some(ReasoningEffort::XHigh), Some(ReasoningEffort::Max)];
    let (base, server) = serve(levels.iter().map(|_| (200, text_response())).collect()).await;
    for effort in levels {
        let c = client(&ws, &base, effort).for_conversation("native-session");
        let mut shown = String::new();
        let res = c.stream_chat(&[ChatMessage::system("instructions"), ChatMessage::user("task")], c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| {
            if let StreamDelta::Content(t) = d { shown.push_str(&t); }
        }).await.unwrap();
        assert_eq!((res.content.as_str(), shown.as_str(), res.finish_reason.as_str(), res.tool_calls.is_empty()), ("verified", "verified", "stop", true));
        let u = res.usage.unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cached_tokens), (17, 7, Some(4)));
    }
    let mut default = None;
    for (req, effort) in server.await.unwrap().into_iter().zip(levels) {
        assert!(req.head.starts_with("POST /v1/messages "));
        let headers = req.head.to_ascii_lowercase();
        assert!(headers.contains("x-api-key: fixture-native-key\r\n") && headers.contains("anthropic-version: 2023-06-01\r\n") && !headers.contains("authorization:"));
        let mut body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!((&body["model"], &body["max_tokens"], &body["temperature"], &body["stream"]), (&json!("fixture-model"), &json!(128), &json!(0.25), &json!(true)));
        assert!(body.get("reasoning_effort").is_none() && body.get("thinking").is_none() && body.get("prompt_cache_key").is_none());
        assert_eq!(body.get("output_config").and_then(|v| v["effort"].as_str()), effort.map(ReasoningEffort::as_str));
        assert!(body["system"].to_string().contains("instructions") && body["messages"][0]["role"] == "user" && body["messages"][0]["content"].to_string().contains("task"));
        assert_eq!((&body["tools"][0]["name"], &body["tools"][0]["input_schema"]), (&json!("inspect"), &serde_json::from_str::<Value>(&tools()).unwrap()[0]["function"]["parameters"]));
        body.as_object_mut().unwrap().remove("output_config");
        if let Some(d) = &default { assert_eq!(&body, d); } else { default = Some(body); }
    }
}

#[tokio::test]
async fn native_effort_change_rides_the_history_under_its_beta() {
    let ws = TempWorkspace::bare("native-effort-beta");
    let completed = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"verified"}]}],"usage":{"input_tokens":10,"output_tokens":7}}});
    let (base, server) = serve([vec![(200, text_response()); 4], vec![(200, sse_event(completed))]].concat()).await;
    let mut opus = client(&ws, &base, Some(ReasoningEffort::High));
    opus.model = "claude-opus-5-5".into();
    let prompt = |text: &str, effort: &str, route: &ChatClient| ChatMessage { effort: Some(format!("{effort} {}", route.origin())), ..ChatMessage::user(text) };
    let changed = [ChatMessage::system("instructions"), prompt("task", "default", &opus), ChatMessage::assistant(Some("done".into()), None), prompt("again", "high", &opus)];
    run(&opus, &changed).await.unwrap();
    run(&opus, &[ChatMessage::system("instructions"), ChatMessage::user("task")]).await.unwrap();
    let other = client(&ws, &base, None);
    run(&opus, &[ChatMessage::system("instructions"), prompt("task", "minimal", &other), ChatMessage::assistant(Some("done".into()), None), prompt("again", "high", &opus)]).await.unwrap();
    run(&client(&ws, &base, Some(ReasoningEffort::High)), &changed).await.unwrap();

    ws.write_providers(json!({"providers":{"native":{"base_url":base,"api_key":"fixture-native-key","wire_api":"responses"}}}));
    let settings = Settings { provider: Some("native".into()), model: "gpt-6.1-sol".into(), context_tokens: Some(8192), max_tokens: 128, reasoning_effort: Some(ReasoningEffort::High), ..Settings::default() };
    let sol = ChatClient::from_endpoint(&providers::resolve(&settings, &ws.root).unwrap());
    run(&sol, &[ChatMessage::system("instructions"), prompt("task", "default", &sol), ChatMessage::assistant(Some("done".into()), None), prompt("again", "high", &sol)]).await.unwrap();

    let requests = server.await.unwrap();
    let beta = |r: &RecordedRequest| r.head.to_ascii_lowercase().contains(&format!("\r\nanthropic-beta: {}", providers::EFFORT_BETA));
    let bodies: Vec<Value> = requests.iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect();
    assert!(beta(&requests[0]) && bodies[0].get("output_config").is_none());
    assert_eq!(bodies[0]["messages"][2], json!({"role":"system","content":[],"output_config":{"effort":"high"}}));
    assert_eq!((&bodies[0]["messages"][1]["role"], &bodies[0]["messages"][3]["role"]), (&json!("assistant"), &json!("user")));
    for (req, body) in requests.iter().zip(&bodies).take(4).skip(1) {
        assert!(!beta(req) && body["output_config"] == json!({"effort":"high"}));
        assert!(body["messages"].as_array().unwrap().iter().all(|m| m["role"] != "system"));
    }
    assert!(!beta(&requests[4]) && bodies[4].get("reasoning").is_none());
    assert_eq!(bodies[4]["input"][4], json!({"type":"configuration_update","reasoning":{"effort":"high"}}));
}

#[tokio::test]
async fn native_tool_round_trip_preserves_signed_blocks_only_for_the_same_origin() {
    let ws = TempWorkspace::bare("native-signed");
    let (base, server) = serve(vec![(200, tool_response()), (200, text_response()), (200, text_response())]).await;
    let mut c = client(&ws, &base, Some(ReasoningEffort::High));
    let mut messages = vec![ChatMessage::system("instructions"), ChatMessage::user("inspect")];
    let mut thinking = Vec::new();
    let first = c.stream_chat(&messages, c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| {
        if let StreamDelta::Reasoning(t) = d { thinking.push(t); }
    }).await.unwrap();
    assert_eq!(thinking, ["inspect first"]);
    assert_eq!((first.finish_reason.as_str(), first.tool_calls.len(), first.tool_calls[0].id.as_str(), first.tool_calls[0].function.name.as_str()), ("tool_calls", 1, "call-fixture", "inspect"));
    assert_eq!(serde_json::from_str::<Value>(&first.tool_calls[0].function.arguments).unwrap(), json!({"path":"note.txt"}));
    let mut assistant = ChatMessage::assistant(Some(first.content), Some(first.tool_calls));
    assistant.reasoning_details = first.reasoning_details;
    assistant.reasoning_origin = Some(c.origin());
    assert!(assistant.reasoning_details.is_some());
    messages.extend([assistant, ChatMessage::tool("call-fixture", "file contents")]);
    run(&c, &messages).await.unwrap();
    c.model = "different-model".into();
    run(&c, &messages).await.unwrap();
    let records = server.await.unwrap();
    let second: Value = serde_json::from_slice(&records[1].body).unwrap();
    assert_eq!(second["messages"][1]["content"], json!([{"type":"thinking","thinking":"inspect first","signature":"fixture-signature"},{"type":"tool_use","id":"call-fixture","name":"inspect","input":{"path":"note.txt"}}]));
    assert_eq!(second["messages"][2]["content"][0], json!({"type":"tool_result","tool_use_id":"call-fixture","content":"file contents","cache_control":{"type":"ephemeral"}}));
    let switched = String::from_utf8(records[2].body.clone()).unwrap();
    assert!(!switched.contains("fixture-signature") && !switched.contains("inspect first") && switched.contains("call-fixture"));
}

#[tokio::test]
async fn native_unsigned_thinking_and_overlapping_blocks_return_the_call_and_resend_to_the_same_origin() {
    let unsigned_interleaved = start()
        + &blk_start(0, json!({"type":"thinking","thinking":""}))
        + &blk_delta(0, json!({"type":"thinking_delta","thinking":"inspect first"}))
        + &blk_stop(0)
        + &blk_start(1, json!({"type":"text","text":""}))
        + &blk_delta(1, json!({"type":"text_delta","text":"Reading it."}))
        + &blk_start(2, json!({"type":"tool_use","id":"call-fixture","name":"inspect","input":{}}))
        + &blk_delta(2, json!({"type":"input_json_delta","partial_json":"{\"path\": \"note.txt\"}"}))
        + &blk_stop(1)
        + &blk_stop(2)
        + &end("tool_use");
    let ws = TempWorkspace::bare("native-unsigned");
    let (base, server) = serve(vec![(200, unsigned_interleaved), (200, text_response()), (200, text_response())]).await;
    let mut c = client(&ws, &base, Some(ReasoningEffort::High));
    let mut messages = vec![ChatMessage::system("instructions"), ChatMessage::user("inspect")];
    let first = run(&c, &messages).await.unwrap();
    assert_eq!((first.finish_reason.as_str(), first.content.as_str(), first.tool_calls.len()), ("tool_calls", "Reading it.", 1));
    assert_eq!(serde_json::from_str::<Value>(&first.tool_calls[0].function.arguments).unwrap(), json!({"path":"note.txt"}));
    let mut assistant = ChatMessage::assistant(Some(first.content), Some(first.tool_calls));
    assistant.reasoning_details = first.reasoning_details;
    assistant.reasoning_origin = Some(c.origin());
    messages.extend([assistant, ChatMessage::tool("call-fixture", "file contents")]);
    run(&c, &messages).await.unwrap();
    c.model = "different-model".into();
    run(&c, &messages).await.unwrap();
    let records = server.await.unwrap();
    let second: Value = serde_json::from_slice(&records[1].body).unwrap();
    assert_eq!(second["messages"][1]["content"], json!([{"type":"thinking","thinking":"inspect first"},{"type":"text","text":"Reading it."},{"type":"tool_use","id":"call-fixture","name":"inspect","input":{"path":"note.txt"}}]));
    let switched = String::from_utf8(records[2].body.clone()).unwrap();
    assert!(!switched.contains("inspect first") && switched.contains("call-fixture"));
}

#[tokio::test]
async fn native_invalid_and_incomplete_streams_never_return_executable_tools() {
    let valid = tool_response();
    let cases = [
        valid.replace(&sse_event(json!({"type":"message_stop"})), ""),
        valid.replace("\"stop_reason\":\"tool_use\"", "\"stop_reason\":\"end_turn\""),
        valid.replace(&end("tool_use"), &sse_event(json!({"type":"error","error":{"type":"invalid_request_error","message":"fixture rejected"}}))),
        valid.replace(&end("tool_use"), &(blk_start(1, json!({"type":"tool_use","id":"call-fixture","name":"inspect","input":{}})) + &end("tool_use"))),
        valid.replace("fixture-signature", ""),
        valid.replace("\"name\":\"inspect\"", "\"name\":\"bad name\""),
        valid.replace("\"type\":\"tool_use\"", "\"type\":\"unknown_tool\""),
        valid.replace(&end("tool_use"), &(blk_start(2, json!({"type":"tool_use","id":"call-fixture","name":"inspect","input":{}})) + &blk_stop(2) + &end("tool_use"))),
    ];
    for response in cases {
        let ws = TempWorkspace::bare("native-invalid");
        let (base, server) = serve(vec![(200, response)]).await;
        let c = client(&ws, &base, None);
        let cancel = Arc::new(CancelToken::default());
        let res = tokio::time::timeout(Duration::from_secs(5), c.stream_chat(&[ChatMessage::user("inspect")], c.reply_reserve, &tools(), cancel.clone(), |d| {
            if matches!(d, StreamDelta::Retry { .. }) { cancel.cancel(); }
        })).await.expect("deadline");
        if let Ok(r) = res {
            assert!(r.tool_calls.is_empty() && r.finish_reason != "tool_calls");
        }
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn native_reply_cut_inside_a_call_ends_as_length_without_the_call() {
    let open_call = tool_response().replace(&blk_stop(1), "").replace("\"stop_reason\":\"tool_use\"", "\"stop_reason\":\"max_tokens\"");
    let late_stop = open_call.replace(&sse_event(json!({"type":"message_stop"})), &(blk_stop(1) + &sse_event(json!({"type":"message_stop"}))));
    let mid_json = open_call.replace(&blk_delta(1, json!({"type":"input_json_delta","partial_json":"\"note.txt\"}"})), "");
    let open_text = text_response().replace(&blk_stop(0), "").replace("\"end_turn\"", "\"max_tokens\"");
    let open_thinking = start() + &blk_start(0, json!({"type":"thinking","thinking":"","signature":""})) + &blk_delta(0, json!({"type":"thinking_delta","thinking":"still thinking"})) + &end("max_tokens");
    for (response, content, thinking) in [(open_call, "", true), (late_stop, "", true), (mid_json, "", true), (open_text, "verified", false), (open_thinking, "", false)] {
        let ws = TempWorkspace::bare("native-cut");
        let (base, server) = serve(vec![(200, response)]).await;
        let c = client(&ws, &base, None);
        let res = run(&c, &[ChatMessage::user("inspect")]).await.unwrap();
        assert_eq!((res.finish_reason.as_str(), res.content.as_str(), res.tool_calls.len()), ("length", content, 0));
        let stored = res.reasoning_details.map(|r| r.get().to_string()).unwrap_or_default();
        assert_eq!((stored.contains("fixture-signature"), stored.contains("still thinking"), stored.contains("tool_use")), (thinking, false, false));
        assert_eq!(server.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn native_reply_cut_after_its_text_is_asked_for_again_with_its_usage_reported() {
    let whole = text_response();
    let cut = whole[..whole.find("content_block_stop").unwrap()].to_string();
    let ws = TempWorkspace::bare("native-cut-text");
    let (base, server) = serve(vec![(200, cut), (200, whole)]).await;
    let c = client(&ws, &base, None);
    let mut seen = Vec::new();
    let res = c.stream_chat(&[ChatMessage::user("task")], c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| match d {
        StreamDelta::Usage(u) => seen.push(format!("usage {}", u.prompt_tokens)),
        StreamDelta::Retry { attempt, max_attempts, reason } => seen.push(format!("retry {attempt}/{max_attempts} {}", reason.starts_with("the reply was cut short ("))),
        _ => {}
    }).await.unwrap();
    assert_eq!((res.content.as_str(), res.finish_reason.as_str(), res.usage.map(|u| u.completion_tokens)), ("verified", "stop", Some(7)));
    assert_eq!(seen, ["usage 17", "retry 2/3 true"]);
    let records = server.await.unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].body, records[1].body);
}

#[tokio::test]
async fn native_retry_keeps_effort_and_body_identical_and_model_errors_stay_errors() {
    let ws = TempWorkspace::bare("native-retry");
    let (base, server) = serve(vec![
        (503, json!({"error":{"type":"overloaded_error","message":"fixture busy"}}).to_string()),
        (200, text_response()),
        (400, json!({"error":{"type":"invalid_request_error","message":"unsupported effort for this model"}}).to_string()),
    ])
    .await;
    let c = client(&ws, &base, Some(ReasoningEffort::Max));
    let messages = [ChatMessage::user("task")];
    assert_eq!(run(&c, &messages).await.unwrap().content, "verified");
    assert!(run(&c, &messages).await.err().unwrap().contains("unsupported effort"));
    let records = server.await.unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].body, records[1].body);
    assert_eq!(records[1].body, records[2].body);
}

#[test]
fn native_unsupported_effort_is_rejected_before_a_request() {
    let ws = TempWorkspace::bare("native-unsupported");
    ws.write_providers(json!({"providers":{"native":{"base_url":"https://api.anthropic.com/v1","wire_api":"anthropic"}}}));
    for effort in [ReasoningEffort::None, ReasoningEffort::Minimal] {
        let settings = Settings { provider: Some("native".into()), model: "fixture-model".into(), context_tokens: Some(8192), reasoning_effort: Some(effort), ..Settings::default() };
        assert!(providers::resolve(&settings, &ws.root).is_err());
    }
}

#[tokio::test]
async fn native_json_fallback_and_cancellation_keep_the_same_tool_contract() {
    let ws = TempWorkspace::bare("native-json");
    let complete = json!({"type":"message","role":"assistant","model":"fixture-model","content":[
        {"type":"redacted_thinking","data":"fixture-opaque"},
        {"type":"text","text":"read next"},
        {"type":"tool_use","id":"json-call","name":"inspect","input":{"path":"note.txt"}}
    ],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":7}}).to_string();
    let (base, server) = serve_chunks(vec![(200, complete.clone()), (200, tool_response()), (200, complete)], usize::MAX).await;
    let c = client(&ws, &base, None);
    let mut shown = String::new();
    let first = c.stream_chat(&[ChatMessage::user("task")], c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| {
        if let StreamDelta::Content(t) = d { shown.push_str(&t); }
    }).await.unwrap();
    assert_eq!((shown.as_str(), first.content.as_str(), first.finish_reason.as_str(), first.tool_calls[0].id.as_str()), ("read next", "read next", "tool_calls", "json-call"));
    assert!(first.reasoning_details.unwrap().get().contains("fixture-opaque"));

    let cancel = Arc::new(CancelToken::default());
    let second = c.stream_chat(&[ChatMessage::user("task")], c.reply_reserve, &tools(), cancel.clone(), |d| {
        if matches!(d, StreamDelta::Reasoning(_)) { cancel.cancel(); }
    }).await.unwrap();
    assert_eq!((second.finish_reason.as_str(), second.tool_calls.is_empty()), ("cancelled", true));

    let cancel = Arc::new(CancelToken::default());
    let third = c.stream_chat(&[ChatMessage::user("task")], c.reply_reserve, &tools(), cancel.clone(), |d| {
        if matches!(d, StreamDelta::Content(_)) { cancel.cancel(); }
    }).await.unwrap();
    assert_eq!((third.finish_reason.as_str(), third.tool_calls.is_empty(), third.reasoning_details.is_none(), third.content.as_str()), ("cancelled", true, true, "read next"));
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn native_custom_headers_and_legacy_credentials_keep_their_protocol() {
    let ws = TempWorkspace::bare("native-headers");
    let (base, server) = serve(vec![(200, text_response())]).await;
    let mut native = client(&ws, &base, None);
    native.api_key = None;
    native.headers = vec![("X-Api-Key".into(), "fixture-header-key".into()), ("Anthropic-Version".into(), "2023-06-01".into())];
    run(&native, &[ChatMessage::user("task")]).await.unwrap();
    let head = server.await.unwrap().remove(0).head.to_ascii_lowercase();
    assert_eq!((head.matches("anthropic-version:").count(), head.matches("x-api-key:").count()), (1, 1));
    assert!(head.contains("x-api-key: fixture-header-key") && !head.contains("authorization:"));
    native.api_key = Some("another-fixture-key".into());
    assert!(run(&native, &[ChatMessage::user("task")]).await.err().unwrap().contains("one API key source"));

    let legacy = ChatClient::new("https://legacy.example/v1".into(), Some("fixture-old-key".into()), "fixture".into(), None, 64);
    assert_eq!(legacy.origin(), "4749a7f612ed0d7a");
    let reply = "data: {\"choices\":[{\"delta\":{\"content\":\"legacy\"},\"finish_reason\":\"stop\"}]}\n\n".to_owned();
    let (base, server) = serve(vec![(200, reply)]).await;
    let legacy = ChatClient::new(base, Some("fixture-old-key".into()), "fixture".into(), None, 64);
    assert_eq!(run(&legacy, &[ChatMessage::user("task")]).await.unwrap().content, "legacy");
    let head = server.await.unwrap().remove(0).head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer fixture-old-key") && !head.contains("anthropic-version:") && !head.contains("x-api-key:"));
}

#[tokio::test]
async fn native_history_groups_tool_results_and_marks_the_newest_block() {
    let ws = TempWorkspace::bare("native-history");
    let (base, server) = serve(vec![(200, text_response()); 3]).await;
    let native = client(&ws, &base, None);
    let history = [
        ChatMessage::system(""),
        ChatMessage::system("instructions"),
        ChatMessage::user("first"),
        ChatMessage::user("second"),
        ChatMessage::assistant(Some("checking".into()), Some(vec![tool_call_msg("one", "inspect", "{}"), tool_call_msg("two", "inspect", "{}")])),
        ChatMessage::tool("one", "result one"),
        ChatMessage::tool("two", "result two"),
    ];
    for slice in [&history[..], &history[..5], &history[..2]] {
        native.stream_chat(slice, native.reply_reserve, "[]", Arc::new(CancelToken::default()), |_| {}).await.unwrap();
    }
    let records = server.await.unwrap();
    let body: Value = serde_json::from_slice(&records[0].body).unwrap();
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
    assert_eq!(body["system"], json!([{"type":"text","text":"instructions","cache_control":{"type":"ephemeral"}}]));
    assert_eq!(body["messages"][0]["content"], json!([{"type":"text","text":"first"},{"type":"text","text":"second"}]));
    assert_eq!(body["messages"][1]["content"][1]["input"], json!({}));
    assert_eq!(body["messages"][2]["content"][0]["content"], "result one");
    assert_eq!(body["messages"][2]["content"][1], json!({"type":"tool_result","tool_use_id":"two","content":"result two","cache_control":{"type":"ephemeral"}}));
    assert_eq!(body["messages"][2]["content"].as_array().unwrap().len(), 2);
    let body: Value = serde_json::from_slice(&records[1].body).unwrap();
    assert_eq!(body["messages"][1]["content"][2]["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(serde_json::from_slice::<Value>(&records[2].body).unwrap()["messages"], json!([]));
}

#[tokio::test]
async fn native_requests_mark_the_shared_prefix_and_the_tail_the_next_request_reads() {
    let ws = TempWorkspace::bare("native-cache-marks");
    let (base, server) = serve(vec![(200, tool_response()), (200, tool_response()), (200, text_response())]).await;
    let native = client(&ws, &base, None);
    let mut history = vec![ChatMessage::system("instructions"), ChatMessage::user("inspect")];
    for step in 0..3 {
        let reply = run(&native, &history).await.unwrap();
        let mut assistant = ChatMessage::assistant(Some(reply.content), Some(reply.tool_calls));
        assistant.reasoning_details = reply.reasoning_details;
        assistant.reasoning_origin = Some(native.origin());
        history.extend([assistant, ChatMessage::tool("call-fixture", format!("result {step}"))]);
    }
    let bodies: Vec<Value> = server.await.unwrap().iter().map(|r| serde_json::from_slice(&r.body).unwrap()).collect();
    let unmarked = |mut messages: Value| {
        for b in messages.as_array_mut().unwrap().iter_mut().flat_map(|m| m["content"].as_array_mut().unwrap()) {
            b.as_object_mut().unwrap().remove("cache_control");
        }
        messages
    };
    for (step, body) in bodies.iter().enumerate() {
        assert_eq!(body.to_string().matches("cache_control").count(), 2);
        assert_eq!(body["system"], json!([{"type":"text","text":"instructions","cache_control":{"type":"ephemeral"}}]));
        let tail = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap();
        assert_eq!(tail[tail.len() - 1]["cache_control"], json!({"type":"ephemeral"}));
        if step > 0 {
            let prev = unmarked(bodies[step - 1]["messages"].clone());
            let prev = prev.as_array().unwrap();
            assert_eq!(&unmarked(body["messages"].clone()).as_array().unwrap()[..prev.len()], prev.as_slice());
        }
    }
}

#[tokio::test]
async fn native_tool_and_block_limits_accept_the_boundary_and_refuse_overflow() {
    let name = format!("a_-{}", "b".repeat(125));
    let calls = |count: usize| (0..count).map(|i| json!({"type":"tool_use","id":format!("call-{i}"),"name":name,"input":{}})).collect();
    let blocks = |count: usize| {
        let mut wire = start();
        for i in 0..count {
            wire += &(blk_start(i, json!({"type":"text","text":"x"})) + &blk_stop(i));
        }
        wire + &end("end_turn")
    };
    let empty_tool = start() + &blk_start(0, json!({"type":"tool_use","id":"empty-call","name":"inspect","input":{}})) + &blk_stop(0) + &end("tool_use");
    let ws = TempWorkspace::bare("native-limits");
    let (base, server) = serve_chunks(vec![
        (200, json_message(calls(128), "tool_use")),
        (200, json_message(calls(129), "tool_use")),
        (200, blocks(512)),
        (200, blocks(513)),
        (200, json_message(vec![json!({"type":"text","text":"capped"})], "max_tokens")),
        (200, empty_tool),
    ], 4096).await;
    let native = client(&ws, &base, None);
    let reply = run(&native, &[ChatMessage::user("task")]).await.unwrap();
    assert_eq!((reply.tool_calls.len(), reply.tool_calls[0].function.name.as_str(), reply.tool_calls[127].function.arguments.as_str()), (128, name.as_str(), "{}"));
    assert!(run(&native, &[ChatMessage::user("task")]).await.is_err());
    assert_eq!(run(&native, &[ChatMessage::user("task")]).await.unwrap().content, "x".repeat(512));
    assert!(run(&native, &[ChatMessage::user("task")]).await.is_err());
    let capped = run(&native, &[ChatMessage::user("task")]).await.unwrap();
    assert_eq!((capped.finish_reason.as_str(), capped.content.as_str(), capped.tool_calls.is_empty()), ("length", "capped", true));
    let empty = run(&native, &[ChatMessage::user("task")]).await.unwrap();
    assert_eq!((empty.tool_calls.len(), empty.tool_calls[0].function.arguments.as_str()), (1, "{}"));
    assert_eq!(server.await.unwrap().len(), 6);
}

#[tokio::test]
async fn native_stream_faults_are_reported_and_retryable_api_errors_restart() {
    let error = sse_event(json!({"type":"error","error":{"type":"api_error","message":"temporary fixture fault"}}));
    let recovered = text_response().replace("\"text\":\"\"", "\"text\":\"start:\"").replace("\"usage\":{", "\"usage\":\ndata: {");
    let ws = TempWorkspace::bare("native-faults");
    let (base, server) = serve(vec![(200, error), (200, recovered)]).await;
    let native = client(&ws, &base, None);
    let (mut retries, mut content) = (0, Vec::new());
    let res = native.stream_chat(&[ChatMessage::user("task")], native.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| match d {
        StreamDelta::Retry { .. } => retries += 1,
        StreamDelta::Content(t) => content.push(t),
        _ => {}
    }).await.unwrap();
    assert_eq!((retries, res.content.as_str()), (1, "start:verified"));
    assert_eq!(content, ["start:", "verified"]);
    let reqs = server.await.unwrap();
    assert_eq!(reqs[0].body, reqs[1].body);

    let valid = text_response();
    let begin = |i: usize, id: &str| blk_start(i, json!({"type":"tool_use","id":id,"name":"inspect","input":{}}));
    let text = |i: usize, piece: &str| blk_start(i, json!({"type":"text","text":""})) + &blk_delta(i, json!({"type":"text_delta","text":piece}));
    let invalid = [
        start() + &begin(1, "second") + &begin(0, "first") + &blk_stop(0) + &blk_stop(1) + &end("tool_use"),
        start() + &text(0, "A") + &text(1, "B") + &blk_delta(0, json!({"type":"text_delta","text":"C"})) + &blk_stop(0) + &blk_stop(1) + &end("end_turn"),
        start() + &begin(9, "first") + &blk_stop(0) + &end("tool_use"),
        start() + &begin(0, "first") + &blk_stop(0) + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}})) + &begin(1, "second") + &blk_stop(1) + &sse_event(json!({"type":"message_stop"})),
        start() + &begin(0, "first") + &sse_event(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}})) + &blk_stop(0) + &sse_event(json!({"type":"message_stop"})),
        valid.replace("\"input_tokens\":10", "\"input_tokens\":1\ndata: 0"),
        valid.replacen(&start(), "", 1),
        valid.replacen(&start(), &(start() + &start()), 1),
        valid.replace("\"role\":\"assistant\"", "\"role\":\"user\""),
        valid.replace("\"content\":[]", "\"content\":[{\"type\":\"text\",\"text\":\"unexpected\"}]"),
        valid.replace(&blk_stop(0), ""),
        valid.replace("\"stop_reason\":\"end_turn\"", "\"stop_reason\":\"pause_turn\""),
        json_message(vec![json!({"type":"tool_use","id":"","name":"inspect","input":{}})], "tool_use"),
        json_message(vec![json!({"type":"tool_use","id":"call","name":"a".repeat(129),"input":{}})], "tool_use"),
        json_message(vec![json!({"type":"redacted_thinking","data":""})], "end_turn"),
        json_message(vec![json!({"type":"thinking","thinking":false,"signature":"signature"})], "end_turn"),
        json_message(vec![], "tool_use"),
        json_message(vec![], "end_turn").replace("\"role\":\"assistant\"", "\"role\":\"user\""),
    ];
    for body in invalid {
        let ws = TempWorkspace::bare("native-invalid-body");
        let (base, server) = serve_chunks(vec![(200, body)], usize::MAX).await;
        assert!(run(&client(&ws, &base, None), &[ChatMessage::user("task")]).await.is_err());
        server.await.unwrap();
    }
}

#[tokio::test]
async fn native_stream_byte_budget_keeps_a_boundary_reply_and_refuses_late_tools() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let body = |overflow: usize| {
        let tail = tool_response();
        let mut remaining = LIMIT + overflow - tail.len();
        let unit = format!(":{}\n\n", "x".repeat(4093));
        let mut wire = String::with_capacity(LIMIT + overflow);
        while remaining > 4099 {
            wire.push_str(&unit);
            remaining -= unit.len();
        }
        wire.push(':');
        wire.push_str(&"x".repeat(remaining - 3));
        wire.push_str("\n\n");
        wire.push_str(&tail);
        wire
    };
    let ws = TempWorkspace::bare("native-budget");
    let (base, server) = serve_chunks(vec![(200, body(0)), (200, body(1))], 65536).await;
    let native = client(&ws, &base, None);
    assert_eq!(run(&native, &[ChatMessage::user("task")]).await.unwrap().tool_calls.len(), 1);
    let reply = run(&native, &[ChatMessage::user("task")]).await.unwrap();
    assert_eq!((reply.finish_reason.as_str(), reply.tool_calls.is_empty()), (open_max_core::client::TRUNCATED, true));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn native_signed_thinking_requires_unchanged_prefix_and_assistant_payload() {
    let ws = TempWorkspace::bare("native-prefix");
    let marker = blk_start(2, json!({"type":"tool_use","id":"call-fixture","name":"inspect","input":{}}));
    let text = blk_start(1, json!({"type":"text","text":"planning"})) + &blk_stop(1);
    let signed = tool_response().replace("\"index\":1", "\"index\":2").replace(&marker, &(text + &marker));
    let mut replies = vec![(200, signed.clone())];
    replies.extend(vec![(200, text_response()); 9]);
    replies.extend([(200, signed), (200, text_response())]);
    let (base, server) = serve(replies).await;
    let mut native = client(&ws, &base, None);
    let opening = vec![ChatMessage::system("instructions"), ChatMessage::user("earlier task"), ChatMessage::assistant(Some("earlier answer".into()), None), ChatMessage::user("inspect")];
    let result = run(&native, &opening).await.unwrap();
    let mut assistant = ChatMessage::assistant(Some(result.content), Some(result.tool_calls));
    assistant.reasoning_details = result.reasoning_details;
    assistant.reasoning_origin = Some(native.origin());
    let mut history = opening.clone();
    history.extend([assistant.clone(), ChatMessage::tool("call-fixture", "result")]);

    let resumed: Vec<ChatMessage> = serde_json::from_slice(&serde_json::to_vec(&history).unwrap()).unwrap();
    run(&native, &resumed).await.unwrap();
    native.reasoning_effort = Some(ReasoningEffort::Low);
    native.reply_reserve = 96;
    native.temperature = None;
    run(&native, &history).await.unwrap();

    let mut changed = history.clone();
    changed[0] = ChatMessage::system("changed instructions");
    run(&native, &changed).await.unwrap();

    let mut changed_tools: Value = serde_json::from_str(&tools()).unwrap();
    changed_tools[0]["function"]["description"] = json!("changed description");
    native.stream_chat(&history, native.reply_reserve, &changed_tools.to_string(), Arc::new(CancelToken::default()), |_| {}).await.unwrap();

    let mut changed = history.clone();
    changed[1] = ChatMessage::user("edited earlier task");
    run(&native, &changed).await.unwrap();

    let mut compacted = history.clone();
    compacted.drain(1..3);
    compacted.insert(1, ChatMessage::user("[context note: earlier exchange summarized]"));
    run(&native, &compacted).await.unwrap();

    let mut changed = history.clone();
    changed[4].content = Some("edited assistant text".into());
    run(&native, &changed).await.unwrap();

    let mut changed = history.clone();
    changed[4].tool_calls.as_mut().unwrap()[0].function.arguments = "{\"path\":\"edited.txt\"}".into();
    run(&native, &changed).await.unwrap();

    let mut changed = history.clone();
    changed[4].tool_calls.as_mut().unwrap()[0].id = "edited-call".into();
    changed[5].tool_call_id = Some("edited-call".into());
    run(&native, &changed).await.unwrap();

    let mut noted_opening = opening.clone();
    noted_opening[3].content = Some("inspect\n\nsince removed".into());
    assistant.reasoning_details = run(&native, &noted_opening).await.unwrap().reasoning_details;
    let mut noted_history = opening;
    noted_history.extend([assistant, ChatMessage::tool("call-fixture", "result")]);
    run(&native, &noted_history).await.unwrap();

    let records = server.await.unwrap();
    assert_eq!(records.len(), 12);
    for i in [1, 2] { assert!(String::from_utf8_lossy(&records[i].body).contains("fixture-signature"), "req {i}"); }
    for i in [3, 4, 5, 6, 7, 8, 9, 11] { assert!(!String::from_utf8_lossy(&records[i].body).contains("fixture-signature"), "req {i}"); }
    assert_eq!(serde_json::from_slice::<Value>(&records[7].body).unwrap()["messages"][3]["content"][0]["text"], "edited assistant text");
    let edited: Value = serde_json::from_slice(&records[8].body).unwrap();
    assert_eq!(edited["messages"][3]["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_use").unwrap()["input"]["path"], "edited.txt");
    assert!(records.iter().all(|r| !String::from_utf8_lossy(&r.body).contains("reasoning_origin")));
}

#[tokio::test]
async fn native_max_tokens_preserves_closed_tool_calls_and_drops_unclosed_trailing_call() {
    let closed_plus_open = start()
        + &thinking_block(0, "plan two calls", "sig-1")
        + &tool_block(1, "call-done", "inspect", &["{\"path\":\"done.txt\"}"], true)
        + &tool_block(2, "call-cut", "inspect", &["{\"path\":\"trunc"], false)
        + &end("max_tokens");
    let all_closed = start()
        + &tool_block(0, "c1", "inspect", &["{\"path\":\"a.txt\"}"], true)
        + &tool_block(1, "c2", "inspect", &["{\"path\":\"b.txt\"}"], true)
        + &end("max_tokens");
    let ws = TempWorkspace::bare("native-max-tokens");
    let (base, server) = serve(vec![(200, closed_plus_open), (200, all_closed)]).await;
    let native = client(&ws, &base, None);
    let r1 = run(&native, &[ChatMessage::user("inspect")]).await.unwrap();
    assert_eq!((r1.finish_reason.as_str(), r1.calls_complete, r1.tool_calls.len(), r1.tool_calls[0].id.as_str()), ("length", true, 1, "call-done"));
    assert_eq!(serde_json::from_str::<Value>(&r1.tool_calls[0].function.arguments).unwrap(), json!({"path":"done.txt"}));
    let stored = r1.reasoning_details.unwrap().get().to_string();
    assert!(stored.contains("sig-1") && stored.contains("call-done") && !stored.contains("call-cut"));

    let r2 = run(&native, &[ChatMessage::user("inspect")]).await.unwrap();
    assert_eq!((r2.finish_reason.as_str(), r2.calls_complete, r2.tool_calls.len(), r2.tool_calls[0].id.as_str(), r2.tool_calls[1].id.as_str()), ("length", true, 2, "c1", "c2"));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn native_tier1_milestone_gets_ephemeral_cache_breakpoint_beside_system_and_tail() {
    let ws = TempWorkspace::bare("native-milestone");
    let (base, server) = serve(vec![(200, tool_response()), (200, text_response())]).await;
    let native = client(&ws, &base, None);
    let mut history = vec![
        ChatMessage::system("instructions"),
        ChatMessage::user("original task"),
        ChatMessage::user("[epoch milestone 1 | folded 6 msgs (~36000 tok)]\nPaths: edited=[a.rs]"),
        ChatMessage::user("[epoch milestone 2 | folded 6 msgs (~40000 tok)]\nPaths: edited=[b.rs]"),
        ChatMessage::assistant(Some("checking".into()), Some(vec![tool_call_msg("c1", "inspect", r#"{"path":"a.rs"}"#)])),
        ChatMessage::tool("c1", "result one"),
    ];
    let r1 = run(&native, &history).await.unwrap();
    let mut assistant = ChatMessage::assistant(Some(r1.content), Some(r1.tool_calls));
    assistant.reasoning_details = r1.reasoning_details;
    assistant.reasoning_origin = Some(native.origin());
    history.extend([assistant, ChatMessage::tool("call-fixture", "result two")]);
    let _ = run(&native, &history).await.unwrap();

    let records = server.await.unwrap();
    let body1: Value = serde_json::from_slice(&records[0].body).unwrap();
    assert_eq!(body1.to_string().matches("cache_control").count(), 3);
    let user0 = body1["messages"][0]["content"].as_array().unwrap();
    assert_eq!(user0.len(), 3);
    assert!(user0[0].get("cache_control").is_none() && user0[1].get("cache_control").is_none());
    assert_eq!(user0[2]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(body1["messages"][2]["content"][0]["cache_control"], json!({"type": "ephemeral"}));

    let body2: Value = serde_json::from_slice(&records[1].body).unwrap();
    assert_eq!(body2.to_string().matches("cache_control").count(), 3);
    assert!(body2["messages"][3]["content"].as_array().unwrap().iter().any(|b| b["type"] == "thinking"));
}

#[tokio::test]
async fn native_malformed_and_non_object_tool_arguments_are_preserved_for_recovery() {
    let ws = TempWorkspace::bare("native-bug-sse-2");
    let bad_stream = tool_response().replace("note.txt", "note\\\".txt");
    let bad_json = json_message(
        vec![json!({"type":"tool_use","id":"call-arr","name":"inspect","input":[]})],
        "tool_use",
    );
    let (base, server) = serve(vec![(200, bad_stream), (200, bad_json)]).await;
    let c = client(&ws, &base, None);
    let mut ready = 0usize;
    let r1 = c
        .stream_chat(&[ChatMessage::user("inspect")], c.reply_reserve, &tools(), Arc::new(CancelToken::default()), |d| {
            if matches!(d, StreamDelta::ToolCallReady(_)) {
                ready += 1;
            }
        })
        .await
        .expect("malformed streaming tool args must return recoverable tool call");
    assert_eq!(ready, 0, "malformed streaming tool call must not fire eager ToolCallReady");
    assert_eq!(r1.finish_reason, "tool_calls");
    assert_eq!(r1.tool_calls.len(), 1);
    assert!(r1.tool_calls[0].function.arguments.contains(r#"note".txt"#));

    let r2 = run(&c, &[ChatMessage::user("inspect")]).await.expect("non-object JSON input must return recoverable tool call");
    assert_eq!(r2.finish_reason, "tool_calls");
    assert_eq!(r2.tool_calls[0].function.arguments, "[]");
    assert_eq!(server.await.unwrap().len(), 2);
}
