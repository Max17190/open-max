use super::*;
use std::borrow::Cow;
type ParsedRespTools = Option<(Vec<u8>, Vec<u8>)>;
fn parse_tools(tools: &str) -> Result<Arc<ParsedRespTools>, String> {
    static CACHE: ToolCache<ParsedRespTools> = std::sync::OnceLock::new();
    cached_tools(&CACHE, tools, |raw| {
        let mut functions = Vec::new();
        for schema in serde_json::from_str::<Vec<Value>>(raw).map_err(|_| "invalid frozen tools")? {
            let mut f = schema["function"].as_object().ok_or("invalid function schema")?.clone();
            f.insert("type".into(), json!("function"));
            let (p, req) = (&f["parameters"], f["parameters"]["required"].as_array());
            let strict = p["properties"].as_object().is_some_and(|props| {
                props.iter().all(|(name, prop)| {
                    req.is_some_and(|r| r.iter().any(|x| x == name))
                        && matches!(prop["type"].as_str(), Some("string" | "number" | "integer" | "boolean"))
                })
            }) && p.get("additionalProperties").is_none_or(|v| v == false);
            if !strict { f.insert("strict".into(), json!(false)); }
            functions.push(Value::Object(f));
        }
        if functions.is_empty() { return Ok(None); }
        let t = serde_json::to_vec(&functions).map_err(|_| "invalid function schema")?;
        let a = serde_json::to_vec(&json!({"type":"additional_tools","role":"developer","tools":&functions})).map_err(|_| "invalid function schema")?;
        Ok(Some((t, a)))
    })
}
#[derive(Serialize)]
struct ReasoningEffortObj {
    effort: ReasoningEffort,
}
#[derive(Serialize)]
struct ConfigUpdate {
    #[serde(rename = "type")]
    kind: &'static str,
    reasoning: ReasoningEffortObj,
}
#[derive(Serialize)]
struct RespRoleMsg<'a> {
    role: &'a str,
    content: &'a str,
}
#[derive(Serialize)]
struct RespFnCall<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: &'a str,
    name: &'a str,
    arguments: &'a str,
}
#[derive(Serialize)]
struct RespFnOutputStr<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: Option<&'a str>,
    output: &'a str,
}
#[derive(Serialize)]
struct RespFnOutputVal<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    call_id: Option<&'a str>,
    output: Value,
}
#[derive(Serialize)]
struct RespTextVerbosity {
    verbosity: &'static str,
}
#[derive(Serialize)]
struct RespRequestBody<'a> {
    model: &'a str,
    store: bool,
    stream: bool,
    include: [&'static str; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningEffortObj>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<RespTextVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}
fn opt_cow_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Cow<'de, str>>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Option<Cow<'de, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("any json value") }
        fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> { Ok(Some(Cow::Borrowed(v))) }
        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> { Ok(Some(Cow::Owned(v.to_owned()))) }
        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> { Ok(Some(Cow::Owned(v))) }
        fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    d.deserialize_any(V)
}
#[derive(Deserialize)]
struct RespReplayItem<'a> {
    #[serde(rename = "type", default, deserialize_with = "opt_cow_str")]
    kind: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "opt_cow_str")]
    role: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    content: Option<&'a RawValue>,
    #[serde(default, deserialize_with = "opt_cow_str")]
    call_id: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "opt_cow_str")]
    name: Option<Cow<'a, str>>,
    #[serde(default, deserialize_with = "opt_cow_str")]
    arguments: Option<Cow<'a, str>>,
}
#[derive(Deserialize)]
struct RespMsgPart<'a> {
    #[serde(rename = "type", default, borrow, deserialize_with = "opt_cow_str")]
    kind: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "opt_cow_str")]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "opt_cow_str")]
    refusal: Option<Cow<'a, str>>,
}
fn push_wire_item<T: Serialize>(cache: &mut WirePrefix, is_dev: bool, val: &T) -> Result<(), String> {
    let dst = if cache.head.is_empty() && cache.bytes.is_empty() && is_dev { &mut cache.head } else { &mut cache.bytes };
    if !dst.is_empty() { dst.push(b','); }
    serde_json::to_writer(dst, val).map_err(|_| "cannot serialize Responses request".into())
}
#[cfg(test)]
pub(super) fn serialize(client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str) -> Result<Vec<u8>, String> {
    serialize_clean(client, messages, limit, tools, 0)
}
pub(super) fn serialize_clean(
    client: &ChatClient,
    messages: &[ChatMessage],
    limit: usize,
    tools: &str,
    clean_prefix_len: usize,
) -> Result<Vec<u8>, String> {
    let (origin, (effort, changes)) = (client.origin_arc(), client.effort_plan(messages));
    let mut cache = client.responses_prefix.lock().unwrap_or_else(|e| e.into_inner());
    let start = cache.prepare_with_clean_prefix(&origin, u8::from(client.images), messages, &changes, clean_prefix_len);
    let (saved_head, saved_bytes) = (cache.head.len(), cache.bytes.len());
    let appended: Result<(), String> = (|| {
        for (i, m) in messages.iter().enumerate().skip(start) {
            let content = m.content.as_deref().unwrap_or_default();
            if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
                push_wire_item(&mut cache, false, &ConfigUpdate {
                    kind: "configuration_update",
                    reasoning: ReasoningEffortObj { effort: *level },
                })?;
            }
            let mut replayed = false;
            if m.role == "assistant" && m.reasoning_origin.as_deref() == Some(origin.as_ref()) {
                if let Some(raw) = &m.reasoning_details {
                    let raw_items: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| "invalid stored Responses reasoning")?;
                    let mut parsed = Vec::with_capacity(raw_items.len());
                    let (mut t, mut cs, mut ok) = (String::new(), Vec::new(), true);
                    for raw_it in &raw_items {
                        let it: RespReplayItem<'_> = serde_json::from_str(raw_it.get()).map_err(|_| "invalid stored Responses reasoning")?;
                        match it.kind.as_deref() {
                            Some("message") => {
                                let parts = it.content
                                    .filter(|_| it.role.as_deref() == Some("assistant"))
                                    .and_then(|c| serde_json::from_str::<Vec<RespMsgPart<'_>>>(c.get()).ok());
                                match parts {
                                    Some(ps) => {
                                        for p in ps {
                                            match p.kind.as_deref() {
                                                Some("output_text") => if let Some(s) = p.text { t.push_str(&s); },
                                                Some("refusal") => if let Some(s) = p.refusal { t.push_str(&s); },
                                                _ => {}
                                            }
                                        }
                                    }
                                    None => ok = false,
                                }
                            }
                            Some("function_call") => cs.push((
                                it.call_id.clone(),
                                it.name.clone(),
                                it.arguments.clone(),
                            )),
                            Some("reasoning") => {}
                            _ => return Err("invalid Responses reasoning item".into()),
                        }
                        parsed.push((it.kind.as_deref() == Some("reasoning"), raw_it.get().as_bytes()));
                    }
                    let exp = m.tool_calls.as_deref().unwrap_or(&[]);
                    replayed = ok && t == content && cs.len() == exp.len()
                        && cs.iter().zip(exp).all(|((id, name, args), c)| {
                            id.as_deref() == Some(c.id.as_str())
                                && name.as_deref() == Some(c.function.name.as_str())
                                && args.as_deref() == Some(c.function.arguments.as_str())
                        });
                    for (is_reasoning, raw_bytes) in parsed {
                        if replayed || is_reasoning {
                            push_json_elem(&mut cache.bytes, raw_bytes);
                        }
                    }
                }
            }
            if m.role == "tool" {
                match m.images.as_deref().filter(|_| client.images) {
                    Some(imgs) => {
                        let output = image_content_parts(content, "input_text", imgs, |img| json!({"type":"input_image","image_url":img.data_url()}));
                        push_wire_item(&mut cache, false, &RespFnOutputVal {
                            kind: "function_call_output",
                            call_id: m.tool_call_id.as_deref(),
                            output,
                        })?;
                    }
                    None => {
                        push_wire_item(&mut cache, false, &RespFnOutputStr {
                            kind: "function_call_output",
                            call_id: m.tool_call_id.as_deref(),
                            output: content,
                        })?;
                    }
                }
            } else if !replayed {
                if !content.is_empty() {
                    let is_dev = m.role == "system";
                    push_wire_item(&mut cache, is_dev, &RespRoleMsg {
                        role: if is_dev { "developer" } else { &m.role },
                        content,
                    })?;
                }
                for call in m.tool_calls.iter().flatten() {
                    push_wire_item(&mut cache, false, &RespFnCall {
                        kind: "function_call",
                        call_id: &call.id,
                        name: &call.function.name,
                        arguments: &call.function.arguments,
                    })?;
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = appended {
        cache.head.truncate(saved_head);
        cache.bytes.truncate(saved_bytes);
        return Err(e);
    }
    cache.fps.extend(messages[start..].iter().map(ChatMessage::wire_fp));
    cache.changes = changes;
    let functions = parse_tools(tools)?;
    let fns = functions.as_ref().as_ref();
    let openai = client.chatgpt.is_some()
        || providers::url_host(&client.base_url).is_some_and(|h| h == "api.openai.com" || providers::is_loopback_host(&h, false));
    let in_item = fns.is_some() && openai
        && !providers::TOOLS_FIELD.iter().any(|(h, p)| providers::serves(&client.base_url, &client.model, h, p));
    let body = RespRequestBody {
        model: &client.model,
        store: false,
        stream: true,
        include: ["reasoning.encrypted_content"],
        parallel_tool_calls: fns.is_some().then_some(true),
        reasoning: effort.map(|e| ReasoningEffortObj { effort: e }),
        text: providers::route_supports_text_verbosity(&client.model).then_some(RespTextVerbosity { verbosity: "low" }),
        prompt_cache_key: client.cache_key.as_deref(),
        max_output_tokens: client.chatgpt.is_none().then_some(limit),
        temperature: client.chatgpt.is_none().then_some(client.temperature).flatten(),
    };
    let mut out = serde_json::to_vec(&body).map_err(|_| "cannot serialize Responses request")?;
    let mid = if in_item { &fns.unwrap().1[..] } else { &[] };
    let ts = fns.filter(|_| !in_item).map(|(t, _)| &t[..]);
    splice_array(&mut out, b",\"input\":[", &[&cache.head, mid, &cache.bytes], ts);
    Ok(out)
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
    let mut f = server_failure(value, &raw);
    match value["code"].as_str() {
        Some("subscription_sharing_usage_limit_exceeded") => (f.retryable, f.limited) = (false, false),
        Some("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable") => f.retryable = true,
        _ => {}
    }
    f.message = usage_hint(f.message, &raw);
    if let Some(param) = value["param"].as_str() {
        f.message.push_str(&format!(" (param: {})", truncate(param, 120)));
    }
    f
}
pub(super) fn http_failure(raw: &str, request_id: Option<&str>) -> String {
    let mut msg = match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.get("error").is_some() => failure(&v["error"]).message,
        _ => usage_hint(describe_backend(raw), raw),
    };
    append_request_id(&mut msg, request_id);
    msg
}
fn message_text(parts: &[Value]) -> (String, bool) {
    let (mut text, mut refused) = (String::new(), false);
    for p in parts {
        let key = match p["type"].as_str() { Some("output_text") => "text", Some("refusal") => "refusal", _ => continue };
        refused |= key == "refusal";
        text.push_str(p[key].as_str().unwrap_or_default());
    }
    (text, refused)
}
fn parse_items(output: &[Value], strict: bool, result: &mut CompletionResult) -> Result<(Vec<Value>, bool), String> {
    let (mut replay, mut ids) = (Vec::new(), std::collections::HashSet::new());
    let (mut has_reasoning, mut has_phase, mut interleaved, mut stage) = (false, false, false, 0u8);
    let done = |item: &Value| item.get("status").is_none_or(|s| s.is_null() || s == "completed");
    for item in output {
        if strict && !done(item) { return Err("Responses returned an unfinished output item".into()); }
        match item["type"].as_str() {
            Some("message") => {
                let Some(parts) = item["content"].as_array() else {
                    if strict { return Err("invalid Responses message".into()); } else { continue; }
                };
                let (text, refused) = message_text(parts);
                result.content.push_str(&text);
                if strict && refused { result.finish_reason = "refusal".into(); }
                if strict || !text.is_empty() {
                    has_phase |= item.get("phase").is_some_and(|v| !v.is_null());
                    interleaved |= stage >= 1;
                    stage = 1;
                    let mut out = json!({"type":"message","role":item["role"].as_str().unwrap_or("assistant"),"content":item["content"]});
                    if let Some(p) = item.get("phase").filter(|v| !v.is_null()) { out["phase"] = p.clone(); }
                    if let Some(s) = item.get("status").filter(|v| v.as_str() == Some("completed")) { out["status"] = s.clone(); }
                    replay.push(out);
                }
            }
            Some("reasoning") if strict || done(item) => {
                has_reasoning = true;
                interleaved |= stage > 0;
                replay.push(item.clone());
            }
            Some("function_call") if strict || done(item) => {
                if result.tool_calls.len() >= MAX_TOOL_CALLS {
                    if strict { return Err("Responses exceeded the tool-call limit".into()); } else { continue; }
                }
                let f = |k| item[k].as_str().filter(|s| !s.is_empty()).ok_or("invalid Responses function call");
                let (id, name, args) = match (f("call_id"), f("name"), f("arguments")) {
                    (Ok(i), Ok(n), Ok(a)) => (i, n, a),
                    (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) if strict => return Err(e.into()),
                    _ => continue,
                };
                let valid_obj = strict || (args.trim_start().starts_with('{') && serde_json::from_str::<serde::de::IgnoredAny>(args).is_ok());
                if !valid_obj || !ids.insert(id) || item.get("namespace").is_some_and(|n| !n.is_null()) {
                    if strict { return Err("Responses returned a duplicate call or unknown tool namespace".into()); } else { continue; }
                }
                stage = 2;
                replay.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":args}));
                result.tool_calls.push(make_tool_call(id.into(), name.into(), args.into(), None));
            }
            _ if strict => return Err("Responses returned an unsupported output item".into()),
            _ => {}
        }
    }
    Ok((replay, has_reasoning || has_phase || interleaved))
}
fn complete(value: &Value) -> Result<CompletionResult, String> {
    if value["status"] != "completed" { return Err("Responses did not complete successfully".into()); }
    let output = value["output"].as_array().ok_or("Responses completed without output")?;
    let mut result = CompletionResult { finish_reason: "stop".into(), usage: parse_usage(&value["usage"]), ..Default::default() };
    let (replay, keep) = parse_items(output, true, &mut result)?;
    if !result.tool_calls.is_empty() { result.finish_reason = "tool_calls".into(); }
    result.reasoning_details = keep.then(|| serde_json::value::to_raw_value(&replay)).transpose().map_err(|_| "invalid reasoning")?;
    Ok(result)
}
fn cut(items: Value, streamed: String, usage: &Value) -> CompletionResult {
    let mut result = CompletionResult { finish_reason: "length".into(), usage: parse_usage(usage), ..Default::default() };
    let (mut replay, keep) = parse_items(items.as_array().map_or(&[], Vec::as_slice), false, &mut result).unwrap_or_default();
    if result.content.len() < streamed.len() {
        result.content = streamed;
        replay.retain(|it| it["type"] == "reasoning");
    }
    result.calls_complete = !result.tool_calls.is_empty();
    result.reasoning_details = (keep && !replay.is_empty()).then(|| serde_json::value::to_raw_value(&replay).ok()).flatten();
    result
}
#[derive(Deserialize)]
struct RespDelta<'a> {
    #[serde(rename = "type", borrow)] kind: Cow<'a, str>,
    #[serde(default, borrow)] delta: Option<Cow<'a, str>>,
}
#[inline]
fn fast_skip_json_str(b: &[u8]) -> Option<(&str, &[u8])> {
    let mut i = 0;
    while let Some(rel) = memchr::memchr2(b'"', b'\\', &b[i..]) {
        let pos = i + rel;
        if b[i..pos].iter().any(|&c| c < 0x20) { return None; }
        if b[pos] == b'"' { return Some((std::str::from_utf8(&b[..pos]).ok()?, &b[pos + 1..])); }
        match *b.get(pos + 1)? {
            b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i = pos + 2,
            _ => return None,
        }
    }
    None
}
#[inline]
fn fast_resp_delta(data: &[u8]) -> Option<(u8, &str)> {
    let r = data.strip_prefix(b"{\"type\":\"response.")?;
    let (kind, mut s) = if let Some(r) = r.strip_prefix(b"output_text.delta\"") { (0u8, r) }
        else if let Some(r) = r.strip_prefix(b"reasoning_summary_text.delta\"") { (1, r) }
        else if let Some(r) = r.strip_prefix(b"function_call_arguments.delta\"") { (2, r) }
        else if let Some(r) = r.strip_prefix(b"reasoning_text.delta\"") { (2, r) }
        else { (0, r.strip_prefix(b"refusal.delta\"")?) };
    let mut delta = None;
    while let Some(r) = s.strip_prefix(b",\"") {
        let (k, r) = fast_plain_str(r)?;
        let r = r.strip_prefix(b":")?;
        if k == "delta" {
            if delta.is_some() { return None; }
            let r = r.strip_prefix(b"\"")?;
            let (t, rest) = if kind == 2 { fast_skip_json_str(r)? } else { fast_plain_str(r)? };
            (delta, s) = (Some(t), rest);
        } else if k == "type" {
            return None;
        } else {
            s = if let Some(v) = r.strip_prefix(b"\"") { fast_plain_str(v)?.1 }
                else if let Some(v) = r.strip_prefix(b"[]").or_else(|| r.strip_prefix(b"null")).or_else(|| r.strip_prefix(b"true")).or_else(|| r.strip_prefix(b"false")) { v }
                else { fast_uint(r)? };
        }
    }
    (s == b"}").then_some((kind, delta?))
}
pub(super) async fn read(
    resp: reqwest::Response,
    cancelled: &CancelToken,
    idle: Duration,
    on_delta: &mut impl FnMut(StreamDelta),
    partial: &mut bool,
) -> (CompletionResult, Option<Unfinished>) {
    let mut result = CompletionResult { finish_reason: TRUNCATED.into(), ..Default::default() };
    let req_id = header_str(&resp, "x-request-id").map(str::to_string);
    let failed = |v: &Value| {
        let mut f = failure(v);
        append_request_id(&mut f.message, req_id.as_deref());
        Some(Unfinished::Failed(f))
    };
    let mut stream = resp.bytes_stream();
    static DELTA_FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> = std::sync::OnceLock::new();
    let delta_finder = DELTA_FINDER.get_or_init(|| memchr::memmem::Finder::new(b".delta\""));
    let (mut events, mut output, mut ready_ids, mut received) =
        (SseEvents::default(), std::collections::BTreeMap::new(), std::collections::HashSet::<String>::new(), 0);
    loop {
        match feed_sse(&mut stream, &mut events, cancelled, idle, &mut received, "Responses stream ended before response.completed").await {
            SseFeed::Fed => {}
            SseFeed::Cancelled => { result.finish_reason = "cancelled".into(); return (result, None); }
            SseFeed::OverLimit => return (result, None),
            SseFeed::Ended(u) => return (result, Some(u)),
        }
        while let Some(data) = events.next_event() {
            let parsed = fast_resp_delta(data).map(|(k, t)| (k, Cow::Borrowed(t))).or_else(|| {
                let ev = delta_finder.find(data).and_then(|_| serde_json::from_slice::<RespDelta>(data).ok())?;
                let k = match ev.kind.as_ref() {
                    "response.output_text.delta" | "response.refusal.delta" => 0,
                    "response.reasoning_summary_text.delta" => 1,
                    "response.function_call_arguments.delta" | "response.reasoning_text.delta" => 2,
                    _ => return None,
                };
                Some((k, ev.delta?))
            });
            if let Some((kind, t)) = parsed {
                match kind {
                    0 => { if result.content.is_empty() { result.content.reserve(1024); } result.content.push_str(&t); on_delta(StreamDelta::Content(t.into_owned())); }
                    1 => { *partial |= !t.is_empty(); on_delta(StreamDelta::Reasoning(t.into_owned())); }
                    _ => *partial |= !t.is_empty(),
                }
                continue;
            }
            let Ok(mut ev) = serde_json::from_slice::<Value>(data) else {
                return (result, Some(Unfinished::Interrupted("invalid Responses event".into())));
            };
            match ev["type"].as_str() {
                Some("response.output_item.done") => {
                    let Some(idx) = ev["output_index"].as_u64() else {
                        return (result, failed(&json!({"message":"Responses output item lacks an index"})));
                    };
                    *partial = true;
                    let item = ev["item"].take();
                    if output.contains_key(&idx) {
                        return (result, failed(&json!({"message":"Responses returned a duplicate output index"})));
                    }
                    if item["type"].as_str() == Some("function_call")
                        && item.get("status").is_none_or(|s| s.is_null() || s == "completed")
                        && item.get("namespace").is_none_or(Value::is_null)
                    {
                        if let (Some(id), Some(name), Some(args)) = (
                            item["call_id"].as_str(),
                            item["name"].as_str(),
                            item["arguments"].as_str(),
                        ) {
                            if ready_ids.len() < MAX_TOOL_CALLS
                                && !ready_ids.contains(id)
                            {
                                if let Some(tc) = try_ready_tool_call(id, name, args) {
                                    ready_ids.insert(id.to_owned());
                                    on_delta(StreamDelta::ToolCallReady(tc));
                                }
                            }
                        }
                    }
                    output.insert(idx, item);
                }
                Some("response.completed") => {
                    let mut r = ev["response"].take();
                    if r["output"].as_array().is_none_or(Vec::is_empty) && !output.is_empty() {
                        if output.keys().enumerate().any(|(e, a)| e as u64 != *a) {
                            return (result, failed(&json!({"message":"Responses completed with missing output items"})));
                        }
                        r["output"] = Value::Array(output.into_values().collect());
                    }
                    drain(stream);
                    return match complete(&r) {
                        Ok(done) => {
                            if result.content.is_empty() && !done.content.is_empty() { on_delta(StreamDelta::Content(done.content.clone())); }
                            (done, None)
                        }
                        Err(msg) => (result, fatal(msg)),
                    };
                }
                Some("response.failed") => return (result, failed(&ev["response"]["error"])),
                Some("error") => return (result, failed(ev.get("error").filter(|v| v.is_object()).unwrap_or(&ev))),
                Some("response.incomplete") if ev["response"]["incomplete_details"]["reason"] == "max_output_tokens" => {
                    let out = &mut ev["response"]["output"];
                    let items = if out.as_array().is_none_or(Vec::is_empty) { output.into_values().collect() } else { out.take() };
                    drain(stream);
                    return (cut(items, result.content, &ev["response"]["usage"]), None);
                }
                Some("response.incomplete") => return (result, None),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn serialize_for_test(client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str) -> Result<Vec<u8>, String> {
        serialize(client, messages, limit, tools)
    }
    pub(crate) fn complete_for_test(v: &Value) -> Result<CompletionResult, String> { complete(v) }
    pub(crate) fn cut_for_test(items: Value, streamed: String, usage: &Value) -> CompletionResult { cut(items, streamed, usage) }
    pub(crate) fn fast_resp_delta_for_test(data: &[u8]) -> Option<(u8, &str)> { fast_resp_delta(data) }
    pub(crate) fn failure_for_test(v: &Value) -> (String, bool, bool, bool) {
        let f = failure(v);
        (f.message, f.retryable, f.limited, f.gateway)
    }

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
                let hdr = format!("HTTP/1.1 {status} ok\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(body.as_bytes()).await;
            }
        });
        (client, requests, job)
    }

    fn sse(v: Value) -> String { format!("data: {v}\n\n") }
    fn ok_sse(t: &str) -> String { sse(json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","status":"completed","content":[{"type":"output_text","text":t}]}]}})) }
    fn ser(c: &ChatClient, msgs: &[ChatMessage], tools: &str) -> Value { serde_json::from_slice(&serialize(c, msgs, c.reply_reserve, tools).unwrap()).unwrap() }
    fn to_msg(d: CompletionResult, origin: &str) -> ChatMessage {
        let mut m = ChatMessage::assistant((!d.content.is_empty()).then_some(d.content), (!d.tool_calls.is_empty()).then_some(d.tool_calls));
        (m.reasoning_details, m.reasoning_origin) = (d.reasoning_details, Some(origin.into()));
        m
    }

    #[tokio::test]
    async fn retries_rate_plan_quota_cut_and_cancel() {
        let r429 = (429, json!({"error":{"code":"rate_limit_exceeded","message":"busy"}}).to_string());
        let srv = (200, sse(json!({"type":"error","code":"server_error","message":"busy"})));
        let cases = [
            (vec![r429.clone(), (200, ok_sse("ok"))], 2, None, RATE_LIMIT_ATTEMPTS),
            (vec![(200, sse(json!({"type":"response.failed","response":{"error":{"code":null,"message":"Rate limit reached"}}}))), (200, ok_sse("ok"))], 2, None, RATE_LIMIT_ATTEMPTS),
            (vec![(200, sse(json!({"type":"error","error":{"code":null,"message":"Too Many Requests"}}))), (200, ok_sse("ok"))], 2, None, RATE_LIMIT_ATTEMPTS),
            (vec![(429, json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"plan"}}).to_string())], 1, Some("https://chatgpt.com/settings/usage"), RATE_LIMIT_ATTEMPTS),
            (vec![(200, sse(json!({"type":"response.failed","response":{"error":{"code":null,"message":"Rate limit reached: insufficient_quota"}}})))], 1, Some("insufficient_quota"), RATE_LIMIT_ATTEMPTS),
            (vec![(400, json!({"message":"rejected"}).to_string())], 1, Some("rejected"), 8),
            (vec![r429.clone(); 21], 20, Some("rate_limit_exceeded"), RATE_LIMIT_ATTEMPTS),
            (vec![srv.clone(); 9], 8, Some("server_error"), 8),
        ];
        for (replies, want_n, want_err, budget) in cases {
            let (client, reqs, job) = endpoint(replies).await;
            let mut retries = Vec::new();
            let res = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |d| {
                if let StreamDelta::Retry { attempt, max_attempts, .. } = d { retries.push((attempt, max_attempts)); }
            }).await;
            job.abort();
            match want_err { Some(e) => assert!(res.err().unwrap().contains(e)), None => assert_eq!(res.unwrap().content, "ok") }
            assert_eq!(reqs.lock().unwrap().len(), want_n);
            assert_eq!(retries, (2..=want_n as u32).map(|a| (a, budget)).collect::<Vec<_>>());
        }
        let r_cut = sse(json!({"type":"response.reasoning_summary_text.delta","delta":"t"}));
        let call_rl = format!("{}{}", sse(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","status":"completed","call_id":"c1","name":"read_file","arguments":"{}"}})), sse(json!({"type":"error","code":"rate_limit_exceeded","message":"busy"})));
        for (body, is_err, want_n) in [(String::new(), false, 8), (r_cut, false, 1 + CUT_RETRIES as usize), (call_rl, true, 1 + CUT_RETRIES as usize)] {
            let (client, reqs, job) = endpoint(vec![(200, body); 9]).await;
            let res = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await;
            job.abort();
            assert_eq!((res.is_err(), reqs.lock().unwrap().len()), (is_err, want_n));
        }
        let (client, reqs, job) = endpoint(vec![r429; 2]).await;
        let cancel = Arc::new(crate::state::CancelToken::default());
        let res = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", cancel.clone(), |d| { if matches!(d, StreamDelta::Retry { .. }) { cancel.cancel(); } }).await.unwrap();
        job.abort();
        assert_eq!((res.finish_reason.as_str(), reqs.lock().unwrap().len()), ("cancelled", 1));
    }

    #[tokio::test]
    async fn byte_limit_and_multiline_sse_boundaries() {
        let first = sse(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","status":"completed","call_id":"c1","name":"write_file","arguments":"{}"}}));
        let term = sse(json!({"type":"response.completed","response":{"status":"completed"}}));
        let cmt = format!(":{}\n\n", "x".repeat(4093));
        for excess in [0, 1] {
            let pad = MAX_RESPONSE_BYTES + excess - first.len() - term.len();
            let n = (pad - 3) / cmt.len();
            let body = format!("{first}{}:{}\n\n{term}", cmt.repeat(n), "x".repeat(pad - n * cmt.len() - 3));
            assert_eq!(body.len(), MAX_RESPONSE_BYTES + excess);
            let (client, _, job) = endpoint(vec![(200, body)]).await;
            let res = client.stream_chat(&[ChatMessage::user("go")], client.reply_reserve, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap();
            assert_eq!((res.finish_reason.as_str(), res.tool_calls.len()), if excess == 0 { ("tool_calls", 1) } else { (TRUNCATED, 0) });
            job.await.unwrap();
        }
        let base = sse(json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","status":"completed","content":[{"type":"refusal","refusal":"No"}]},{"type":"function_call","call_id":"c1","name":"write_file","arguments":"{}"}],"usage":{"input_tokens":12,"output_tokens":1}}}));
        for (body, valid) in [
            (base.replace("\"response\":", "\"response\":\ndata: "), true),
            (base.replace("\"input_tokens\":12", "\"input_tokens\":1\ndata: 2"), false),
        ] {
            let (client, _, job) = endpoint(vec![(200, body)]).await;
            let resp = reqwest::Client::new().post(format!("{}/responses", client.base_url)).body("{}").send().await.unwrap();
            let (res, unf) = read(resp, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
            assert_eq!((unf.is_none(), res.tool_calls.len()), (valid, usize::from(valid)));
            job.await.unwrap();
        }
        let (client, _, job) = endpoint(vec![(200, sse(json!({"type":"response.incomplete"})))]).await;
        let resp = reqwest::Client::new().post(format!("{}/responses", client.base_url)).body("{}").send().await.unwrap();
        let (res, unf) = read(resp, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut false).await;
        assert!(unf.is_none() && res.finish_reason == TRUNCATED);
        job.await.unwrap();
    }

    #[test]
    fn tools_routing_subscription_verbosity_and_effort_plan() {
        use crate::config::ReasoningEffort::{High, Low, Medium};
        let fixture = json!([{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"v":{"type":"string"}},"required":[]}}}]).to_string();
        let msgs = [ChatMessage::system("r"), ChatMessage::user("t")];
        let body_for = |url: &str, model: &str, tools: &str| {
            let mut c = ChatClient::new(url.into(), None, model.into(), None, 64);
            c.wire_api = crate::providers::WireApi::Responses;
            ser(&c, &msgs, tools)
        };
        let oai = body_for("https://api.openai.com/v1", "gpt-5.6", &fixture);
        assert_eq!((&oai["input"][1]["type"], &oai["input"][1]["tools"][0]["strict"], &oai["parallel_tool_calls"]), (&json!("additional_tools"), &json!(false), &json!(true)));
        assert!(body_for("https://api.openai.com/v1", "gpt-5.6", "[]").get("parallel_tool_calls").is_none());
        let funcs = &oai["input"][1]["tools"];
        for (url, model, in_item) in [
            ("https://api.openai.com/v1", "gpt-5.6", true), ("http://localhost:8080/v1", "m", true),
            ("https://api.x.ai/v1", "m", false), ("http://127.0.0.1:8080/v1", "grok-4.7", false), ("https://openrouter.ai/api/v1", "openai/gpt-5.6", false),
        ] {
            let b = body_for(url, model, &fixture);
            if in_item { assert_eq!((&b["input"][1]["tools"], b.get("tools")), (funcs, None)); } else { assert_eq!(&b["tools"], funcs); }
        }
        for (m, low) in [("gpt-6-luna", true), ("openai/GPT-5.6", true), ("grok-4", false), ("gpt-4o", false)] {
            assert_eq!(body_for("https://api.openai.com/v1", m, "[]").get("text"), low.then_some(&json!({"verbosity":"low"})));
        }
        let dir = std::env::temp_dir().join(format!("omx-resp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = ChatClient::new(crate::chatgpt::API.into(), None, "gpt-6.1-sol".into(), Some(0.5), 4096).for_conversation("s");
        plan.wire_api = crate::providers::WireApi::Responses;
        plan.chatgpt = Some(crate::chatgpt::tests::seeded(&dir));
        let sub = ser(&plan, &msgs, &fixture);
        for k in ["max_output_tokens", "temperature", "previous_response_id", "tools", "prompt_cache_retention", "user"] { assert!(sub.get(k).is_none(), "{k}"); }
        assert_eq!(&sub["input"][1]["tools"], funcs);
        let mk_hist = |c: &ChatClient, es: &[&str]| {
            let mut m = vec![ChatMessage::system("r")];
            for (t, e) in es.iter().enumerate() {
                m.push(ChatMessage { effort: Some(format!("{e} {}", c.origin())), ..ChatMessage::user(format!("t{t}")) });
                m.push(ChatMessage::assistant(Some(format!("d{t}")), None));
            }
            m
        };
        plan.reasoning_effort = Some(High);
        assert!(!ser(&plan, &mk_hist(&plan, &["high", "medium", "high"]), "[]").to_string().contains("configuration_update"));
        plan.chatgpt = None;
        let h_hi = mk_hist(&plan, &["high"]);
        let before = ser(&plan, &h_hi, "[]");
        let (low_c, low_m) = plan.low_effort_notes(&h_hi).unwrap();
        let after = ser(&low_c, &low_m, "[]");
        let (bi, ai) = (before["input"].as_array().unwrap(), after["input"].as_array().unwrap());
        assert_eq!((&after["reasoning"], &ai[..bi.len()], &ai[bi.len()]), (&before["reasoning"], &bi[..], &json!({"type":"configuration_update","reasoning":{"effort":"low"}})));
        let hist = mk_hist(&plan, &["high", "medium", "high"]);
        assert_eq!(plan.effort_plan(&hist), (Some(High), vec![(3, Medium), (5, High)]));
        assert_eq!(plan.effort_plan(&mk_hist(&plan, &["default", "high", "default", "high"])), (Some(High), vec![]));
        plan.reasoning_effort = Some(Low);
        let h_low = mk_hist(&plan, &["low"]);
        let b_low = ser(&plan, &h_low, "[]");
        plan.reasoning_effort = Some(High);
        let n_hi = ser(&plan, &crate::compaction::notes_messages(&plan, &h_low), "[]");
        assert_eq!(n_hi["reasoning"], b_low["reasoning"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase_interleaving_fallback_and_cut_round_trip() {
        let mut c = ChatClient::new("https://api.openai.com/v1".into(), None, "fixture".into(), None, 64);
        c.wire_api = crate::providers::WireApi::Responses;
        let ser_one = |cl: &ChatClient, m: &ChatMessage| ser(cl, std::slice::from_ref(m), "[]")["input"].as_array().unwrap().clone();
        let r1 = json!({"type":"reasoning","id":"rs_1","status":"completed","summary":[],"encrypted_content":"e1"});
        let r2 = json!({"type":"reasoning","id":"rs_2","status":"completed","summary":[],"encrypted_content":"e2"});
        let comm = json!({"id":"m1","type":"message","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"s1"}]});
        let fin = json!({"id":"m2","type":"message","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"s2"}]});
        let call = json!({"id":"fc1","type":"function_call","status":"completed","call_id":"c1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"});
        let replayed = ser_one(&c, &to_msg(complete(&json!({"status":"completed","output":[comm.clone(), r1.clone(), call.clone(), r2.clone(), fin]})).unwrap(), &c.origin()));
        assert_eq!(replayed.len(), 5);
        assert!(replayed[0]["phase"] == "commentary" && replayed[0].get("id").is_none() && replayed[1] == r1 && replayed[3] == r2 && replayed[4]["phase"] == "final_answer");
        let mut edited = to_msg(complete(&json!({"status":"completed","output":[r1.clone(), comm.clone(), call.clone()]})).unwrap(), &c.origin());
        edited.tool_calls.as_mut().unwrap()[0].function.arguments = "{}".into();
        assert_eq!(ser_one(&c, &edited)[1], json!({"role":"assistant","content":"s1"}));
        let r_open = json!({"type":"reasoning","id":"rs_3","status":"in_progress","summary":[],"encrypted_content":"open"});
        let bad_call = json!({"type":"function_call","status":"incomplete","call_id":"cb","name":"write_file","arguments":"{\"path\":\"a"});
        let inc = cut(json!([comm, r1.clone(), r_open, call, bad_call]), "s1".into(), &json!({"input_tokens":10,"output_tokens":4096}));
        assert!(inc.finish_reason == "length" && inc.calls_complete && inc.tool_calls.len() == 1 && inc.tool_calls[0].id == "c1");
        let inc_in = ser_one(&c, &to_msg(inc, &c.origin()));
        assert!(!json!(inc_in).to_string().contains("open") && !json!(inc_in).to_string().contains("cb"));
        let longer = cut(json!([r1.clone(), {"id":"m4","type":"message","role":"assistant","status":"incomplete","phase":"commentary","content":[{"type":"output_text","text":"p"}]}]), "p streamed".into(), &json!({"input_tokens":10,"output_tokens":100}));
        assert_eq!(ser_one(&c, &to_msg(longer, &c.origin())), vec![r1, json!({"role":"assistant","content":"p streamed"})]);
    }

    #[tokio::test]
    async fn fast_resp_delta_scanner_and_stream_parity() {
        // Unescaped deltas (minimal + realistic OpenAI wire format + UTF-8).
        assert_eq!(fast_resp_delta(br#"{"type":"response.output_text.delta","delta":"hello"}"#), Some((0, "hello")));
        assert_eq!(
            fast_resp_delta(br#"{"type":"response.output_text.delta","sequence_number":7,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"world","logprobs":[],"obfuscation":"abc"}"#),
            Some((0, "world")),
        );
        assert_eq!(fast_resp_delta("{\"type\":\"response.output_text.delta\",\"delta\":\"こんにちは 🎉\"}".as_bytes()), Some((0, "こんにちは 🎉")));
        assert_eq!(fast_resp_delta(br#"{"type":"response.refusal.delta","delta":"no"}"#), Some((0, "no")));
        assert_eq!(fast_resp_delta(br#"{"type":"response.reasoning_summary_text.delta","summary_index":0,"delta":"plan"}"#), Some((1, "plan")));
        // Discarded deltas fast-skip both plain and simple-escaped JSON strings with zero allocations.
        assert_eq!(fast_resp_delta(br#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"{\"path\":\"a.rs\"}"}"#), Some((2, r#"{\"path\":\"a.rs\"}"#)));
        assert_eq!(fast_resp_delta(br#"{"type":"response.function_call_arguments.delta","delta":""}"#), Some((2, "")));
        assert_eq!(fast_resp_delta(br#"{"type":"response.reasoning_text.delta","delta":"step1\nstep2"}"#), Some((2, r"step1\nstep2")));
        // Escaped content/reasoning-summary, \u escapes, duplicates, nulls, and malformed JSON fall back to serde.
        for fallback in [
            br#"{"type":"response.output_text.delta","delta":"a\"b"}"#.as_slice(),
            br#"{"type":"response.output_text.delta","delta":"a\nb"}"#,
            br#"{"type":"response.output_text.delta","delta":"\u0041"}"#,
            br#"{"type":"response.reasoning_summary_text.delta","delta":"a\nb"}"#,
            br#"{"type":"response.function_call_arguments.delta","delta":"\u0041"}"#,
            br#"{"type":"response.output_text.delta","delta":null}"#,
            br#"{"type":"response.output_text.delta","delta":"a","delta":"b"}"#,
            br#"{"type":"response.output_text.delta","delta":"a","type":"error"}"#,
            br#"{"type":"response.output_text.delta","delta":"trunc"#,
            br#"{"type":"response.output_text.delta","delta":"a"}trailing"#,
            br#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ] {
            assert_eq!(fast_resp_delta(fallback), None, "must fall back: {}", String::from_utf8_lossy(fallback));
        }

        // End-to-end SSE stream exercising fast path, escaped fallback, multi-byte UTF-8, and discarded vs emitted deltas.
        let body = [
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"sequence_number\":1,\"delta\":\"think\"}\n\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"\\nmore\"}\n\n",
            "data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"internal\\nraw\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"{\\\"x\\\":1}\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"sequence_number\":5,\"item_id\":\"m1\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi \",\"logprobs\":[],\"obfuscation\":\"pad\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"こんにちは 🎉\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\" \\\"q\\\"\\n\\u0021\"}\n\n",
            "data: {\"type\":\"response.refusal.delta\",\"delta\":\" [ref]\"}\n\n",
            &ok_sse("hi こんにちは 🎉 \"q\"\n! [ref]"),
        ].concat();
        let (client, _, job) = endpoint(vec![(200, body)]).await;
        let resp = reqwest::Client::new().post(format!("{}/responses", client.base_url)).body("{}").send().await.unwrap();
        let (mut content, mut reasoning, mut partial) = (String::new(), String::new(), false);
        let (res, unf) = read(resp, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |d| match d {
            StreamDelta::Content(s) => content.push_str(&s),
            StreamDelta::Reasoning(s) => reasoning.push_str(&s),
            _ => {}
        }, &mut partial).await;
        job.await.unwrap();
        assert!(unf.is_none() && partial);
        assert_eq!(reasoning, "think\nmore");
        assert_eq!(content, "hi こんにちは 🎉 \"q\"\n! [ref]");
        assert_eq!(res.content, content);

        // Empty discarded delta must NOT flip `partial`; non-empty discarded delta MUST flip `partial`.
        for (ev, want_partial) in [
            ("data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"\"}\n\n", false),
            ("data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"a\\\":1}\"}\n\n", true),
        ] {
            let (client, _, job) = endpoint(vec![(200, format!("{ev}{}", ok_sse("ok")))]).await;
            let resp = reqwest::Client::new().post(format!("{}/responses", client.base_url)).body("{}").send().await.unwrap();
            let mut p = false;
            let (_, unf) = read(resp, &crate::state::CancelToken::default(), std::time::Duration::from_secs(5), &mut |_| {}, &mut p).await;
            job.await.unwrap();
            assert!(unf.is_none() && p == want_partial);
        }
    }
}
