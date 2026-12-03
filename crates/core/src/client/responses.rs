//! Responses wire translation. Tool execution stays in the existing agent loop.
use super::*;
use crate::types::ToolCallFunction;
use serde_json::json;

pub(super) fn serialize(client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str) -> Result<Vec<u8>, String> {
    let (origin, (effort, changes)) = (client.origin(), client.effort_plan(messages));
    let mut input = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        let content = m.content.as_deref().unwrap_or_default();
        if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
            input.push(json!({"type":"configuration_update","reasoning":{"effort":level}}));
        }
        let mut replayed = false;
        if m.role == "assistant" && m.reasoning_origin.as_deref() == Some(&origin) {
            if let Some(raw) = &m.reasoning_details {
                let items: Vec<Value> =
                    serde_json::from_str(raw.get()).map_err(|_| "invalid stored Responses reasoning")?;
                if !items.iter().all(|item| matches!(item["type"].as_str(), Some("reasoning" | "message" | "function_call"))) {
                    return Err("invalid Responses reasoning item".into());
                }
                if items.iter().all(|item| item["type"] == "reasoning") {
                    input.extend(items);
                } else if visible_matches(&items, m) {
                    input.extend(items);
                    replayed = true;
                } else {
                    input.extend(items.into_iter().filter(|item| item["type"] == "reasoning"));
                }
            }
        }
        if m.role == "tool" {
            let output = match m.images.as_deref().filter(|_| client.images) {
                Some(imgs) => Value::Array(
                    std::iter::once(json!({"type":"input_text","text":content}))
                        .chain(imgs.iter().enumerate().flat_map(|(idx, image)| {
                            let lbl = (imgs.len() >= 2).then(|| image.label.as_deref().filter(|l| !l.is_empty())).flatten()
                                .map(|l| json!({"type":"input_text","text":format!("Image {}: {l}", idx + 1)}));
                            lbl.into_iter().chain(std::iter::once(json!({"type":"input_image","image_url":image.data_url()})))
                        }))
                        .collect(),
                ),
                None => json!(content),
            };
            input.push(json!({"type":"function_call_output","call_id":m.tool_call_id,"output":output}));
        } else if !replayed {
            if !content.is_empty() {
                input.push(json!({"role":if m.role == "system" { "developer" } else { &m.role },"content":content}));
            }
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    input.push(json!({"type":"function_call","call_id":call.id,"name":call.function.name,
                        "arguments":call.function.arguments}));
                }
            }
        }
    }
    let schemas: Vec<Value> = serde_json::from_str(tools).map_err(|_| "invalid frozen tools")?;
    let mut functions = Vec::new();
    for schema in schemas {
        let mut function = schema["function"].as_object().ok_or("invalid function schema")?.clone();
        function.insert("type".into(), json!("function"));
        // Responses normalizes schemas to strict by default. That is lossless
        // for required scalar fields; optional or complex arguments must opt out.
        let parameters = &function["parameters"];
        let required = parameters["required"].as_array();
        let required_scalars = parameters["properties"].as_object().is_some_and(|properties| {
            properties.iter().all(|(name, property)| {
                required.is_some_and(|required| required.iter().any(|r| r == name))
                    && matches!(property["type"].as_str(), Some("string" | "number" | "integer" | "boolean"))
            })
        }) && parameters.get("additionalProperties").is_none_or(|v| v == false);
        if !required_scalars {
            function.insert("strict".into(), json!(false));
        }
        functions.push(Value::Object(function));
    }
    // OpenAI/loopback Responses takes `additional_tools`; other servers use `tools`.
    let openai = client.chatgpt.is_some()
        || crate::providers::url_host(&client.base_url).is_some_and(|h| h == "api.openai.com" || crate::providers::is_loopback_host(&h, false));
    if !functions.is_empty() && openai && !crate::providers::TOOLS_FIELD.iter().any(|(h, p)| crate::providers::serves(&client.base_url, &client.model, h, p)) {
        let at = usize::from(input.first().is_some_and(|item| item["role"] == "developer"));
        input.insert(at, json!({"type":"additional_tools","role":"developer","tools":std::mem::take(&mut functions)}));
    }
    let mut body = json!({"model":client.model,"input":input,"store":false,"stream":true,
        "include":["reasoning.encrypted_content"]});
    if !functions.is_empty() { body["tools"] = json!(functions); }
    if let Some(effort) = effort {
        body["reasoning"] = json!({"effort": effort});
    }
    if crate::providers::route_supports_text_verbosity(&client.model) {
        body["text"] = json!({"verbosity": "low"});
    }
    // Both OpenAI routes take it: the subscription one refuses
    // `prompt_cache_retention` and `user`, not this.
    if let Some(key) = &client.cache_key {
        body["prompt_cache_key"] = json!(key);
    }
    // Subscription Responses rejects output-token and sampling parameters. The
    // harness's local context reservation and turn-spend admission still apply.
    if client.chatgpt.is_none() {
        body["max_output_tokens"] = json!(limit);
        if let Some(t) = client.temperature {
            body["temperature"] = json!(t);
        }
    }
    serde_json::to_vec(&body).map_err(|_| "cannot serialize Responses request".into())
}

pub(super) fn usage_hint(message: String, raw: &str) -> String {
    if raw.contains("subscription_sharing_usage_limit_exceeded") {
        format!("{message}. ChatGPT plan or app limit reached. Manage usage: https://chatgpt.com/settings/usage")
    } else {
        message
    }
}

pub(super) fn plan_limit(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|v| v["error"]["code"] == "subscription_sharing_usage_limit_exceeded")
}

fn failure(value: &Value) -> ServerFailure {
    let raw = value.to_string();
    let mut failure = server_failure(value, &raw);
    if value["code"] == "subscription_sharing_usage_limit_exceeded" {
        (failure.retryable, failure.limited) = (false, false);
    }
    if matches!(
        value["code"].as_str(),
        Some("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable")
    ) {
        failure.retryable = true;
    }
    failure.message = usage_hint(failure.message, &raw);
    if let Some(param) = value["param"].as_str() {
        failure.message.push_str(&format!(" (param: {})", truncate(param, 120)));
    }
    failure
}

pub(super) fn http_failure(raw: &str, request_id: Option<&str>) -> String {
    let message = match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.get("error").is_some() => failure(&value["error"]).message,
        _ => usage_hint(describe_backend(raw), raw),
    };
    match request_id {
        Some(id) => format!("{message} (request ID: {})", truncate(id, 120)),
        None => message,
    }
}

fn replay_message(item: &Value) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("type".into(), json!("message"));
    out.insert("role".into(), json!(item["role"].as_str().unwrap_or("assistant")));
    out.insert("content".into(), item["content"].clone());
    if let Some(phase) = item.get("phase").filter(|v| !v.is_null()) {
        out.insert("phase".into(), phase.clone());
    }
    if let Some(status) = item.get("status").filter(|v| v.as_str() == Some("completed")) {
        out.insert("status".into(), status.clone());
    }
    Value::Object(out)
}

/// A message's output text and refusals in order, and whether it refused.
fn message_text(parts: &[Value]) -> (String, bool) {
    let (mut text, mut refused) = (String::new(), false);
    for part in parts {
        let key = match part["type"].as_str() { Some("output_text") => "text", Some("refusal") => "refusal", _ => continue };
        refused |= key == "refusal";
        text.push_str(part[key].as_str().unwrap_or_default());
    }
    (text, refused)
}

fn visible_matches(items: &[Value], message: &ChatMessage) -> bool {
    let (mut text, mut calls) = (String::new(), Vec::new());
    for item in items {
        match item["type"].as_str() {
            Some("message") => {
                let Some(parts) = item["content"].as_array().filter(|_| item["role"] == "assistant") else { return false };
                text.push_str(&message_text(parts).0);
            }
            Some("function_call") => calls.push(item),
            Some("reasoning") => {}
            _ => return false,
        }
    }
    let expected = message.tool_calls.as_deref().unwrap_or(&[]);
    text == message.content.as_deref().unwrap_or("")
        && calls.len() == expected.len()
        && calls.iter().zip(expected).all(|(item, call)| {
            item["call_id"] == call.id && item["name"] == call.function.name && item["arguments"] == call.function.arguments
        })
}

fn complete(value: &Value) -> Result<CompletionResult, String> {
    if value["status"] != "completed" {
        return Err("Responses did not complete successfully".into());
    }
    let output = value["output"].as_array().ok_or("Responses completed without output")?;
    let mut result = cancelled_response();
    result.finish_reason = "stop".into();
    let (mut replay, mut ids) = (Vec::new(), std::collections::HashSet::new());
    let (mut has_reasoning, mut has_phase, mut interleaved, mut stage) = (false, false, false, 0u8);
    for item in output {
        if item.get("status").is_some_and(|status| !status.is_null() && status != "completed") {
            return Err("Responses returned an unfinished output item".into());
        }
        match item["type"].as_str() {
            Some("message") => {
                let (text, refused) = message_text(item["content"].as_array().ok_or("invalid Responses message")?);
                result.content.push_str(&text);
                if refused { result.finish_reason = "refusal".into(); }
                has_phase |= item.get("phase").is_some_and(|v| !v.is_null());
                if stage >= 1 { interleaved = true; }
                stage = 1;
                replay.push(replay_message(item));
            }
            Some("reasoning") => {
                has_reasoning = true;
                if stage > 0 { interleaved = true; }
                replay.push(item.clone());
            }
            Some("function_call") => {
                if result.tool_calls.len() >= MAX_TOOL_CALLS {
                    return Err("Responses exceeded the tool-call limit".into());
                }
                let field = |key| item[key].as_str().filter(|s| !s.is_empty()).ok_or("invalid Responses function call");
                let (id, name, arguments) = (field("call_id")?, field("name")?, field("arguments")?);
                if !ids.insert(id) || item.get("namespace").is_some_and(|n| !n.is_null()) {
                    return Err("Responses returned a duplicate call or unknown tool namespace".into());
                }
                stage = 2;
                replay.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments}));
                result.tool_calls.push(ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: ToolCallFunction { name: name.into(), arguments: arguments.into() },
                    extra_content: None,
                });
            }
            _ => return Err("Responses returned an unsupported output item".into()),
        }
    }
    if !result.tool_calls.is_empty() {
        result.finish_reason = "tool_calls".into();
    }
    result.reasoning_details = (has_reasoning || has_phase || interleaved)
        .then(|| serde_json::value::to_raw_value(&replay))
        .transpose()
        .map_err(|_| "invalid reasoning")?;
    result.usage = parse_usage(&value["usage"]);
    Ok(result)
}

/// A reply the output limit cut (`response.incomplete` for `max_output_tokens`), as Chat Completions reports one:
/// finish `length` with the text that arrived, so the turn continues. Completed function calls (valid JSON object
/// arguments and `status` absent/null/`completed`) are preserved to run; incomplete or truncated calls are dropped.
/// Completed reasoning and message phase/order are kept for replay.
fn cut(items: Value, streamed: String, usage: &Value) -> CompletionResult {
    let mut result = CompletionResult { finish_reason: "length".into(), usage: parse_usage(usage), ..cancelled_response() };
    let (mut replay, mut ids) = (Vec::new(), std::collections::HashSet::new());
    let (mut has_reasoning, mut has_phase, mut interleaved, mut stage) = (false, false, false, 0u8);
    for item in items.as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                let Some(parts) = item["content"].as_array() else { continue };
                let text = message_text(parts).0;
                result.content.push_str(&text);
                if !text.is_empty() {
                    has_phase |= item.get("phase").is_some_and(|v| !v.is_null());
                    if stage >= 1 { interleaved = true; }
                    stage = 1;
                    replay.push(replay_message(item));
                }
            }
            Some("reasoning") if item.get("status").is_none_or(|s| s.is_null() || s == "completed") => {
                has_reasoning = true;
                if stage > 0 { interleaved = true; }
                replay.push(item.clone());
            }
            Some("function_call") if item.get("status").is_none_or(|s| s.is_null() || s == "completed") => {
                if result.tool_calls.len() >= MAX_TOOL_CALLS
                    || item.get("namespace").is_some_and(|n| !n.is_null())
                {
                    continue;
                }
                let field = |key| item[key].as_str().filter(|s| !s.is_empty());
                let (Some(id), Some(name), Some(arguments)) = (field("call_id"), field("name"), field("arguments")) else {
                    continue;
                };
                if !serde_json::from_str::<Value>(arguments).is_ok_and(|v| v.is_object()) || !ids.insert(id) {
                    continue;
                }
                stage = 2;
                replay.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments}));
                result.tool_calls.push(ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: ToolCallFunction { name: name.into(), arguments: arguments.into() },
                    extra_content: None,
                });
            }
            _ => {}
        }
    }
    if result.content.len() < streamed.len() {
        result.content = streamed;
        replay.retain(|item| item["type"] == "reasoning");
    }
    result.calls_complete = !result.tool_calls.is_empty();
    result.reasoning_details = ((has_reasoning || has_phase || interleaved) && !replay.is_empty())
        .then(|| serde_json::value::to_raw_value(&replay).ok())
        .flatten();
    result
}

/// Completion is an explicit terminal event. Incomplete or cut streams never dispatch tools.
pub(super) async fn read(
    resp: reqwest::Response,
    cancelled: &crate::state::CancelToken,
    idle: std::time::Duration,
    on_delta: &mut impl FnMut(StreamDelta),
    partial: &mut bool,
) -> (CompletionResult, Option<Unfinished>) {
    let mut result = cancelled_response();
    result.finish_reason = TRUNCATED.into();
    let request_id = resp.headers().get("x-request-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let failed = |value: &Value| {
        let mut failure = failure(value);
        if let Some(id) = &request_id {
            failure.message.push_str(&format!(" (request ID: {})", truncate(id, 120)));
        }
        Some(Unfinished::Failed(failure))
    };
    let mut stream = resp.bytes_stream();
    let mut events = SseEvents::default();
    let mut output = std::collections::BTreeMap::new();
    let mut received = 0;
    loop {
        let next = tokio::select! {
            chunk = tokio::time::timeout(idle, stream.next()) => chunk,
            _ = cancelled.cancelled() => { result.finish_reason = "cancelled".into(); return (result, None); }
        };
        let chunk = match next {
            Ok(Some(Ok(chunk))) => chunk,
            Err(_) => return (result, Some(Unfinished::Silent(silence(idle)))),
            _ => return (result, Some(Unfinished::Interrupted("Responses stream ended before response.completed".into()))),
        };
        if chunk.len() > MAX_RESPONSE_BYTES - received {
            return (result, None);
        }
        received += chunk.len();
        for data in events.push(&chunk) {
            let Ok(mut event) = serde_json::from_slice::<Value>(&data) else {
                return (result, Some(Unfinished::Interrupted("invalid Responses event".into())));
            };
            match event["type"].as_str() {
                Some("response.output_text.delta" | "response.refusal.delta") => {
                    if let Some(text) = event["delta"].as_str() {
                        result.content.push_str(text);
                        on_delta(StreamDelta::Content(text.into()));
                    }
                }
                Some("response.reasoning_summary_text.delta") => {
                    if let Some(text) = event["delta"].as_str() {
                        *partial |= !text.is_empty();
                        on_delta(StreamDelta::Reasoning(text.into()));
                    }
                }
                Some("response.function_call_arguments.delta" | "response.reasoning_text.delta") => {
                    *partial |= event["delta"].as_str().is_some_and(|s| !s.is_empty());
                }
                Some("response.output_item.done") => {
                    let Some(index) = event["output_index"].as_u64() else {
                        return (result, failed(&json!({"message":"Responses output item lacks an index"})));
                    };
                    *partial = true;
                    if output.insert(index, event["item"].take()).is_some() {
                        return (result, failed(&json!({"message":"Responses returned a duplicate output index"})));
                    }
                }
                Some("response.completed") => {
                    let mut response = event["response"].take();
                    // Some streaming endpoints omit output from the terminal event.
                    // Finished items remain inert until successful completion arrives.
                    if response["output"].as_array().is_none_or(Vec::is_empty) && !output.is_empty() {
                        if output.keys().enumerate().any(|(expected, actual)| expected as u64 != *actual) {
                            return (result, failed(&json!({"message":"Responses completed with missing output items"})));
                        }
                        response["output"] = Value::Array(output.into_values().collect());
                    }
                    drain(stream);
                    return match complete(&response) {
                        Ok(done) => {
                            if result.content.is_empty() && !done.content.is_empty() {
                                on_delta(StreamDelta::Content(done.content.clone()));
                            }
                            (done, None)
                        }
                        Err(message) => (result, Some(Unfinished::Failed(ServerFailure::fatal(message)))),
                    }
                }
                Some("response.failed") => return (result, failed(&event["response"]["error"])),
                Some("error") => {
                    let err = event.get("error").filter(|v| v.is_object()).unwrap_or(&event);
                    return (result, failed(err));
                }
                Some("response.incomplete") if event["response"]["incomplete_details"]["reason"] == "max_output_tokens" => {
                    let items = if event["response"]["output"].as_array().is_none_or(Vec::is_empty) { output.into_values().collect() } else { event["response"]["output"].take() };
                    drain(stream);
                    return (cut(items, result.content, &event["response"]["usage"]), None);
                }
                Some("response.incomplete") => return (result, None),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn endpoint(replies: Vec<(u16, String)>) -> (ChatClient, Arc<std::sync::Mutex<Vec<Vec<u8>>>>, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = ChatClient::new(format!("http://{}", listener.local_addr().unwrap()), None, "fixture".into(), None, 64);
        client.wire_api = crate::providers::WireApi::Responses;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let job = tokio::spawn(async move {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 8192];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert_ne!(n, 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let len: usize = String::from_utf8_lossy(&bytes[..end]).lines().find_map(|l| {
                            l.to_ascii_lowercase().strip_prefix("content-length:").map(|s| s.trim().parse().unwrap())
                        }).unwrap();
                        if bytes.len() >= end + 4 + len {
                            recorded.lock().unwrap().push(bytes[end + 4..end + 4 + len].to_vec());
                            break;
                        }
                    }
                }
                let header = format!("HTTP/1.1 {status} fixture\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            }
        });
        (client, requests, job)
    }

    fn completed(text: &str) -> String {
        format!("data: {}\n\n", json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"message","status":"completed","content":[{"type":"output_text","text":text}]}]}}))
    }

    #[tokio::test]
    async fn http_rate_limits_retry_within_budget_and_plan_limits_stop_immediately() {
        for (replies, expected_requests, expected_error) in [
            (vec![(429, json!({"error":{"code":"rate_limit_exceeded","message":"busy"}}).to_string()),
                (200, completed("recovered"))], 2, None),
            (vec![(429, json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"app limit"}}).to_string()),
                (200, completed("unexpected"))], 1, Some("https://chatgpt.com/settings/usage")),
            (vec![(429, json!({"error":{"code":"rate_limit_exceeded","message":"busy"}}).to_string()); 21], 20, Some("backend reported an error (rate_limit_exceeded): busy")),
            (vec![(400, json!({"message":"request rejected"}).to_string())], 1, Some("request rejected")),
            (vec![(200, format!("data: {}\n\n", json!({"type":"error","code":"server_error","message":"busy"}))),
                (200, completed("recovered"))], 2, None),
            (vec![(200, format!("data: {}\n\n", json!({"type":"error","code":"server_error","message":"busy"}))); 9],
                8, Some("backend reported an error (server_error): busy")),
        ] {
            let streamed_error = replies[0].0 == 200;
            let budget = if replies[0].0 == 429 { super::super::RATE_LIMIT_ATTEMPTS } else { 8 };
            let (client, requests, job) = endpoint(replies).await;
            let mut retries = Vec::new();
            let mut reasons = Vec::new();
            let mut visible = String::new();
            let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
                if let StreamDelta::Retry { attempt, max_attempts, ref reason } = delta {
                    retries.push((attempt, max_attempts));
                    reasons.push(reason.clone());
                }
                if let StreamDelta::Content(text) = delta { visible.push_str(&text); }
            }).await;
            job.abort();
            match expected_error {
                Some(message) => assert!(result.err().unwrap().contains(message)),
                None => {
                    assert_eq!(result.unwrap().content, "recovered");
                    assert_eq!(visible, "recovered");
                }
            }
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), expected_requests);
            assert!(requests.windows(2).all(|pair| pair[0] == pair[1]));
            assert_eq!(retries, (2..=expected_requests as u32).map(|attempt| (attempt, budget)).collect::<Vec<_>>());
            if streamed_error { assert!(reasons[0].contains("server_error")); }
        }
        let (client, requests, job) = endpoint(vec![(200, String::new()); 9]).await;
        let mut retries = Vec::new();
        let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
            if let StreamDelta::Retry { attempt, .. } = delta { retries.push(attempt); }
        }).await.unwrap();
        job.abort();
        assert_eq!(result.finish_reason, TRUNCATED);
        assert_eq!(requests.lock().unwrap().len(), 8);
        assert_eq!(retries, vec![2, 3, 4, 5, 6, 7, 8]);
        for reply in [
            (200, String::new()),
            (200, format!("data: {}\n\n", json!({"type":"error","code":"server_error","message":"busy"}))),
            (429, json!({"error":{"code":"rate_limit_exceeded","message":"busy"}}).to_string()),
        ] {
            let (client, requests, job) = endpoint(vec![reply; 2]).await;
            let cancelled = Arc::new(crate::state::CancelToken::default());
            let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", cancelled.clone(), |delta| {
                if matches!(delta, StreamDelta::Retry { .. }) { cancelled.cancel(); }
            }).await.unwrap();
            job.abort();
            assert_eq!(result.finish_reason, "cancelled");
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn streamed_byte_limit_rejects_a_late_completed_call() {
        let first = format!("data: {}\n\n", json!({"type":"response.output_item.done","output_index":0,
            "item":{"type":"function_call","status":"completed","call_id":"call-1","name":"write_file","arguments":"{}"}}));
        let terminal = format!("data: {}\n\n", json!({"type":"response.completed","response":{"status":"completed"}}));
        let comment = format!(":{}\n\n", "x".repeat(4093));
        for excess in [0, 1] {
            let padding = MAX_RESPONSE_BYTES + excess - first.len() - terminal.len();
            let frames = (padding - 3) / comment.len();
            let mut body = first.clone() + &comment.repeat(frames);
            body.push_str(&format!(":{}\n\n", "x".repeat(padding - frames * comment.len() - 3)));
            body.push_str(&terminal);
            assert_eq!(body.len(), MAX_RESPONSE_BYTES + excess);
            let (client, _, job) = endpoint(vec![(200, body)]).await;
            let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap();
            assert_eq!(result.finish_reason, if excess == 0 { "tool_calls" } else { TRUNCATED });
            assert_eq!(result.tool_calls.len(), usize::from(excess == 0));
            job.await.unwrap();
        }
    }

    #[tokio::test]
    async fn multiline_sse_data_preserves_json_token_boundaries() {
        for (separator, valid) in [("\ndata: ", true), ("1\ndata: 2", false)] {
            let body = format!("data: {}\n\n", json!({"type":"response.completed","response":{"status":"completed",
                "output":[{"type":"message","status":"completed","content":[{"type":"refusal","refusal":"Declined"}]},
                {"type":"function_call","call_id":"call-1","name":"write_file","arguments":"{}"}],
                "usage":{"input_tokens":12,"output_tokens":1}}}));
            let body = if valid {
                body.replace("\"response\":", &format!("\"response\":{separator}"))
            } else {
                body.replace("\"input_tokens\":12", &format!("\"input_tokens\":{separator}"))
            };
            let (client, _, job) = endpoint(vec![(200, body)]).await;
            let response = reqwest::Client::new().post(client.endpoint()).body("{}").send().await.unwrap();
            let (result, unfinished) = read(response, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
            if valid {
                assert!(unfinished.is_none());
                assert_eq!(result.tool_calls.len(), 1);
                assert_eq!(result.finish_reason, "tool_calls");
                assert_eq!(result.content, "Declined");
                assert_eq!(result.usage.unwrap().prompt_tokens, 12);
            } else {
                assert!(matches!(unfinished, Some(Unfinished::Interrupted(_))));
                assert!(result.tool_calls.is_empty());
            }
            job.await.unwrap();
        }
        // Cut at the output limit, it is a reply cut at `length`: the text that arrived, the reasoning that finished,
        // and no call.
        let reasoning = json!({"type":"reasoning","id":"rs_1","status":"completed","encrypted_content":"e"});
        let incomplete = |output: Value| json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
            "output":output,"usage":{"input_tokens":12,"output_tokens":4096}}});
        for (events, content, kept) in [
            (vec![incomplete(json!([reasoning, {"type":"message","status":"incomplete","content":[{"type":"output_text","text":"half an ans"}]}]))], "half an ans", true),
            (vec![json!({"type":"response.output_text.delta","delta":"streamed te"}), incomplete(json!([]))], "streamed te", false),
            (vec![json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
                incomplete(json!([reasoning, {"type":"function_call","status":"incomplete","call_id":"c","name":"write_file","arguments":"{\"path\":\"a"}]))], "", true),
        ] {
            let body: String = events.iter().map(|event| format!("data: {event}\n\n")).collect();
            let (client, _, job) = endpoint(vec![(200, body)]).await;
            let response = reqwest::Client::new().post(client.endpoint()).body("{}").send().await.unwrap();
            let (result, unfinished) = read(response, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
            assert!(unfinished.is_none() && result.tool_calls.is_empty());
            assert_eq!((result.finish_reason.as_str(), result.content.as_str(), result.reasoning_details.is_some()), ("length", content, kept));
            assert!(result.hit_output_cap(4096) && result.usage.unwrap().prompt_tokens == 12);
            job.await.unwrap();
        }
        let (client, _, job) = endpoint(vec![(200, format!("data: {}\n\n", json!({"type":"response.incomplete"})))]).await;
        let response = reqwest::Client::new().post(client.endpoint()).body("{}").send().await.unwrap();
        let (result, unfinished) = read(response, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
        assert!(unfinished.is_none());
        assert_eq!(result.finish_reason, TRUNCATED);
        job.await.unwrap();
    }

    #[test]
    fn each_message_goes_as_its_stored_text_and_complex_tool_schemas_keep_their_shape() {
        let client = ChatClient::new("http://127.0.0.1".into(), None, "fixture".into(), None, 64);
        // A prompt cache that ends its entry at the newest user message or
        // tool output holds the stored text, as the next request sends it.
        for (last, key) in [
            (ChatMessage::user("task"), "content"),
            (ChatMessage::tool("call-1", "result"), "output"),
            (ChatMessage::assistant(Some("answer".into()), None), "content"),
        ] {
            let messages = [ChatMessage::system("rules"), last.clone()];
            let body: Value = serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, "[]").unwrap()).unwrap();
            assert_eq!(body["input"][0]["content"], "rules");
            let input = body["input"].as_array().unwrap();
            assert_eq!(input.len(), 2);
            assert_eq!(input[1][key], last.content.unwrap());
        }
        for parameters in [
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":[],"additionalProperties":false}),
            json!({"type":"object","properties":{"value":{"type":"array","items":{"type":"string"}}},"required":["value"],"additionalProperties":false}),
            json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":true}),
        ] {
            let tools = json!([{"type":"function","function":{"name":"fixture","parameters":parameters}}]);
            let body: Value = serde_json::from_slice(&serialize(&client, &[], client.reply_reserve, &tools.to_string()).unwrap()).unwrap();
            assert_eq!(body["input"][0]["tools"][0]["strict"], false);
            assert_eq!(body["input"][0]["tools"][0]["parameters"], parameters);
        }
        for same_origin in [true, false] {
            let mut message = ChatMessage::assistant(Some("answer".into()), None);
            message.reasoning_details = Some(RawValue::from_string(json!([{"type":"reasoning","encrypted_content":"opaque"}]).to_string()).unwrap());
            message.reasoning_origin = Some(if same_origin { client.origin() } else { "different-origin".into() });
            let body = serialize(&client, &[message], client.reply_reserve, "[]").unwrap();
            assert_eq!(String::from_utf8(body).unwrap().contains("opaque"), same_origin);
        }
    }

    /// OpenAI's `additional_tools` input item is sent only to OpenAI's own host
    /// (`api.openai.com`), ChatGPT subscriptions, and loopback (local tests and
    /// meters) unless `TOOLS_FIELD` excludes the model (`grok-*`). Third-party
    /// Responses gateways (OpenRouter, Azure OpenAI, LiteLLM, xAI, etc.) get
    /// the standard top-level `tools` field instead.
    #[test]
    fn a_server_without_the_tools_item_gets_the_tools_field() {
        assert_eq!(crate::providers::TOOLS_FIELD, [("api.x.ai", "grok-")]);
        let fixture = json!([{"type":"function","function":{"name":"fixture","parameters":{"type":"object"}}}]).to_string();
        let body = |url: &str, model: &str, tools: &str| -> Value {
            let client = ChatClient::new(url.into(), None, model.into(), None, 64);
            let messages = [ChatMessage::system("rules"), ChatMessage::user("task")];
            serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, tools).unwrap()).unwrap()
        };
        let openai = body("https://api.openai.com/v1", "gpt-5.6", &fixture);
        assert_eq!(openai["input"][1]["type"], "additional_tools");
        let functions = &openai["input"][1]["tools"];
        assert_eq!(functions.as_array().unwrap().len(), 1);
        let messages = json!([{"role":"developer","content":"rules"},{"role":"user","content":"task"}]);
        for (url, model) in [
            ("https://api.x.ai/v1", "m"),
            (" https://API.x.ai/v1/ ", "m"),
            ("http://127.0.0.1:8080/v1", "grok-4.7"),
            ("https://openrouter.ai/api/v1", "x-ai/Grok-4.7"),
            ("https://openrouter.ai/api/v1", "openai/gpt-5.6"),
            ("https://openrouter.ai/api/v1", "grok/m"),
            ("https://my-res.openai.azure.com/openai/v1", "gpt-5.6"),
            ("https://litellm.example.com/v1", "gpt-5.6"),
            ("https://api.x.ai.example/v1", "x-grok-4.7"),
            ("not a url", "grok"),
        ] {
            let field = body(url, model, &fixture);
            assert_eq!((&field["tools"], &field["input"]), (functions, &messages), "{model} at {url}");
            assert_eq!(body(url, model, "[]").get("tools"), None, "{model} at {url}");
        }
        for (url, model) in [
            ("https://api.openai.com/v1", "gpt-5.6"),
            (" https://API.OpenAI.com/v1/ ", "m"),
            ("http://127.0.0.1:8080/v1", "m"),
            ("http://localhost:8080/v1", "gpt-5.6"),
            ("http://[::1]:8080/v1", "x-grok-4.7"),
            ("http://127.0.0.1:8080/v1", "grok/m"),
        ] {
            let item = body(url, model, &fixture);
            assert_eq!((&item["input"][1]["tools"], item.get("tools")), (functions, None), "{model} at {url}");
            assert_eq!(body(url, model, "[]")["input"], messages, "{model} at {url}");
        }
        let dir = std::env::temp_dir().join(format!("omx-resp-tools-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = ChatClient::new(crate::chatgpt::API.into(), None, "gpt-5.6".into(), None, 64);
        plan.chatgpt = Some(crate::chatgpt::tests::seeded(&dir));
        let sent: Value = serde_json::from_slice(&serialize(&plan, &[ChatMessage::system("rules"), ChatMessage::user("task")], plan.reply_reserve, &fixture).unwrap()).unwrap();
        assert_eq!((&sent["input"][1]["tools"], sent.get("tools")), (functions, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A turn that changed the effort keeps its prompt after a cut, so the
    /// notes request carries the history before it, which every earlier
    /// request sent at the effort it opened with. The notes request names that
    /// effort at its top as they did and the change just ahead of its ask, so
    /// everything ahead of the ask is what an earlier request sent.
    #[test]
    fn the_notes_request_keeps_the_effort_earlier_requests_named_at_the_top() {
        use crate::config::ReasoningEffort::{High, Low};
        let mut client = ChatClient::new("https://api.openai.com/v1".into(), None, "gpt-6.1-sol".into(), None, 64);
        client.wire_api = crate::providers::WireApi::Responses;
        client.reasoning_effort = Some(Low);
        let mut history = vec![ChatMessage::system("rules")];
        for turn in 0..3 {
            history.push(ChatMessage { effort: Some(client.effort_stamp()), ..ChatMessage::user(format!("task {turn}")) });
            history.push(ChatMessage::assistant(Some(format!("done {turn}")), None));
        }
        let earlier: Value = serde_json::from_slice(&serialize(&client, &history, client.reply_reserve, "[]").unwrap()).unwrap();
        client.reasoning_effort = Some(High);
        // The notes request sends the whole history, then the ask.
        let notes = crate::compaction::notes_messages(&client, &history);
        let sent: Value = serde_json::from_slice(&serialize(&client, &notes, client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(sent["reasoning"], earlier["reasoning"], "the top names the effort the conversation opened with");
        let (input, before) = (sent["input"].as_array().unwrap(), earlier["input"].as_array().unwrap());
        assert_eq!(input[..before.len()], before[..], "every item ahead of the ask is one an earlier request sent");
        assert_eq!(input[before.len()], json!({"type":"configuration_update","reasoning":{"effort":"high"}}));
        assert_eq!(input.len(), before.len() + 2, "the change, then the ask");
    }

    /// A GPT-6 conversation keeps the effort it opened with at the top of
    /// every request and sends each later choice as a `configuration_update`
    /// just ahead of the prompt it was made for, so a change appends to what
    /// the requests before it sent. Only the prompts this route ran and a
    /// reply answered count, and the newest. Where the model, the wire or the
    /// route documents no such item, or the prompts in the history do not end
    /// on the current effort or return to the default, the top names the
    /// current effort and no item goes, as before.
    #[test]
    fn an_effort_change_rides_the_history_where_the_model_takes_it() {
        use crate::config::ReasoningEffort::{High, Medium};
        let history = |client: &ChatClient, efforts: &[&str]| {
            let mut messages = vec![ChatMessage::system("rules")];
            for (turn, effort) in efforts.iter().enumerate() {
                messages.push(ChatMessage::user("note"));
                messages.push(ChatMessage { effort: Some(format!("{effort} {}", client.origin())), ..ChatMessage::user(format!("task {turn}")) });
                messages.push(ChatMessage::assistant(Some(format!("done {turn}")), None));
            }
            messages
        };
        let body = |client: &ChatClient, messages: &[ChatMessage]| -> Value {
            serde_json::from_slice(&serialize(client, messages, client.reply_reserve, "[]").unwrap()).unwrap()
        };
        let update = |effort: &str| json!({"type":"configuration_update","reasoning":{"effort":effort}});
        let mut client = ChatClient::new("https://api.openai.com/v1".into(), None, "gpt-6.1-sol".into(), None, 64);
        client.wire_api = crate::providers::WireApi::Responses;
        client.reasoning_effort = Some(High);
        let sent = body(&client, &history(&client, &["default", "high"]));
        assert!(sent.get("reasoning").is_none(), "the top keeps the default the conversation opened with: {sent}");
        assert_eq!(sent["input"][5], update("high"));
        assert_eq!(sent["input"][6], json!({"role":"user","content":"task 1"}), "the change goes just ahead of its prompt");
        let messages = history(&client, &["high", "medium", "high"]);
        let sent = body(&client, &messages);
        assert_eq!(sent["reasoning"], json!({"effort":"high"}));
        let updates: Vec<&Value> = sent["input"].as_array().unwrap().iter().filter(|item| item["type"] == "configuration_update").collect();
        assert_eq!(updates, [&update("medium"), &update("high")]);
        assert_eq!(client.effort_plan(&messages), (Some(High), vec![(5, Medium), (8, High)]));
        assert_eq!(client.effort_plan(&messages[..9]), (Some(High), vec![(5, Medium), (8, High)]), "the newest prompt counts before its reply");
        assert_eq!(client.effort_plan(&history(&client, &["high", "high"])), (Some(High), vec![]), "an unchanged effort sends no item");
        let mut refused = history(&client, &["none", "medium", "high"]);
        refused.remove(3);
        assert_eq!(client.effort_plan(&refused), (Some(Medium), vec![(7, High)]), "an effort no reply answered never goes again");
        let mut terra = ChatClient::new("https://api.openai.com/v1".into(), None, "gpt-6.1-terra".into(), None, 64);
        terra.wire_api = crate::providers::WireApi::Responses;
        let mut switched = history(&terra, &["none"]);
        switched.extend(history(&client, &["medium", "high"]).into_iter().skip(1));
        assert_eq!(client.effort_plan(&switched), (Some(Medium), vec![(8, High)]), "an effort another model took never goes again");
        client.model = "openai/GPT-6.1-sol".into();
        assert_eq!(client.effort_plan(&history(&client, &["high", "medium", "high"])).1.len(), 2, "a gateway's vendor prefix names the same model");
        let current = (Some(High), vec![]);
        assert_eq!(client.effort_plan(&history(&client, &["high", "medium"])), current, "the history does not end on the current effort");
        assert_eq!(client.effort_plan(&messages[..1]), current, "no prompt says the effort");
        assert_eq!(client.effort_plan(&history(&client, &["default", "high", "default", "high"])), current, "a return to the default stays unnamed");
        client.reasoning_effort = None;
        assert_eq!(client.effort_plan(&history(&client, &["high", "default"])), (None, vec![]), "no item names the default");
        client.reasoning_effort = Some(High);
        for (model, wire) in [("gpt-5.6", crate::providers::WireApi::Responses), ("gpt-6.1-sol", crate::providers::WireApi::ChatCompletions)] {
            (client.model, client.wire_api) = (model.into(), wire);
            assert_eq!(client.effort_plan(&history(&client, &["high", "medium", "high"])), current, "{model} over {wire:?}");
        }
        client.wire_api = crate::providers::WireApi::Responses;
        let dir = std::env::temp_dir().join(format!("openmax-effort-plan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        client.chatgpt = Some(crate::chatgpt::tests::seeded(&dir));
        let sent = body(&client, &history(&client, &["high", "medium", "high"]));
        assert_eq!(sent["reasoning"], json!({"effort":"high"}));
        assert!(!sent.to_string().contains("configuration_update"), "a ChatGPT plan's route documents no such item: {sent}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn subscription_request_omits_unsupported_options_without_changing_key_requests() {
        let dir = std::env::temp_dir().join(format!("openmax-response-body-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut client = ChatClient::new(crate::chatgpt::API.into(), None, "fixture".into(), Some(0.5), 4096).for_conversation("session");
        client.wire_api = crate::providers::WireApi::Responses;
        client.chatgpt = Some(crate::chatgpt::tests::seeded(&dir));
        assert!(client.sends_credential());
        let messages = [ChatMessage::system("rules"), ChatMessage::user("task")];
        let body: Value = serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, "[]").unwrap()).unwrap();
        for key in ["max_output_tokens", "temperature", "previous_response_id", "conversation", "background", "tools",
            "prompt_cache_retention", "user"] {
            assert!(body.get(key).is_none(), "{key}");
        }
        let refusal = "backend returned 400 Bad Request: Requested token count exceeds the model's maximum context length of 262144 tokens. You requested a total of 263096 tokens: 259000 tokens from the input messages and 4096 tokens for the completion.";
        assert_eq!(crate::compaction::counted_reply_room(refusal, client.reply_reserve, client.chatgpt.is_none()), None);
        assert_eq!(crate::compaction::counted_reply_room(refusal, client.reply_reserve, true), Some((259_000, 2888)));
        let cache_key = body["prompt_cache_key"].as_str().expect("the subscription route takes prompt_cache_key").to_owned();
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        let origin = client.origin();
        assert!(body.get("reasoning").is_none());
        client.reasoning_effort = Some(crate::config::ReasoningEffort::High);
        let explicit: Value = serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(explicit["reasoning"], json!({"effort":"high"}));
        assert!(explicit.get("temperature").is_none());
        assert!(explicit.get("max_output_tokens").is_none());
        assert_eq!(client.origin(), origin, "effort does not change opaque-reasoning ownership");
        client.chatgpt = None;
        assert_ne!(client.origin(), origin);
        let body: Value = serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(body["max_output_tokens"], 4096);
        assert_eq!(body["temperature"], 0.5);
        assert_eq!(body["prompt_cache_key"], cache_key.as_str());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn phase_and_interleaved_items_round_trip_with_fallback_and_legacy_support() {
        let mut client = ChatClient::new("https://api.openai.com/v1".into(), None, "fixture".into(), None, 64);
        client.wire_api = crate::providers::WireApi::Responses;
        let serialize_one = |c: &ChatClient, msg: &ChatMessage| -> Vec<Value> {
            let body: Value = serde_json::from_slice(&serialize(c, std::slice::from_ref(msg), c.reply_reserve, "[]").unwrap()).unwrap();
            body["input"].as_array().unwrap().clone()
        };
        let to_msg = |done: CompletionResult, origin: Option<String>| {
            let mut m = ChatMessage::assistant(
                (!done.content.is_empty()).then_some(done.content),
                (!done.tool_calls.is_empty()).then_some(done.tool_calls),
            );
            m.reasoning_details = done.reasoning_details;
            m.reasoning_origin = origin;
            m
        };

        // 1. Reasoning + commentary message + tool call strips server-only IDs and avoids duplication.
        let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"enc-1"});
        let commentary = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
            "phase":"commentary","content":[{"type":"output_text","text":"Checking files"}]});
        let call = json!({"id":"fc_1","type":"function_call","status":"completed",
            "call_id":"call-1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"});
        let done = complete(&json!({"status":"completed","output":[reasoning, commentary, call]})).unwrap();
        let assistant = to_msg(done, Some(client.origin()));
        let expected_msg = json!({"type":"message","role":"assistant","status":"completed",
            "phase":"commentary","content":[{"type":"output_text","text":"Checking files"}]});
        let expected_call = json!({"type":"function_call","call_id":"call-1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"});
        assert_eq!(serialize_one(&client, &assistant), vec![reasoning.clone(), expected_msg, expected_call.clone()]);

        // 2. Final-answer phase without reasoning replays phase on same origin and drops it on another origin.
        let final_only = complete(&json!({"status":"completed","output":[{"id":"msg_2","type":"message","role":"assistant",
            "status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"All set"}]}]})).unwrap();
        assert!(final_only.reasoning_details.is_some());
        let final_msg = to_msg(final_only, Some(client.origin()));
        assert_eq!(
            serialize_one(&client, &final_msg),
            vec![json!({"type":"message","role":"assistant","status":"completed","phase":"final_answer",
                "content":[{"type":"output_text","text":"All set"}]})]
        );
        let mut other = ChatClient::new("https://api.openai.com/v1".into(), None, "other".into(), None, 64);
        other.wire_api = crate::providers::WireApi::Responses;
        assert_eq!(serialize_one(&other, &final_msg), vec![json!({"role":"assistant","content":"All set"})]);

        // 3. Interleaved output order (message -> reasoning -> function_call -> reasoning -> final_answer) stays intact.
        let r2 = json!({"type":"reasoning","id":"rs_2","summary":[],"encrypted_content":"enc-2"});
        let m1 = json!({"id":"msg_a","type":"message","role":"assistant","status":"completed","phase":"commentary",
            "content":[{"type":"output_text","text":"step 1"}]});
        let m2 = json!({"id":"msg_b","type":"message","role":"assistant","status":"completed","phase":"final_answer",
            "content":[{"type":"output_text","text":"step 2"}]});
        let interleaved = complete(&json!({"status":"completed","output":[m1, reasoning, call, r2, m2]})).unwrap();
        let interleaved_msg = to_msg(interleaved, Some(client.origin()));
        let replayed = serialize_one(&client, &interleaved_msg);
        assert_eq!(replayed.len(), 5);
        assert_eq!(replayed[0]["phase"], "commentary");
        assert!(replayed[0].get("id").is_none());
        assert_eq!(replayed[1], reasoning);
        assert_eq!(replayed[2], expected_call);
        assert_eq!(replayed[3], r2);
        assert_eq!(replayed[4]["phase"], "final_answer");
        assert!(replayed[4].get("id").is_none());

        // 4. Fallback when content or tool arguments were mutated after completion: keeps reasoning only + reconstructed items.
        let mut edited_text = assistant.clone();
        edited_text.content = Some("stripped content".into());
        assert_eq!(
            serialize_one(&client, &edited_text),
            vec![reasoning.clone(), json!({"role":"assistant","content":"stripped content"}), expected_call.clone()]
        );
        let mut edited_args = assistant;
        edited_args.tool_calls.as_mut().unwrap()[0].function.arguments = "{}".into();
        assert_eq!(
            serialize_one(&client, &edited_args),
            vec![reasoning.clone(), json!({"role":"assistant","content":"Checking files"}),
                json!({"type":"function_call","call_id":"call-1","name":"read_file","arguments":"{}"})]
        );

        // 5. Legacy reasoning-only array stays byte-identical.
        let mut legacy = ChatMessage::assistant(
            Some("legacy answer".into()),
            Some(vec![ToolCall { id: "call-1".into(), kind: "function".into(),
                function: ToolCallFunction { name: "read_file".into(), arguments: "{\"path\":\"a.rs\"}".into() }, extra_content: None }]),
        );
        legacy.reasoning_details = Some(RawValue::from_string(json!([reasoning]).to_string()).unwrap());
        legacy.reasoning_origin = Some(client.origin());
        assert_eq!(
            serialize_one(&client, &legacy),
            vec![reasoning, json!({"role":"assistant","content":"legacy answer"}), expected_call]
        );

        // 6. Plain message without reasoning, phase, or interleaving stores no reasoning_details.
        let plain = complete(&json!({"status":"completed","output":[{"type":"message","role":"assistant",
            "status":"completed","content":[{"type":"output_text","text":"plain"}]}]})).unwrap();
        assert!(plain.reasoning_details.is_none());
    }

    #[tokio::test]
    async fn mid_stream_cut_after_reasoning_or_tool_item_caps_retries_at_cut_retries() {
        let reasoning_cut = format!("data: {}\n\n", json!({"type":"response.reasoning_summary_text.delta","delta":"thinking..."}));
        let (client, requests, job) = endpoint(vec![(200, reasoning_cut); 5]).await;
        let mut retries = Vec::new();
        let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
            if let StreamDelta::Retry { attempt, max_attempts, .. } = delta { retries.push((attempt, max_attempts)); }
        }).await.unwrap();
        job.abort();
        assert_eq!(result.finish_reason, TRUNCATED);
        assert_eq!(requests.lock().unwrap().len(), 1 + CUT_RETRIES as usize);
        assert_eq!(retries, vec![(2, 3), (3, 3)]);

        let call_then_limit = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":0,
                "item":{"type":"function_call","status":"completed","call_id":"call-1","name":"read_file","arguments":"{}"}}),
            json!({"type":"error","code":"rate_limit_exceeded","message":"busy"})
        );
        let (client, requests, job) = endpoint(vec![(200, call_then_limit); 5]).await;
        let mut retries = Vec::new();
        let err = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
            if let StreamDelta::Retry { attempt, max_attempts, .. } = delta { retries.push((attempt, max_attempts)); }
        }).await.err().unwrap();
        job.abort();
        assert!(err.contains("rate_limit_exceeded"), "{err}");
        assert_eq!(requests.lock().unwrap().len(), 1 + CUT_RETRIES as usize);
        assert_eq!(retries, vec![(2, 3), (3, 3)]);
    }

    #[tokio::test]
    async fn capped_incomplete_reply_preserves_phase_and_order_without_unfinished_calls() {
        let r1 = json!({"type":"reasoning","id":"rs_1","status":"completed","summary":[],"encrypted_content":"enc-1"});
        let r2 = json!({"type":"reasoning","id":"rs_2","status":"completed","summary":[],"encrypted_content":"enc-2"});
        let r_open = json!({"type":"reasoning","id":"rs_3","status":"in_progress","summary":[],"encrypted_content":"enc-open"});
        let commentary = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed","phase":"commentary",
            "content":[{"type":"output_text","text":"Checking step 1."}]});
        let partial_msg = json!({"id":"msg_2","type":"message","role":"assistant","status":"incomplete","phase":"commentary",
            "content":[{"type":"output_text","text":" Still checking"}]});
        let unfinished_call = json!({"id":"fc_1","type":"function_call","status":"incomplete",
            "call_id":"call-1","name":"write_file","arguments":"{\"path\":\"a"});
        let incomplete = format!(
            "data: {}\n\n",
            json!({"type":"response.incomplete","response":{"status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},
                "output":[commentary, r1, partial_msg, r2, r_open, unfinished_call],
                "usage":{"input_tokens":12,"output_tokens":4096}}})
        );
        let (client, _, job) = endpoint(vec![(200, incomplete)]).await;
        let response = reqwest::Client::new().post(client.endpoint()).body("{}").send().await.unwrap();
        let (done, unfinished) = read(response, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
        job.await.unwrap();
        assert!(unfinished.is_none());
        assert_eq!((done.finish_reason.as_str(), done.content.as_str(), done.tool_calls.len()), ("length", "Checking step 1. Still checking", 0));

        let mut assistant = ChatMessage::assistant(Some(done.content), None);
        assistant.reasoning_details = done.reasoning_details;
        assistant.reasoning_origin = Some(client.origin());
        let body: Value = serde_json::from_slice(&serialize(&client, &[assistant], client.reply_reserve, "[]").unwrap()).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4, "{input:?}");
        assert_eq!(input[0], json!({"type":"message","role":"assistant","status":"completed","phase":"commentary",
            "content":[{"type":"output_text","text":"Checking step 1."}]}));
        assert_eq!(input[1], r1);
        assert_eq!(input[2], json!({"type":"message","role":"assistant","phase":"commentary",
            "content":[{"type":"output_text","text":" Still checking"}]}));
        assert_eq!(input[3], r2);
        assert!(!body.to_string().contains("enc-open") && !body.to_string().contains("function_call"));

        // Phase-only incomplete message (no reasoning) also keeps phase when text came from output items.
        let phase_only = cut(
            json!([{"id":"msg_3","type":"message","role":"assistant","status":"incomplete","phase":"commentary",
                "content":[{"type":"output_text","text":"partial note"}]}, unfinished_call]),
            "partial note".into(),
            &json!({"input_tokens":10,"output_tokens":100}),
        );
        let mut msg = ChatMessage::assistant(Some(phase_only.content), None);
        msg.reasoning_details = phase_only.reasoning_details;
        msg.reasoning_origin = Some(client.origin());
        let body: Value = serde_json::from_slice(&serialize(&client, &[msg], client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(body["input"], json!([{"type":"message","role":"assistant","phase":"commentary",
            "content":[{"type":"output_text","text":"partial note"}]}]));

        // When streamed deltas exceed the incomplete output item, fall back to completed reasoning + streamed text.
        let longer = cut(
            json!([r1, {"id":"msg_4","type":"message","role":"assistant","status":"incomplete","phase":"commentary",
                "content":[{"type":"output_text","text":"partial"}]}]),
            "partial streamed text".into(),
            &json!({"input_tokens":10,"output_tokens":100}),
        );
        let mut msg = ChatMessage::assistant(Some(longer.content), None);
        msg.reasoning_details = longer.reasoning_details;
        msg.reasoning_origin = Some(client.origin());
        let body: Value = serde_json::from_slice(&serialize(&client, &[msg], client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(body["input"], json!([r1, {"role":"assistant","content":"partial streamed text"}]));

        let good_1 = json!({"type":"function_call","status":"completed","call_id":"call-ok-1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"});
        let good_2 = json!({"type":"function_call","call_id":"call-ok-2","name":"list_dir","arguments":"{\"path\":\".\"}"});
        let bad_json = json!({"type":"function_call","call_id":"call-bad-json","name":"write_file","arguments":"{\"path\":\"b"});
        let bad_status = json!({"type":"function_call","status":"incomplete","call_id":"call-inc","name":"write_file","arguments":"{\"path\":\"c.rs\",\"content\":\"x\"}"});
        let mixed = cut(
            json!([r1, good_1, good_2, bad_json, bad_status]),
            String::new(),
            &json!({"input_tokens":10,"output_tokens":4096}),
        );
        assert_eq!(mixed.finish_reason, "length");
        assert!(mixed.calls_complete);
        assert_eq!(mixed.tool_calls.len(), 2);
        assert_eq!((mixed.tool_calls[0].id.as_str(), mixed.tool_calls[1].id.as_str()), ("call-ok-1", "call-ok-2"));
        let mut msg = ChatMessage::assistant(None, Some(mixed.tool_calls));
        msg.reasoning_details = mixed.reasoning_details;
        msg.reasoning_origin = Some(client.origin());
        let body: Value = serde_json::from_slice(&serialize(&client, &[msg], client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(
            body["input"],
            json!([
                r1,
                {"type":"function_call","call_id":"call-ok-1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"},
                {"type":"function_call","call_id":"call-ok-2","name":"list_dir","arguments":"{\"path\":\".\"}"}
            ])
        );
    }

    #[test]
    fn low_effort_notes_preserves_serialized_prefix_bytes_on_gpt6() {
        use crate::config::ReasoningEffort::High;
        let mut client = ChatClient::new("https://api.openai.com/v1".into(), None, "gpt-6.1-sol".into(), None, 64);
        client.wire_api = crate::providers::WireApi::Responses;
        client.reasoning_effort = Some(High);
        let history = vec![
            ChatMessage::system("rules"),
            ChatMessage { effort: Some(client.effort_stamp()), ..ChatMessage::user("task 1") },
            ChatMessage::assistant(Some("working".into()), None),
        ];
        let before: Value = serde_json::from_slice(&serialize(&client, &history, client.reply_reserve, "[]").unwrap()).unwrap();
        let (low_client, low_msgs) = client.low_effort_notes(&history).expect("gpt-6 Responses downgrades notes");
        let after: Value = serde_json::from_slice(&serialize(&low_client, &low_msgs, low_client.reply_reserve, "[]").unwrap()).unwrap();
        assert_eq!(after["reasoning"], before["reasoning"], "top-level effort stays High for cache hit");
        let (b_in, a_in) = (before["input"].as_array().unwrap(), after["input"].as_array().unwrap());
        assert_eq!(&a_in[..b_in.len()], &b_in[..], "every prefix item before configuration_update is byte-identical");
        assert_eq!(a_in[b_in.len()], json!({"type":"configuration_update","reasoning":{"effort":"low"}}));
    }

    #[test]
    fn text_verbosity_low_is_sent_only_for_gpt5_and_gpt6_models() {
        let serialize_model = |model: &str| -> Value {
            let mut client = ChatClient::new("https://api.openai.com/v1".into(), None, model.into(), None, 64);
            client.wire_api = crate::providers::WireApi::Responses;
            let messages = [ChatMessage::system("rules"), ChatMessage::user("task")];
            serde_json::from_slice(&serialize(&client, &messages, client.reply_reserve, "[]").unwrap()).unwrap()
        };
        for model in ["gpt-6-luna", "openai/GPT-6-luna", "gpt-5.6", "openai/gpt-5-mini"] {
            let body = serialize_model(model);
            assert_eq!(body["text"], json!({"verbosity": "low"}), "{model} must send text.verbosity=low");
        }
        for model in ["grok-4", "x-ai/grok-4.7", "scripted", "gpt-4o"] {
            let body = serialize_model(model);
            assert!(body.get("text").is_none(), "{model} must omit text.verbosity: {body}");
        }
    }

    #[tokio::test]
    async fn streamed_nested_and_uncoded_rate_limits_retry_and_plan_or_quota_limits_stop() {
        let sse = |event: Value| format!("data: {event}\n\n");
        let retry_cases = [
            (
                sse(json!({"type":"error","error":{"type":"rate_limit_error","code":"rate_limit_exceeded",
                    "message":"Rate limit reached for gpt-6-luna. Please try again in 263ms."}})),
                "rate_limit_exceeded",
            ),
            (
                sse(json!({"type":"response.failed","response":{"error":{"code":null,
                    "message":"Rate limit reached for gpt-6-luna. Please try again in 263ms."}}})),
                "Rate limit reached",
            ),
            (
                sse(json!({"type":"error","error":{"code":null,"message":"Too Many Requests"}})),
                "Too Many Requests",
            ),
        ];
        for (first, expected_reason) in retry_cases {
            let (client, requests, job) = endpoint(vec![(200, first), (200, completed("recovered"))]).await;
            let (mut retries, mut reasons, mut visible) = (Vec::new(), Vec::new(), String::new());
            let result = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
                if let StreamDelta::Retry { attempt, max_attempts, ref reason } = delta {
                    retries.push((attempt, max_attempts));
                    reasons.push(reason.clone());
                }
                if let StreamDelta::Content(text) = delta { visible.push_str(&text); }
            }).await.unwrap();
            job.await.unwrap();
            assert_eq!((result.content.as_str(), visible.as_str()), ("recovered", "recovered"));
            assert_eq!(requests.lock().unwrap().len(), 2);
            assert_eq!(retries, vec![(2, RATE_LIMIT_ATTEMPTS)]);
            assert!(reasons[0].contains(expected_reason), "{}", reasons[0]);
        }

        let stop_cases = [
            (
                sse(json!({"type":"error","error":{"code":"subscription_sharing_usage_limit_exceeded",
                    "message":"Rate limit reached for plan"}})),
                "https://chatgpt.com/settings/usage",
            ),
            (
                sse(json!({"type":"error","error":{"type":"insufficient_quota","code":"insufficient_quota",
                    "message":"Rate limit reached: exceeded quota"}})),
                "insufficient_quota",
            ),
            (
                sse(json!({"type":"response.failed","response":{"error":{"code":null,
                    "message":"Rate limit reached: insufficient_quota"}}})),
                "insufficient_quota",
            ),
        ];
        for (first, expected_err) in stop_cases {
            let (client, requests, job) = endpoint(vec![(200, first), (200, completed("unexpected"))]).await;
            let mut retries = Vec::new();
            let err = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |delta| {
                if let StreamDelta::Retry { attempt, max_attempts, .. } = delta { retries.push((attempt, max_attempts)); }
            }).await.err().unwrap();
            job.abort();
            assert!(err.contains(expected_err), "{err}");
            assert_eq!(requests.lock().unwrap().len(), 1);
            assert!(retries.is_empty());
        }
    }
}
