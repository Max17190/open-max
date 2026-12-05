use super::*;
use ring::digest::{Context, SHA256};
use std::borrow::Cow;

#[derive(Default)]
pub(super) struct PrefixCache {
    key: (String, bool, String, Vec<Value>),
    changes: Vec<(usize, ReasoningEffort)>,
    msgs: Vec<ChatMessage>,
    state: Option<(Context, Vec<Value>, Vec<Vec<u8>>)>,
}
type ParsedTools = (Vec<u8>, Option<Vec<u8>>);
fn parse_tools(tools: &str) -> Result<Arc<ParsedTools>, String> {
    static CACHE: ToolCache<ParsedTools> = std::sync::OnceLock::new();
    cached_tools(&CACHE, tools, |raw| {
        let mut fns = Vec::new();
        for s in serde_json::from_str::<Vec<Value>>(raw).map_err(|_| "invalid frozen tools")? {
            let f = &s["function"];
            let name = f["name"].as_str().filter(|n| valid_name(n)).ok_or("invalid Messages tool name")?;
            if !f["parameters"].is_object() { return Err("invalid Messages tool schema".into()); }
            let mut t = json!({"name": name, "input_schema": f["parameters"]});
            if let Some(d) = f.get("description") { t["description"] = d.clone(); }
            fns.push(t);
        }
        let mut bytes = serde_json::to_vec(&fns).map_err(|_| "invalid Messages tool schema")?;
        let raw_fns = (!fns.is_empty()).then(|| bytes.clone());
        bytes.push(b'\n');
        Ok((bytes, raw_fns))
    })
}
#[cfg(test)]
pub(crate) fn serialize(client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str) -> Result<Vec<u8>, String> {
    Ok(serialize_with_prefix(client, messages, limit, tools)?.0)
}
pub(super) fn serialize_with_prefix(
    client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str,
) -> Result<(Vec<u8>, ring::digest::Digest, bool), String> {
    let (origin, (effort, changes)) = (client.origin_arc(), client.effort_plan(messages));
    let parsed_tools = parse_tools(tools)?;
    let (fn_bytes, fn_raw) = (&parsed_tools.0, parsed_tools.1.as_deref());
    let mut system: Vec<Value> = messages.iter().filter(|m| m.role == "system")
        .filter_map(|m| m.content.as_deref().filter(|t| !t.is_empty())).map(|text| json!({"type":"text","text":text})).collect();
    let mut cache = client.anthropic_prefix.lock().unwrap_or_else(|e| e.into_inner());
    let n = cache.msgs.len();
    let ch_ok = changes.iter().take_while(|(at, _)| *at < n).eq(&cache.changes);
    let key_hit = cache.key.0 == origin.as_ref()
        && cache.key.1 == client.images
        && cache.key.2 == tools
        && cache.key.3 == system;
    let start = if cache.state.is_some() && key_hit && ch_ok && prefix_hit(&cache.msgs, messages, client.images, false) {
        n
    } else {
        let mut p = Context::new(&SHA256);
        p.update(b"native-prefix-v1\n");
        let _ = serde_json::to_writer(HashWriter(&mut p), &system);
        p.update(b"\n");
        p.update(fn_bytes);
        let key = (origin.to_string(), client.images, tools.to_owned(), system.clone());
        (cache.key, cache.msgs, cache.state) = (key, Vec::new(), Some((p, Vec::new(), Vec::new())));
        0
    };
    let PrefixCache { state, msgs, changes: c_changes, .. } = &mut *cache;
    let (prefix, input, wire_items) = state.as_mut().unwrap();
    let appended: Result<(), String> = (|| {
        for (i, m) in messages.iter().enumerate().skip(start) {
            if m.role == "system" { continue; }
            let text = m.content.as_deref().unwrap_or_default();
            if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
                freeze_last(prefix, input, wire_items)?;
                input.push(json!({"role":"system","content":[],"output_config":{"effort":level}}));
            }
            let role = if m.role == "tool" { "user" } else { &m.role };
            if !matches!(role, "user" | "assistant") { return Err("unsupported Messages role".into()); }
            let mut blocks = Vec::new();
            if let Some(raw) = m.reasoning_details.as_deref().filter(|_| role == "assistant" && m.reasoning_origin.as_deref() == Some(origin.as_ref())) {
                let stored: Value = serde_json::from_str(raw.get()).map_err(|_| "invalid stored Messages content")?;
                let mut at = prefix.clone();
                if let Some(last) = input.last() { hash_message(&mut at, last); }
                if let Some(c) = stored["content"].as_array().filter(|c| {
                    stored["prefix"] == crate::text::hex(at.finish().as_ref()) && {
                        let t: String = c.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
                        let cs: Vec<_> = c.iter().filter(|b| b["type"] == "tool_use").collect();
                        let exp = m.tool_calls.as_deref().unwrap_or(&[]);
                        t == text && cs.len() == exp.len() && cs.iter().zip(exp).all(|(b, c)| {
                            b["id"] == c.id && b["name"] == c.function.name && serde_json::from_str::<Value>(&c.function.arguments).is_ok_and(|a| a == b["input"])
                        })
                    }
                }) {
                    validate_blocks(c)?;
                    blocks = c.clone();
                }
            }
            if blocks.is_empty() {
                if m.role == "tool" {
                    let id = m.tool_call_id.as_deref().filter(|s| !s.is_empty()).ok_or("Messages tool result lacks call ID")?;
                    let content = match m.images.as_deref().filter(|_| client.images) {
                        Some(imgs) => image_content_parts(text, "text", imgs, |img| json!({"type":"image","source":{"type":"base64","media_type":img.mime,"data":img.data}})),
                        None => json!(text),
                    };
                    blocks.push(json!({"type":"tool_result","tool_use_id":id,"content":content}));
                } else {
                    if !text.is_empty() && !(role == "assistant" && text.trim().is_empty()) { blocks.push(json!({"type":"text","text":text})); }
                    for call in m.tool_calls.iter().flatten() {
                        let args = match serde_json::from_str::<Value>(&call.function.arguments) {
                            Ok(v) if v.is_object() => v,
                            Ok(v) => json!({"_raw": v}),
                            Err(_) => json!({}),
                        };
                        blocks.push(json!({"type":"tool_use","id":call.id,"name":call.function.name,"input":args}));
                    }
                }
            }
            if !blocks.is_empty() {
                if role == "user" && input.last().is_some_and(|x| x["role"] == role) {
                    input.last_mut().unwrap()["content"].as_array_mut().unwrap().extend(blocks);
                } else {
                    freeze_last(prefix, input, wire_items)?;
                    input.push(json!({"role":role,"content":blocks}));
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = appended { *state = None; return Err(e); }
    let mut final_p = prefix.clone();
    if let Some(last) = input.last() { hash_message(&mut final_p, last); }
    let digest = final_p.finish();
    let ms = input.iter().enumerate().rev().filter(|(_, m)| m["role"] == "user").find_map(|(mi, m)| {
        m["content"].as_array()?.iter().enumerate().rev()
            .find(|(_, b)| b["type"] == "text" && b["text"].as_str().is_some_and(|t| t.starts_with(crate::compaction::MILESTONE_PREFIX)))
            .map(|(bi, _)| (mi, bi))
    });
    let tail = input.last().and_then(|m| {
        let bi = m["content"].as_array()?.len().checked_sub(1)?;
        matches!(m["content"][bi]["type"].as_str(), Some("text" | "tool_use" | "tool_result")).then_some((input.len() - 1, bi))
    });
    let mark = |inp: &mut [Value], sys: &mut [Value], on: bool| {
        let set = |v: &mut Value| if let Some(o) = v.as_object_mut() { if on { o.insert("cache_control".into(), json!({"type":"ephemeral"})); } else { o.remove("cache_control"); } };
        for (mi, bi) in [ms, tail].into_iter().flatten() { set(&mut inp[mi]["content"][bi]); }
        if let Some(s) = sys.last_mut() { set(s); }
    };
    mark(input, &mut system, true);
    let mut body = json!({"max_tokens": limit, "model": client.model, "stream": true});
    if let Some(e) = effort { body["output_config"] = json!({"effort": e}); }
    if !system.is_empty() { body["system"] = json!(&system); }
    if let Some(t) = client.temperature { body["temperature"] = json!(t); }
    if fn_raw.is_some() { body["tool_choice"] = json!({"type": "auto"}); }
    let wire = serde_json::to_vec(&body).and_then(|mut buf| {
        let est_msgs: usize = wire_items.iter().map(|b| b.len() + 1).sum::<usize>() + 4_096;
        let extra = 14 + est_msgs + fn_raw.map_or(0, |t| 9 + t.len());
        buf.reserve(extra);
        buf.pop();
        buf.extend_from_slice(b",\"messages\":[");
        let (mi, ti) = (ms.map(|m| m.0), tail.map(|t| t.0));
        for (i, v) in input.iter().enumerate() {
            if i > 0 { buf.push(b','); }
            if let Some(b) = wire_items.get(i).filter(|_| Some(i) != mi && Some(i) != ti) { buf.extend_from_slice(b); }
            else { serde_json::to_writer(&mut buf, v)?; }
        }
        buf.push(b']');
        if let Some(t) = fn_raw { buf.extend_from_slice(b",\"tools\":"); buf.extend_from_slice(t); }
        buf.push(b'}');
        Ok(buf)
    });
    mark(input, &mut system, false);
    msgs.extend_from_slice(&messages[start..]);
    let has_changes = !changes.is_empty();
    *c_changes = changes;
    Ok((wire.map_err(|_| "cannot serialize Messages request")?, digest, has_changes))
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
fn freeze_last(prefix: &mut Context, input: &[Value], wire: &mut Vec<Vec<u8>>) -> Result<(), String> {
    let Some(last) = input.last() else { return Ok(()) };
    let b = serde_json::to_vec(last).map_err(|_| "cannot serialize Messages item")?;
    prefix.update(&b);
    prefix.update(b"\n");
    wire.push(b);
    Ok(())
}
pub(super) fn stamp_prefix(reply: &mut CompletionResult, prefix: &ring::digest::Digest) -> Result<(), String> {
    let Some(content) = reply.reasoning_details.take() else { return Ok(()) };
    let wrapped = format!("{{\"prefix\":\"{}\",\"content\":{}}}", crate::text::hex(prefix.as_ref()), content.get());
    reply.reasoning_details = Some(RawValue::from_string(wrapped).map_err(|_| "cannot preserve Messages content")?);
    Ok(())
}
fn is_cut(reason: Option<&str>) -> bool { matches!(reason, Some("max_tokens" | "model_context_window_exceeded")) }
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
                    && b["name"].as_str().is_some_and(valid_name) && b["input"].is_object()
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
                b["id"].as_str().unwrap().into(), b["name"].as_str().unwrap().into(), b["input"].to_string(), None,
            )),
            _ => {}
        }
    }
    if reason == "tool_use" && reply.tool_calls.is_empty() { return Err("Messages stopped for tool use without a call".into()); }
    let cut = is_cut(Some(reason));
    if reason != "tool_use" && !cut && !reply.tool_calls.is_empty() {
        return Err("Messages returned tool calls without a tool-use stop".into());
    }
    reply.calls_complete = cut && !reply.tool_calls.is_empty();
    if blocks.iter().any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))) {
        reply.reasoning_details = Some(serde_json::value::to_raw_value(&blocks).map_err(|_| "invalid Messages reasoning")?);
    }
    reply.usage = parse_usage(&usage);
    Ok(reply)
}
struct Block { value: Value, arguments: String, closed: bool }
#[derive(Default)]
struct StreamState {
    started: bool,
    blocks: Vec<Block>,
    reason: Option<String>,
    usage: Value,
    dropped_cut_tool_use: bool,
    dropped_cut_thinking: bool,
}
#[derive(Deserialize)]
struct AnthDelta<'a> {
    #[serde(rename = "type", borrow)] kind: Cow<'a, str>,
    index: usize,
    #[serde(borrow)] delta: AnthD<'a>,
}
#[derive(Deserialize)]
struct AnthD<'a> {
    #[serde(rename = "type", borrow)] kind: Cow<'a, str>,
    #[serde(default, borrow)] text: Option<Cow<'a, str>>,
    #[serde(default, borrow)] thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)] signature: Option<Cow<'a, str>>,
    #[serde(default, borrow)] partial_json: Option<Cow<'a, str>>,
}
impl StreamState {
    fn try_delta(&mut self, data: &[u8], finder: &memchr::memmem::Finder<'_>, r: &mut CompletionResult, on: &mut impl FnMut(StreamDelta), p: &mut bool) -> Result<bool, String> {
        let Some(ev) = finder.find(data).and_then(|_| serde_json::from_slice::<AnthDelta>(data).ok()) else { return Ok(false); };
        if ev.kind != "content_block_delta" { return Ok(false); }
        if is_cut(self.reason.as_deref()) { return Ok(true); }
        let b = self.blocks.get_mut(ev.index).filter(|b| !b.closed).ok_or("Messages delta for absent or closed block")?;
        let d = ev.delta;
        let (key, val) = match (b.value["type"].as_str(), d.kind.as_ref()) {
            (Some("text"), "text_delta") => ("text", d.text),
            (Some("thinking"), "thinking_delta") => ("thinking", d.thinking),
            (Some("thinking"), "signature_delta") => ("signature", d.signature),
            (Some("tool_use"), "input_json_delta") => ("input", d.partial_json),
            _ => return Err("unsupported Messages block delta".into()),
        };
        let v = val.ok_or("invalid Messages delta value")?;
        if key == "input" { b.arguments.push_str(&v); return Ok(true); }
        if b.value[key].is_null() { b.value[key] = json!(""); }
        let Value::String(s) = &mut b.value[key] else { return Err("invalid Messages block field".into()); };
        s.push_str(&v);
        if key == "text" { r.content.push_str(&v); on(StreamDelta::Content(v.into_owned())); }
        else if key == "thinking" { *p |= !v.is_empty(); on(StreamDelta::Reasoning(v.into_owned())); }
        Ok(true)
    }
    fn apply(
        &mut self, event: &Value, reply: &mut CompletionResult, on_delta: &mut impl FnMut(StreamDelta), partial: &mut bool,
    ) -> Result<(), String> {
        match event["type"].as_str() {
            Some("message_start") => {
                let m = &event["message"];
                if self.started || m["role"] != "assistant" || m["content"].as_array().is_none_or(|a| !a.is_empty()) {
                    return Err("invalid Messages message_start".into());
                }
                (self.started, self.usage) = (true, m["usage"].clone());
            }
            Some("content_block_start") => {
                let block = event["content_block"].clone();
                let bt = block["type"].as_str();
                if !self.started || self.reason.is_some() || event["index"].as_u64() != Some(self.blocks.len() as u64)
                    || (self.blocks.iter().any(|b| !b.closed) && matches!(bt, Some("text" | "thinking")))
                    || self.blocks.len() >= MAX_TOOL_CALLS * 4
                {
                    return Err("invalid Messages block index or order".into());
                }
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
            Some("content_block_delta" | "content_block_stop") if is_cut(self.reason.as_deref()) => {}
            Some("content_block_delta" | "content_block_stop") => {
                let idx = event["index"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("invalid Messages block index")?;
                let b = self.blocks.get_mut(idx).filter(|b| !b.closed).ok_or("Messages delta for absent or closed block")?;
                if event["type"] != "content_block_stop" { return Err("invalid Messages delta value".into()); }
                if b.value["type"] == "tool_use" && !b.arguments.is_empty() {
                    b.value["input"] = serde_json::from_str(&b.arguments).map_err(|_| "invalid Messages tool JSON")?;
                }
                validate_blocks(std::slice::from_ref(&b.value))?;
                b.closed = true;
            }
            Some("message_delta") => {
                let stop = event["delta"]["stop_reason"].as_str();
                if self.started && is_cut(stop) {
                    self.blocks.retain_mut(|b| {
                        let t = b.value["type"].as_str();
                        b.closed |= t == Some("text");
                        self.dropped_cut_tool_use |= !b.closed && t == Some("tool_use");
                        self.dropped_cut_thinking |= !b.closed && matches!(t, Some("thinking" | "redacted_thinking"));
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
        if v["type"] != "message" || v["role"] != "assistant" { return (reply, fatal("invalid Messages response envelope")); }
        let Some(bs) = v["content"].as_array() else { return (reply, fatal("Messages response lacks content")); };
        return match complete(bs.clone(), v["stop_reason"].as_str().unwrap_or(""), v["usage"].clone()) {
            Ok(done) => {
                if !done.content.is_empty() { on_delta(StreamDelta::Content(done.content.clone())); }
                if cancelled.is_cancelled() { (CompletionResult { content: done.content, finish_reason: "cancelled".into(), ..reply }, None) }
                else { (done, None) }
            }
            Err(e) => (reply, fatal(e)),
        };
    }
    let delta_finder = memchr::memmem::Finder::new(b"\"content_block_delta\"");
    let (mut stream, mut events, mut received, mut st) = (resp.bytes_stream(), SseEvents::default(), 0usize, StreamState::default());
    loop {
        match feed_sse(&mut stream, &mut events, cancelled, idle, &mut received, "Messages stream ended before message_stop").await {
            SseFeed::Fed => {}
            SseFeed::Cancelled => { reply.finish_reason = "cancelled".into(); return (reply, None); }
            SseFeed::OverLimit => return (reply, None),
            SseFeed::Ended(u) => { reply.usage = parse_usage(&st.usage).filter(|_| st.started); return (reply, Some(u)); }
        }
        while let Some(data) = events.next_event() {
            match st.try_delta(data, &delta_finder, &mut reply, on_delta, partial) {
                Ok(true) => {
                    if cancelled.is_cancelled() { reply.finish_reason = "cancelled".into(); return (reply, None); }
                    continue;
                }
                Err(e) => return (reply, fatal(e)),
                Ok(false) => {}
            }
            let Ok(event) = serde_json::from_slice::<Value>(data) else { return (reply, fatal("invalid Messages event")); };
            let applied = st.apply(&event, &mut reply, on_delta, partial);
            if cancelled.is_cancelled() { reply.finish_reason = "cancelled".into(); return (reply, None); }
            if let Err(e) = applied { return (reply, fatal(e)); }
            if event["type"] == "error" { return (reply, failure(&event["error"])); }
            if event["type"] == "message_stop" {
                if !st.started || st.blocks.iter().any(|b| !b.closed) { return (reply, fatal("Messages stopped before blocks completed")); }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_client(model: &str, effort: Option<ReasoningEffort>) -> ChatClient {
        let mut c = ChatClient::new("https://api.anthropic.com/v1".into(), Some("k".into()), model.into(), Some(0.2), 1024);
        c.wire_api = crate::providers::WireApi::Anthropic;
        c.reasoning_effort = effort;
        c
    }

    #[test]
    fn incremental_prefix_hash_and_wire_body_match_full_rehash() {
        let tools_a = json!([{"type":"function","function":{"name":"read_file","description":"Read","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]).to_string();
        let tools_b = json!([{"type":"function","function":{"name":"read_file","description":"Read v2","parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}}}]).to_string();
        let mut inc = fresh_client("claude-opus-5-5", Some(ReasoningEffort::High));
        let origin = inc.origin();
        let assert_parity = |inc: &ChatClient, msgs: &[ChatMessage], tools: &str, label: &str| {
            let (b_inc, p_inc, c_inc) = serialize_with_prefix(inc, msgs, 1024, tools).unwrap();
            let mut cold = fresh_client(&inc.model, inc.reasoning_effort);
            cold.images = inc.images;
            let (b_cold, p_cold, c_cold) = serialize_with_prefix(&cold, msgs, 1024, tools).unwrap();
            assert_eq!((p_inc.as_ref(), c_inc), (p_cold.as_ref(), c_cold), "prefix mismatch at {label}");
            assert_eq!(b_inc, b_cold, "wire JSON mismatch at {label}");
            p_inc
        };

        let mut msgs = vec![
            ChatMessage::system("sys prompt"),
            ChatMessage { effort: Some(format!("default {origin}")), ..ChatMessage::user("step 1") },
        ];
        let p0 = assert_parity(&inc, &msgs, &tools_a, "initial");
        assert_parity(&inc, &msgs, &tools_a, "retry");

        let mut a1 = ChatMessage::assistant(
            Some("planning".into()),
            Some(vec![
                make_tool_call("t1".into(), "read_file".into(), r#"{"path":"a.rs"}"#.into(), None),
                make_tool_call("t2".into(), "read_file".into(), r#"{"path":"b.rs"}"#.into(), None),
            ]),
        );
        a1.reasoning_origin = Some(origin.clone());
        let signed = json!({
            "prefix": crate::text::hex(p0.as_ref()),
            "content": [
                {"type":"thinking","thinking":"deep thought","signature":"sig-1"},
                {"type":"text","text":"planning"},
                {"type":"tool_use","id":"t1","name":"read_file","input":{"path":"a.rs"}},
                {"type":"tool_use","id":"t2","name":"read_file","input":{"path":"b.rs"}},
            ]
        });
        a1.reasoning_details = Some(RawValue::from_string(signed.to_string()).unwrap());
        msgs.push(a1);
        msgs.push(ChatMessage::tool("t1", "alpha"));
        assert_parity(&inc, &msgs, &tools_a, "after first tool result");

        msgs.push(ChatMessage::tool("t2", "beta"));
        assert_parity(&inc, &msgs, &tools_a, "after merged tool result");

        msgs.push(ChatMessage::assistant(Some("done step 1".into()), None));
        msgs.push(ChatMessage {
            effort: Some(format!("high {origin}")),
            ..ChatMessage::user(format!("{}milestone 1", crate::compaction::MILESTONE_PREFIX))
        });
        assert_parity(&inc, &msgs, &tools_a, "after milestone + effort change");

        msgs.push(ChatMessage::user("follow up"));
        assert_parity(&inc, &msgs, &tools_a, "after user merge onto milestone");

        let mut edited = msgs.clone();
        edited[1].content = Some("edited step 1".into());
        assert_parity(&inc, &edited, &tools_a, "edited earlier message");
        assert_parity(&inc, &msgs, &tools_b, "changed tools");
        assert_parity(&inc, &msgs[..4], &tools_a, "shrunk slice");
        inc.model = "claude-sonnet-4-5".into();
        assert_parity(&inc, &msgs, &tools_a, "model changed");
    }
}
