use super::*;
use ring::digest::{Context, SHA256};
#[cfg(test)]
pub(crate) fn serialize(client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str) -> Result<Vec<u8>, String> {
    Ok(serialize_with_prefix(client, messages, limit, tools)?.0)
}
pub(super) fn serialize_with_prefix(
    client: &ChatClient,
    messages: &[ChatMessage],
    limit: usize,
    tools: &str,
) -> Result<(Vec<u8>, ring::digest::Digest), String> {
    let (origin, (effort, changes)) = (client.origin(), client.effort_plan(messages));
    let mut functions = Vec::new();
    for schema in serde_json::from_str::<Vec<Value>>(tools).map_err(|_| "invalid frozen tools")? {
        let f = &schema["function"];
        let name = f["name"].as_str().filter(|n| valid_name(n)).ok_or("invalid Messages tool name")?;
        if !f["parameters"].is_object() { return Err("invalid Messages tool schema".into()); }
        let mut tool = json!({"name": name, "input_schema": f["parameters"]});
        if let Some(desc) = f.get("description") { tool["description"] = desc.clone(); }
        functions.push(tool);
    }
    let system: Vec<Value> = messages
        .iter()
        .filter(|m| m.role == "system")
        .filter_map(|m| m.content.as_deref().filter(|t| !t.is_empty()))
        .map(|text| json!({"type":"text","text":text}))
        .collect();
    let mut prefix = Context::new(&SHA256);
    prefix.update(b"native-prefix-v1\n");
    hash_message(&mut prefix, &json!(system));
    hash_message(&mut prefix, &json!(functions));
    let mut input: Vec<Value> = Vec::new();
    for (i, message) in messages.iter().enumerate() {
        if message.role == "system" { continue; }
        let text = message.content.as_deref().unwrap_or_default();
        if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
            if let Some(last) = input.last() { hash_message(&mut prefix, last); }
            input.push(json!({"role":"system","content":[],"output_config":{"effort":level}}));
        }
        let role = if message.role == "tool" { "user" } else { &message.role };
        if !matches!(role, "user" | "assistant") { return Err("unsupported Messages role".into()); }
        let mut blocks = Vec::new();
        if role == "assistant" && message.reasoning_origin.as_deref() == Some(&origin) {
            if let Some(raw) = &message.reasoning_details {
                let stored: Value = serde_json::from_str(raw.get()).map_err(|_| "invalid stored Messages content")?;
                let mut at = prefix.clone();
                if let Some(last) = input.last() { hash_message(&mut at, last); }
                if stored["prefix"] == crate::text::hex(at.finish().as_ref()) {
                    if let Some(content) = stored["content"].as_array().filter(|c| visible_matches(c, message)) {
                        validate_blocks(content)?;
                        blocks = content.clone();
                    }
                }
            }
        }
        if blocks.is_empty() {
            if message.role == "tool" {
                let id = message.tool_call_id.as_deref().filter(|id| !id.is_empty()).ok_or("Messages tool result lacks call ID")?;
                let content = match message.images.as_deref().filter(|_| client.images) {
                    Some(imgs) => image_content_parts(text, "text", imgs, |img| {
                        json!({"type":"image","source":{"type":"base64","media_type":img.mime,"data":img.data}})
                    }),
                    None => json!(text),
                };
                blocks.push(json!({"type":"tool_result","tool_use_id":id,"content":content}));
            } else {
                if !text.is_empty() && !(role == "assistant" && text.trim().is_empty()) {
                    blocks.push(json!({"type":"text","text":text}));
                }
                for call in message.tool_calls.iter().flatten() {
                    let arguments = match serde_json::from_str::<Value>(&call.function.arguments) {
                        Ok(v) if v.is_object() => v,
                        Ok(v) => json!({"_raw": v}),
                        Err(_) => json!({}),
                    };
                    blocks.push(json!({"type":"tool_use","id":call.id,"name":call.function.name,"input":arguments}));
                }
            }
        }
        if !blocks.is_empty() {
            if role == "user" && input.last().is_some_and(|m| m["role"] == role) {
                input.last_mut().unwrap()["content"].as_array_mut().unwrap().extend(blocks);
            } else {
                if let Some(last) = input.last() { hash_message(&mut prefix, last); }
                input.push(json!({"role":role,"content":blocks}));
            }
        }
    }
    if let Some(last) = input.last() { hash_message(&mut prefix, last); }
    let request_prefix = prefix.finish();
    let mark = json!({"type":"ephemeral"});
    if let Some(block) = input.iter_mut().rev().filter(|m| m["role"] == "user").find_map(|m| {
        m["content"].as_array_mut()?.iter_mut().rev().find(|b| {
            b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.starts_with(crate::compaction::MILESTONE_PREFIX))
        })
    }) {
        block["cache_control"] = mark.clone();
    }
    if let Some(block) = input.last_mut().and_then(|m| m["content"].as_array_mut()?.last_mut())
        .filter(|b| matches!(b["type"].as_str(), Some("text" | "tool_use" | "tool_result")))
    {
        block["cache_control"] = mark.clone();
    }
    let mut body = json!({"model":client.model,"max_tokens":limit,"stream":true,"messages":input});
    if !system.is_empty() { body["system"] = json!(system); body["system"][system.len() - 1]["cache_control"] = mark; }
    if !functions.is_empty() { body["tools"] = json!(functions); body["tool_choice"] = json!({"type": "auto"}); }
    if let Some(t) = client.temperature { body["temperature"] = json!(t); }
    if let Some(e) = effort { body["output_config"] = json!({"effort":e}); }
    Ok((serde_json::to_vec(&body).map_err(|_| "cannot serialize Messages request")?, request_prefix))
}
struct HashWriter<'a>(&'a mut Context);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.0.update(buf); Ok(buf.len()) }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}
fn hash_message(hash: &mut Context, value: &Value) {
    let _ = serde_json::to_writer(HashWriter(hash), value);
    hash.update(b"\n");
}
pub(super) fn stamp_prefix(reply: &mut CompletionResult, prefix: &ring::digest::Digest) -> Result<(), String> {
    let Some(content) = reply.reasoning_details.take() else { return Ok(()) };
    let wrapped = format!("{{\"prefix\":\"{}\",\"content\":{}}}", crate::text::hex(prefix.as_ref()), content.get());
    reply.reasoning_details = Some(RawValue::from_string(wrapped).map_err(|_| "cannot preserve Messages content")?);
    Ok(())
}
fn visible_matches(blocks: &[Value], message: &ChatMessage) -> bool {
    let text: String = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
    let calls: Vec<_> = blocks.iter().filter(|b| b["type"] == "tool_use").collect();
    let expected = message.tool_calls.as_deref().unwrap_or(&[]);
    text == message.content.as_deref().unwrap_or("")
        && calls.len() == expected.len()
        && calls.iter().zip(expected).all(|(b, c)| {
            b["id"] == c.id
                && b["name"] == c.function.name
                && serde_json::from_str::<Value>(&c.function.arguments).is_ok_and(|a| a == b["input"])
        })
}
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn validate_blocks(blocks: &[Value]) -> Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    for b in blocks {
        let valid = match b["type"].as_str() {
            Some("text") => b["text"].is_string(),
            Some("thinking") => b["thinking"].is_string() && b.get("signature").is_none_or(|s| s.as_str().is_some_and(|s| !s.is_empty())),
            Some("redacted_thinking") => b["data"].as_str().is_some_and(|s| !s.is_empty()),
            Some("tool_use") => {
                b["id"].as_str().is_some_and(|id| !id.is_empty() && ids.insert(id))
                    && b["name"].as_str().is_some_and(valid_name)
                    && b["input"].is_object()
            }
            _ => false,
        };
        if !valid { return Err("invalid or unsupported Messages content block".into()); }
    }
    if ids.len() > MAX_TOOL_CALLS { return Err("Messages exceeded the tool-call limit".into()); }
    Ok(())
}
fn complete(blocks: Vec<Value>, reason: &str, usage: Value) -> Result<CompletionResult, String> {
    validate_blocks(&blocks)?;
    let mut reply = cancelled_response();
    reply.finish_reason = match reason {
        "end_turn" | "stop_sequence" => "stop",
        "refusal" => "refusal",
        "tool_use" => "tool_calls",
        "max_tokens" | "model_context_window_exceeded" => "length",
        _ => return Err("Messages returned an unsupported stop reason".into()),
    }.into();
    for b in &blocks {
        match b["type"].as_str() {
            Some("text") => reply.content.push_str(b["text"].as_str().unwrap()),
            Some("tool_use") => reply.tool_calls.push(make_tool_call(
                b["id"].as_str().unwrap().into(),
                b["name"].as_str().unwrap().into(),
                b["input"].to_string(),
                None,
            )),
            _ => {}
        }
    }
    if reason == "tool_use" && reply.tool_calls.is_empty() {
        return Err("Messages stopped for tool use without a call".into());
    }
    let is_cut = matches!(reason, "max_tokens" | "model_context_window_exceeded");
    if reason != "tool_use" && !is_cut && !reply.tool_calls.is_empty() {
        return Err("Messages returned tool calls without a tool-use stop".into());
    }
    reply.calls_complete = is_cut && !reply.tool_calls.is_empty();
    if blocks.iter().any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))) {
        reply.reasoning_details = Some(serde_json::value::to_raw_value(&blocks).map_err(|_| "invalid Messages reasoning")?);
    }
    reply.usage = parse_usage(&usage);
    Ok(reply)
}
struct Block { value: Value, arguments: String, closed: bool }
struct StreamState {
    started: bool,
    blocks: Vec<Block>,
    reason: Option<String>,
    usage: Value,
    dropped_cut_tool_use: bool,
    dropped_cut_thinking: bool,
}
impl StreamState {
    fn apply(
        &mut self, event: &Value, reply: &mut CompletionResult, on_delta: &mut impl FnMut(StreamDelta), partial: &mut bool,
    ) -> Result<(), String> {
        match event["type"].as_str() {
            Some("message_start") => {
                if self.started || event["message"]["role"] != "assistant" || event["message"]["content"].as_array().is_none_or(|a| !a.is_empty()) {
                    return Err("invalid Messages message_start".into());
                }
                self.started = true;
                self.usage = event["message"]["usage"].clone();
            }
            Some("content_block_start") => {
                let bt = event["content_block"]["type"].as_str();
                if !self.started || self.reason.is_some() || event["index"].as_u64() != Some(self.blocks.len() as u64)
                    || (self.blocks.iter().any(|b| !b.closed) && matches!(bt, Some("text" | "thinking")))
                    || self.blocks.len() >= MAX_TOOL_CALLS * 4
                {
                    return Err("invalid Messages block index or order".into());
                }
                let block = event["content_block"].clone();
                match bt {
                    Some("text") => {
                        let t = block["text"].as_str().ok_or("invalid Messages text")?;
                        reply.content.push_str(t);
                        if !t.is_empty() { on_delta(StreamDelta::Content(t.into())); }
                    }
                    Some("thinking") => *partial |= !block["thinking"].as_str().ok_or("invalid Messages thinking")?.is_empty(),
                    Some("redacted_thinking" | "tool_use") => *partial = true,
                    _ => return Err("unsupported Messages content block".into()),
                }
                self.blocks.push(Block { value: block, arguments: String::new(), closed: false });
            }
            Some("content_block_delta" | "content_block_stop") if matches!(self.reason.as_deref(), Some("max_tokens" | "model_context_window_exceeded")) => {}
            Some("content_block_delta" | "content_block_stop") => {
                let idx = event["index"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("invalid Messages block index")?;
                let block = self.blocks.get_mut(idx).filter(|b| !b.closed).ok_or("Messages delta for absent or closed block")?;
                if event["type"] == "content_block_stop" {
                    if block.value["type"] == "tool_use" && !block.arguments.is_empty() {
                        block.value["input"] = serde_json::from_str(&block.arguments).map_err(|_| "invalid Messages tool JSON")?;
                    }
                    validate_blocks(std::slice::from_ref(&block.value))?;
                    block.closed = true;
                } else {
                    let delta = &event["delta"];
                    let (key, src) = match (block.value["type"].as_str(), delta["type"].as_str()) {
                        (Some("text"), Some("text_delta")) => ("text", "text"),
                        (Some("thinking"), Some("thinking_delta")) => ("thinking", "thinking"),
                        (Some("thinking"), Some("signature_delta")) => ("signature", "signature"),
                        (Some("tool_use"), Some("input_json_delta")) => ("input", "partial_json"),
                        _ => return Err("unsupported Messages block delta".into()),
                    };
                    let val = delta[src].as_str().ok_or("invalid Messages delta value")?;
                    if key == "input" {
                        block.arguments.push_str(val);
                    } else {
                        if block.value[key].is_null() { block.value[key] = json!(""); }
                        let Value::String(text) = &mut block.value[key] else { return Err("invalid Messages block field".into()); };
                        text.push_str(val);
                        if key == "text" { reply.content.push_str(val); on_delta(StreamDelta::Content(val.into())); }
                        if key == "thinking" { *partial |= !val.is_empty(); on_delta(StreamDelta::Reasoning(val.into())); }
                    }
                }
            }
            Some("message_delta") => {
                let stop = event["delta"]["stop_reason"].as_str();
                if self.started && matches!(stop, Some("max_tokens" | "model_context_window_exceeded")) {
                    self.blocks.retain_mut(|b| {
                        b.closed |= b.value["type"] == "text";
                        if !b.closed {
                            self.dropped_cut_tool_use |= b.value["type"] == "tool_use";
                            self.dropped_cut_thinking |= matches!(b.value["type"].as_str(), Some("thinking" | "redacted_thinking"));
                        }
                        b.closed
                    });
                }
                if !self.started || self.blocks.iter().any(|b| !b.closed) { return Err("Messages ended with an open block".into()); }
                if let Some(s) = stop { self.reason = Some(s.to_owned()); }
                if let Some(counts) = event["usage"].as_object() {
                    if !self.usage.is_object() { self.usage = json!({}); }
                    self.usage.as_object_mut().unwrap().extend(counts.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }
}
pub(super) async fn read(
    resp: reqwest::Response, cancelled: &CancelToken, idle: Duration, on_delta: &mut impl FnMut(StreamDelta), partial: &mut bool,
) -> (CompletionResult, Option<Unfinished>) {
    let mut reply = CompletionResult { finish_reason: TRUNCATED.into(), ..Default::default() };
    let request_id = header_str(&resp, "request-id").map(str::to_owned);
    let failure = |error: &Value| {
        let mut f = server_failure(error, &error.to_string());
        f.retryable |= error["type"] == "api_error";
        append_request_id(&mut f.message, request_id.as_deref());
        Some(Unfinished::Failed(f))
    };
    if header_str(&resp, "content-type").is_some_and(|v| v.contains("application/json")) {
        let bytes = match read_body(resp, cancelled, idle).await {
            Ok(Some(b)) => b,
            Ok(None) => return (cancelled_response(), None),
            Err(e) => return (reply, fatal(e)),
        };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return (reply, fatal("invalid Messages JSON")); };
        if let Some(error) = v.get("error") { return (reply, failure(error)); }
        if v["type"] != "message" || v["role"] != "assistant" {
            return (reply, fatal("invalid Messages response envelope"));
        }
        let res = v["content"].as_array().ok_or_else(|| "Messages response lacks content".into())
            .and_then(|bs| complete(bs.clone(), v["stop_reason"].as_str().unwrap_or(""), v["usage"].clone()));
        return match res {
            Ok(done) => {
                if !done.content.is_empty() { on_delta(StreamDelta::Content(done.content.clone())); }
                if cancelled.is_cancelled() {
                    reply.content = done.content;
                    reply.finish_reason = "cancelled".into();
                    (reply, None)
                } else { (done, None) }
            }
            Err(e) => (reply, fatal(e)),
        };
    }
    let (mut stream, mut events, mut received) = (resp.bytes_stream(), SseEvents::default(), 0usize);
    let mut st = StreamState { started: false, blocks: Vec::new(), reason: None, usage: json!({}), dropped_cut_tool_use: false, dropped_cut_thinking: false };
    loop {
        match feed_sse(&mut stream, &mut events, cancelled, idle, &mut received, "Messages stream ended before message_stop").await {
            SseFeed::Fed => {}
            SseFeed::Cancelled => { reply.finish_reason = "cancelled".into(); return (reply, None); }
            SseFeed::OverLimit => return (reply, None),
            SseFeed::Ended(u) => {
                reply.usage = parse_usage(&st.usage).filter(|_| st.started);
                return (reply, Some(u));
            }
        }
        while let Some(data) = events.next_event() {
            let Ok(event) = serde_json::from_slice::<Value>(data) else { return (reply, fatal("invalid Messages event")); };
            let applied = st.apply(&event, &mut reply, on_delta, partial);
            if cancelled.is_cancelled() { reply.finish_reason = "cancelled".into(); return (reply, None); }
            if let Err(e) = applied { return (reply, fatal(e)); }
            if event["type"] == "error" { return (reply, failure(&event["error"])); }
            if event["type"] == "message_stop" {
                if !st.started || st.blocks.iter().any(|b| !b.closed) {
                    return (reply, fatal("Messages stopped before blocks completed"));
                }
                drain(stream);
                return match complete(st.blocks.into_iter().map(|b| b.value).collect(), st.reason.as_deref().unwrap_or(""), st.usage) {
                    Ok(mut done) => {
                        (done.dropped_cut_tool_use, done.dropped_cut_thinking) = (st.dropped_cut_tool_use, st.dropped_cut_thinking);
                        (done, None)
                    }
                    Err(e) => (reply, fatal(e)),
                };
            }
        }
    }
}
