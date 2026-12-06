use super::*;
use ring::digest::{Context, SHA256};
use std::borrow::Cow;

#[derive(Clone, Copy, Serialize)]
struct EphemeralCache {
    #[serde(rename = "type")]
    kind: &'static str,
}
const EPHEMERAL: EphemeralCache = EphemeralCache { kind: "ephemeral" };
#[derive(Serialize)]
struct SysBlock<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<EphemeralCache>,
    text: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}
#[derive(Clone, Copy, Serialize)]
struct AnthOutputConfig {
    effort: ReasoningEffort,
}
#[derive(Serialize)]
struct AnthToolChoice {
    #[serde(rename = "type")]
    kind: &'static str,
}
#[derive(Serialize)]
struct AnthEnv<'a> {
    max_tokens: usize,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthOutputConfig>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<AnthToolChoice>,
}
enum ToolResultContent {
    Text(String),
    Parts(Value),
}
impl Serialize for ToolResultContent {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(t) => s.serialize_str(t),
            Self::Parts(v) => v.serialize(s),
        }
    }
}
enum WireBlock {
    Text(String),
    ToolResult { tool_use_id: String, content: ToolResultContent },
    ToolUse { id: String, name: String, input: Value },
    Raw(Value),
}
impl WireBlock {
    fn is_cacheable(&self) -> bool {
        match self {
            Self::Text(_) | Self::ToolResult { .. } | Self::ToolUse { .. } => true,
            Self::Raw(v) => matches!(v["type"].as_str(), Some("text" | "tool_use" | "tool_result")),
        }
    }
    fn is_milestone_text(&self) -> bool {
        match self {
            Self::Text(t) => t.starts_with(crate::compaction::MILESTONE_PREFIX),
            Self::Raw(v) => v["type"] == "text" && v["text"].as_str().is_some_and(|t| t.starts_with(crate::compaction::MILESTONE_PREFIX)),
            _ => false,
        }
    }
}
struct MarkedRaw<'a>(&'a Value);
impl Serialize for MarkedRaw<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let Some(map) = self.0.as_object() else { return self.0.serialize(s); };
        let len = map.len() + usize::from(!map.contains_key("cache_control"));
        let mut out = s.serialize_map(Some(len))?;
        let mut emitted = false;
        for (k, v) in map {
            if k == "cache_control" { continue; }
            if !emitted && k.as_str() > "cache_control" {
                out.serialize_entry("cache_control", &EPHEMERAL)?;
                emitted = true;
            }
            out.serialize_entry(k, v)?;
        }
        if !emitted {
            out.serialize_entry("cache_control", &EPHEMERAL)?;
        }
        out.end()
    }
}
struct MarkedBlock<'a> {
    block: &'a WireBlock,
    cache: bool,
}
impl Serialize for MarkedBlock<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let cc = self.cache.then_some(EPHEMERAL);
        match self.block {
            WireBlock::Text(text) => {
                #[derive(Serialize)]
                struct B<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cache_control: Option<EphemeralCache>,
                    text: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                B { cache_control: cc, text, kind: "text" }.serialize(s)
            }
            WireBlock::ToolResult { tool_use_id, content } => {
                #[derive(Serialize)]
                struct B<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cache_control: Option<EphemeralCache>,
                    content: &'a ToolResultContent,
                    tool_use_id: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                B { cache_control: cc, content, tool_use_id, kind: "tool_result" }.serialize(s)
            }
            WireBlock::ToolUse { id, name, input } => {
                #[derive(Serialize)]
                struct B<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cache_control: Option<EphemeralCache>,
                    id: &'a str,
                    input: &'a Value,
                    name: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                B { cache_control: cc, id, input, name, kind: "tool_use" }.serialize(s)
            }
            WireBlock::Raw(v) => if self.cache { MarkedRaw(v).serialize(s) } else { v.serialize(s) },
        }
    }
}
struct PendingMsg {
    role: &'static str,
    content: Vec<WireBlock>,
    output_config: Option<AnthOutputConfig>,
}
struct MarkedBlocks<'a> {
    blocks: &'a [WireBlock],
    mark_a: Option<usize>,
    mark_b: Option<usize>,
}
impl Serialize for MarkedBlocks<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(self.blocks.len()))?;
        for (i, block) in self.blocks.iter().enumerate() {
            let cache = self.mark_a == Some(i) || self.mark_b == Some(i);
            seq.serialize_element(&MarkedBlock { block, cache })?;
        }
        seq.end()
    }
}
#[derive(Serialize)]
struct MarkedMsg<'a> {
    content: MarkedBlocks<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthOutputConfig>,
    role: &'static str,
}
impl PendingMsg {
    fn marked(&self, mark_a: Option<usize>, mark_b: Option<usize>) -> MarkedMsg<'_> {
        MarkedMsg {
            content: MarkedBlocks { blocks: &self.content, mark_a, mark_b },
            output_config: self.output_config,
            role: self.role,
        }
    }
}

struct PrefixState {
    prefix: Context, wire_bytes: Vec<u8>, last: Option<PendingMsg>,
    ms_range: Option<(usize, usize)>, ms_marked: Vec<u8>, ms_in_last: Option<usize>,
    last_marked: Vec<u8>, final_digest: Option<ring::digest::Digest>, dirty: bool,
}
#[derive(Default)]
pub(super) struct PrefixCache {
    key: (String, bool), tools_arc: Option<Arc<ParsedTools>>, sys_fp: u64,
    sys_marked: Vec<u8>, changes: Vec<(usize, ReasoningEffort)>, fps: Vec<u64>, state: Option<PrefixState>,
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
#[cfg(test)]
pub(super) fn serialize_with_prefix(
    client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str,
) -> Result<(Vec<u8>, ring::digest::Digest, bool), String> {
    serialize_with_prefix_clean(client, messages, limit, tools, 0)
}
pub(super) fn serialize_with_prefix_clean(
    client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str, clean_prefix_len: usize,
) -> Result<(Vec<u8>, ring::digest::Digest, bool), String> {
    let (origin, (effort, changes)) = (client.origin_arc(), client.effort_plan(messages));
    let parsed_tools = parse_tools(tools)?;
    let (fn_bytes, fn_raw) = (&parsed_tools.0, parsed_tools.1.as_deref());
    let mut cache = client.anthropic_prefix.lock().unwrap_or_else(|e| e.into_inner());
    let n = cache.fps.len();
    let ch_ok = changes.iter().take_while(|(at, _)| *at < n).eq(&cache.changes);
    let key_base = cache.state.is_some()
        && cache.key.0 == origin.as_ref()
        && cache.key.1 == client.images
        && cache.tools_arc.as_ref().is_some_and(|t| Arc::ptr_eq(t, &parsed_tools));
    let trusted = if key_base && ch_ok && messages.len() >= n { clean_prefix_len.min(n) } else { 0 };
    let sys_unchanged = trusted > 0
        && !messages[trusted..].iter().any(|m| m.role == "system" && m.content.as_deref().is_some_and(|t| !t.is_empty()));
    let sys_fp = if sys_unchanged {
        cache.sys_fp
    } else {
        messages.iter().filter(|m| m.role == "system" && m.content.as_deref().is_some_and(|t| !t.is_empty()))
            .fold(0x517c_c1b7_2722_0a95u64, |h, m| (h ^ m.wire_fp()).rotate_left(27).wrapping_mul(0xbf58_476d_1ce4_e5b9))
    };
    let hit = key_base
        && ch_ok
        && cache.sys_fp == sys_fp
        && messages.len() >= n
        && prefix_hit(&cache.fps[trusted..], &messages[trusted..n]);
    let start = if hit { n } else {
        let mut sys_blocks: Vec<SysBlock<'_>> = messages.iter()
            .filter(|m| m.role == "system")
            .filter_map(|m| m.content.as_deref().filter(|t| !t.is_empty()))
            .map(|text| SysBlock { cache_control: None, text, kind: "text" })
            .collect();
        let mut p = Context::new(&SHA256);
        p.update(b"native-prefix-v1\n");
        let _ = serde_json::to_writer(HashWriter(&mut p), &sys_blocks);
        p.update(b"\n");
        p.update(fn_bytes);
        let mut sys_marked = Vec::new();
        if let Some(last) = sys_blocks.last_mut() {
            last.cache_control = Some(EPHEMERAL);
            sys_marked.extend_from_slice(b",\"system\":");
            let _ = serde_json::to_writer(&mut sys_marked, &sys_blocks);
        }
        (cache.key, cache.tools_arc, cache.sys_fp, cache.sys_marked, cache.fps) = ((origin.to_string(), client.images), Some(Arc::clone(&parsed_tools)), sys_fp, sys_marked, Vec::new());
        cache.state = Some(PrefixState { prefix: p, wire_bytes: Vec::new(), last: None, ms_range: None, ms_marked: Vec::new(), ms_in_last: None, last_marked: Vec::new(), final_digest: None, dirty: true });
        0
    };
    let PrefixCache { state, fps, changes: c_changes, sys_marked, .. } = &mut *cache;
    let st = state.as_mut().unwrap();
    let appended: Result<(), String> = (|| {
        for (i, m) in messages.iter().enumerate().skip(start) {
            if m.role == "system" { continue; }
            let text = m.content.as_deref().unwrap_or_default();
            if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
                freeze_last(st)?;
                st.last = Some(PendingMsg {
                    role: "system",
                    content: Vec::new(),
                    output_config: Some(AnthOutputConfig { effort: *level }),
                });
                st.dirty = true;
            }
            let role: &'static str = match m.role.as_str() {
                "tool" | "user" => "user",
                "assistant" => "assistant",
                _ => return Err("unsupported Messages role".into()),
            };
            let mut blocks: Vec<WireBlock> = Vec::new();
            if let Some(raw) = m.reasoning_details.as_deref().filter(|_| role == "assistant" && m.reasoning_origin.as_deref() == Some(origin.as_ref())) {
                let mut stored: Value = serde_json::from_str(raw.get()).map_err(|_| "invalid stored Messages content")?;
                let mut at = st.prefix.clone();
                if let Some(last) = &st.last { hash_message(&mut at, last); }
                let matches = stored["content"].as_array().is_some_and(|c| {
                    stored["prefix"] == crate::text::hex(at.finish().as_ref()) && {
                        let t: String = c.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
                        let cs: Vec<_> = c.iter().filter(|b| b["type"] == "tool_use").collect();
                        let exp = m.tool_calls.as_deref().unwrap_or(&[]);
                        t == text && cs.len() == exp.len() && cs.iter().zip(exp).all(|(b, c)| {
                            b["id"] == c.id && b["name"] == c.function.name && serde_json::from_str::<Value>(&c.function.arguments).is_ok_and(|a| a == b["input"])
                        })
                    }
                });
                if matches {
                    let c = stored["content"].as_array_mut().unwrap();
                    validate_blocks(c)?;
                    blocks = c.drain(..).map(WireBlock::Raw).collect();
                }
            }
            if blocks.is_empty() {
                if m.role == "tool" {
                    let id = m.tool_call_id.as_deref().filter(|s| !s.is_empty()).ok_or("Messages tool result lacks call ID")?;
                    let content = match m.images.as_deref().filter(|_| client.images) {
                        Some(imgs) => ToolResultContent::Parts(image_content_parts(text, "text", imgs, |img| json!({"type":"image","source":{"type":"base64","media_type":img.mime,"data":img.data}}))),
                        None => ToolResultContent::Text(text.to_owned()),
                    };
                    blocks.push(WireBlock::ToolResult { tool_use_id: id.to_owned(), content });
                } else {
                    if !text.is_empty() && !(role == "assistant" && text.trim().is_empty()) { blocks.push(WireBlock::Text(text.to_owned())); }
                    for call in m.tool_calls.iter().flatten() {
                        let args = match serde_json::from_str::<Value>(&call.function.arguments) {
                            Ok(v) if v.is_object() => v, Ok(v) => json!({"_raw": v}), Err(_) => json!({}),
                        };
                        blocks.push(WireBlock::ToolUse { id: call.id.clone(), name: call.function.name.clone(), input: args });
                    }
                }
            }
            if !blocks.is_empty() {
                let base = if role == "user" && st.last.as_ref().is_some_and(|x| x.role == "user") {
                    let arr = &mut st.last.as_mut().unwrap().content;
                    let n = arr.len(); arr.extend(blocks); n
                } else {
                    freeze_last(st)?;
                    st.last = Some(PendingMsg { role, content: blocks, output_config: None });
                    0
                };
                if role == "user" {
                    if let Some(off) = st.last.as_ref().unwrap().content[base..].iter().rposition(WireBlock::is_milestone_text) {
                        st.ms_in_last = Some(base + off);
                    }
                }
                st.dirty = true;
            }
        }
        Ok(())
    })();
    if let Err(e) = appended { *state = None; return Err(e); }
    if st.dirty {
        let mut final_p = st.prefix.clone();
        if let Some(last) = &st.last { hash_message(&mut final_p, last); }
        st.final_digest = Some(final_p.finish());
        st.last_marked.clear();
        if let Some(last) = &st.last {
            let tail = last.content.len().checked_sub(1).filter(|&i| last.content[i].is_cacheable());
            serde_json::to_writer(&mut st.last_marked, &last.marked(st.ms_in_last, tail)).map_err(|_| "cannot serialize Messages request")?;
        }
        st.dirty = false;
    }
    let (digest, ms_active) = (st.final_digest.unwrap(), st.ms_range.filter(|_| st.ms_in_last.is_none()));
    let env = AnthEnv {
        max_tokens: limit,
        model: &client.model,
        output_config: effort.map(|effort| AnthOutputConfig { effort }),
        stream: true,
        temperature: client.temperature,
        tool_choice: fn_raw.is_some().then_some(AnthToolChoice { kind: "auto" }),
    };
    let mut buf = serde_json::to_vec(&env).map_err(|_| "cannot serialize Messages request")?;
    buf.reserve(sys_marked.len() + st.wire_bytes.len() + st.ms_marked.len() + st.last_marked.len() + fn_raw.map_or(0, |t| 9 + t.len()) + 16);
    buf.pop();
    for s in [sys_marked.as_slice(), b",\"messages\":["] { buf.extend_from_slice(s); }
    match ms_active {
        Some((lo, hi)) => for s in [&st.wire_bytes[..lo], &st.ms_marked, &st.wire_bytes[hi..]] { buf.extend_from_slice(s); },
        None => buf.extend_from_slice(&st.wire_bytes),
    }
    if !st.last_marked.is_empty() {
        if !st.wire_bytes.is_empty() { buf.push(b','); }
        buf.extend_from_slice(&st.last_marked);
    }
    buf.push(b']');
    if let Some(t) = fn_raw { buf.extend_from_slice(b",\"tools\":"); buf.extend_from_slice(t); }
    buf.push(b'}');
    fps.extend(messages[start..].iter().map(ChatMessage::wire_fp));
    let has_changes = !changes.is_empty();
    *c_changes = changes;
    Ok((buf, digest, has_changes))
}
struct HashWriter<'a>(&'a mut Context);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.0.update(buf); Ok(buf.len()) }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}
fn hash_message(hash: &mut Context, value: &PendingMsg) {
    let _ = serde_json::to_writer(HashWriter(hash), &value.marked(None, None));
    hash.update(b"\n");
}
fn freeze_last(st: &mut PrefixState) -> Result<(), String> {
    let Some(last) = st.last.take() else { return Ok(()) };
    if !st.wire_bytes.is_empty() { st.wire_bytes.push(b','); }
    let lo = st.wire_bytes.len();
    serde_json::to_writer(&mut st.wire_bytes, &last.marked(None, None)).map_err(|_| "cannot serialize Messages item")?;
    let hi = st.wire_bytes.len();
    st.prefix.update(&st.wire_bytes[lo..hi]); st.prefix.update(b"\n");
    if let Some(bi) = st.ms_in_last.take() {
        st.ms_marked.clear();
        serde_json::to_writer(&mut st.ms_marked, &last.marked(Some(bi), None)).map_err(|_| "cannot serialize Messages item")?;
        st.ms_range = Some((lo, hi));
    }
    Ok(())
}
fn is_cut(reason: Option<&str>) -> bool { matches!(reason, Some("max_tokens" | "model_context_window_exceeded")) }
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn check_blocks(blocks: &[BlockKind]) -> Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    for b in blocks {
        if !b.is_valid() || matches!(b, BlockKind::ToolUse { id, .. } if !ids.insert(id.as_str())) {
            return Err("invalid or unsupported Messages content block".into());
        }
    }
    if ids.len() > MAX_TOOL_CALLS { return Err("Messages exceeded the tool-call limit".into()); }
    Ok(())
}
fn validate_blocks(blocks: &[Value]) -> Result<(), String> {
    let bs: Vec<_> = blocks.iter().cloned().map(BlockKind::from_value).collect::<Result<_, _>>()
        .map_err(|_| "invalid or unsupported Messages content block")?;
    check_blocks(&bs)
}
enum BlockKind { Text(String), Thinking { thinking: String, signature: Option<String> }, RedactedThinking(Value), ToolUse { id: String, name: String, input: Value, arguments: String } }
impl BlockKind {
    fn from_value(mut v: Value) -> Result<Self, &'static str> {
        match v["type"].as_str() {
            Some("text") => Ok(Self::Text(v["text"].as_str().ok_or("invalid Messages text")?.into())),
            Some("thinking") => Ok(Self::Thinking {
                thinking: v["thinking"].as_str().ok_or("invalid Messages thinking")?.into(),
                signature: match v.get("signature") { None => None, Some(Value::String(s)) => Some(s.clone()), Some(Value::Null) => Some(String::new()), _ => return Err("invalid Messages block field") },
            }),
            Some("redacted_thinking") => Ok(Self::RedactedThinking(v)),
            Some("tool_use") => Ok(Self::ToolUse { id: v["id"].as_str().unwrap_or_default().into(), name: v["name"].as_str().unwrap_or_default().into(), input: v["input"].take(), arguments: String::new() }),
            _ => Err("unsupported Messages content block"),
        }
    }
    fn is_valid(&self) -> bool {
        match self {
            Self::Text(_) => true, Self::Thinking { signature, .. } => signature.as_deref().is_none_or(|s| !s.is_empty()),
            Self::RedactedThinking(v) => v["data"].as_str().is_some_and(|s| !s.is_empty()),
            Self::ToolUse { id, name, input, .. } => !id.is_empty() && valid_name(name) && input.is_object(),
        }
    }
}
impl Serialize for BlockKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::RedactedThinking(v) => v.serialize(s),
            Self::Text(text) => {
                #[derive(Serialize)]
                struct B<'a> { text: &'a str, #[serde(rename = "type")] kind: &'static str }
                B { text, kind: "text" }.serialize(s)
            }
            Self::Thinking { thinking, signature } => {
                #[derive(Serialize)]
                struct B<'a> {
                    #[serde(skip_serializing_if = "Option::is_none")]
                    signature: Option<&'a str>,
                    thinking: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                B { signature: signature.as_deref(), thinking, kind: "thinking" }.serialize(s)
            }
            Self::ToolUse { id, name, input, .. } => {
                #[derive(Serialize)]
                struct B<'a> {
                    id: &'a str,
                    input: &'a Value,
                    name: &'a str,
                    #[serde(rename = "type")]
                    kind: &'static str,
                }
                B { id, input, name, kind: "tool_use" }.serialize(s)
            }
        }
    }
}
fn complete(blocks: Vec<BlockKind>, reason: &str, usage: Value, prefix: Option<&ring::digest::Digest>) -> Result<CompletionResult, String> {
    check_blocks(&blocks)?;
    let mut reply = cancelled_response();
    reply.finish_reason = match reason {
        "end_turn" | "stop_sequence" => "stop", "refusal" => "refusal", "tool_use" => "tool_calls",
        "max_tokens" | "model_context_window_exceeded" => "length", _ => return Err("Messages returned an unsupported stop reason".into()),
    }.into();
    let mut has_thinking = false;
    for b in &blocks {
        match b {
            BlockKind::Text(t) => reply.content.push_str(t),
            BlockKind::Thinking { .. } | BlockKind::RedactedThinking(_) => has_thinking = true,
            BlockKind::ToolUse { id, name, input, .. } => reply.tool_calls.push(make_tool_call(id.clone(), name.clone(), input.to_string(), None)),
        }
    }
    if reason == "tool_use" && reply.tool_calls.is_empty() { return Err("Messages stopped for tool use without a call".into()); }
    let cut = is_cut(Some(reason));
    if reason != "tool_use" && !cut && !reply.tool_calls.is_empty() { return Err("Messages returned tool calls without a tool-use stop".into()); }
    reply.calls_complete = cut && !reply.tool_calls.is_empty();
    if has_thinking {
        #[derive(Serialize)] struct Stamped<'a> { prefix: String, content: &'a [BlockKind] }
        reply.reasoning_details = Some(match prefix {
            Some(p) => serde_json::value::to_raw_value(&Stamped { prefix: crate::text::hex(p.as_ref()), content: &blocks }).map_err(|_| "cannot preserve Messages content")?,
            None => serde_json::value::to_raw_value(&blocks).map_err(|_| "invalid Messages reasoning")?,
        });
    }
    reply.usage = parse_usage(&usage);
    Ok(reply)
}
struct Block { kind: BlockKind, closed: bool }
#[derive(Default)]
struct StreamState {
    started: bool,
    blocks: Vec<Block>,
    ready_ids: std::collections::HashSet<String>,
    reason: Option<String>,
    usage: Value,
    dropped_cut_tool_use: bool,
    dropped_cut_thinking: bool,
}
#[derive(Deserialize)]
struct AnthDelta<'a> { #[serde(rename = "type", borrow)] kind: Cow<'a, str>, index: usize, #[serde(borrow)] delta: AnthD<'a> }
#[derive(Deserialize)]
struct AnthD<'a> {
    #[serde(rename = "type", borrow)] kind: Cow<'a, str>,
    #[serde(default, borrow)] text: Option<Cow<'a, str>>, #[serde(default, borrow)] thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)] signature: Option<Cow<'a, str>>, #[serde(default, borrow)] partial_json: Option<Cow<'a, str>>,
}
#[inline]
fn fast_anth_delta(data: &[u8]) -> Option<(usize, u8, &str)> {
    let rest = data.strip_prefix(b"{\"type\":\"content_block_delta\",\"index\":")?;
    let after = fast_uint(rest)?;
    let idx = std::str::from_utf8(&rest[..rest.len() - after.len()]).ok()?.parse().ok()?;
    let d = after.strip_prefix(b",\"delta\":{\"type\":\"")?;
    let (k, r) = if let Some(r) = d.strip_prefix(b"text_delta\",\"text\":\"") { (0u8, r) }
        else if let Some(r) = d.strip_prefix(b"thinking_delta\",\"thinking\":\"") { (1, r) }
        else if let Some(r) = d.strip_prefix(b"signature_delta\",\"signature\":\"") { (2, r) }
        else { (3, d.strip_prefix(b"input_json_delta\",\"partial_json\":\"")?) };
    let (v, tail) = fast_plain_str(r)?;
    (tail == b"}}").then_some((idx, k, v))
}
impl StreamState {
    fn try_delta(&mut self, data: &[u8], finder: &memchr::memmem::Finder<'_>, r: &mut CompletionResult, on: &mut impl FnMut(StreamDelta), p: &mut bool) -> Result<bool, String> {
        let (idx, kind, owned, fast) = if let Some((i, k, v)) = fast_anth_delta(data) { (i, k, None, Some(v)) } else {
            let Some(ev) = finder.find(data).and_then(|_| serde_json::from_slice::<AnthDelta>(data).ok()) else { return Ok(false); };
            if ev.kind != "content_block_delta" { return Ok(false); }
            let (k, v) = match ev.delta.kind.as_ref() {
                "text_delta" => (0u8, ev.delta.text), "thinking_delta" => (1, ev.delta.thinking),
                "signature_delta" => (2, ev.delta.signature), "input_json_delta" => (3, ev.delta.partial_json), _ => (4, None),
            };
            (ev.index, k, v, None)
        };
        if is_cut(self.reason.as_deref()) { return Ok(true); }
        let b = self.blocks.get_mut(idx).filter(|b| !b.closed).ok_or("Messages delta for absent or closed block")?;
        let val = || fast.or(owned.as_deref()).ok_or("invalid Messages delta value");
        match (&mut b.kind, kind) {
            (BlockKind::Text(s), 0) => {
                let v = val()?;
                if s.is_empty() { s.reserve(1024); }
                if r.content.is_empty() { r.content.reserve(1024); }
                s.push_str(v); r.content.push_str(v); on(StreamDelta::Content(v.to_owned()));
            }
            (BlockKind::Thinking { thinking, .. }, 1) => { let v = val()?; if thinking.is_empty() { thinking.reserve(1024); } thinking.push_str(v); *p |= !v.is_empty(); on(StreamDelta::Reasoning(v.to_owned())); }
            (BlockKind::Thinking { signature, .. }, 2) => signature.get_or_insert_with(String::new).push_str(val()?),
            (BlockKind::ToolUse { arguments, .. }, 3) => arguments.push_str(val()?),
            _ => return Err("unsupported Messages block delta".into()),
        }
        Ok(true)
    }
    fn apply(&mut self, event: &mut Value, reply: &mut CompletionResult, on_delta: &mut impl FnMut(StreamDelta), partial: &mut bool) -> Result<(), String> {
        match event["type"].as_str() {
            Some("message_start") => {
                let m = &event["message"];
                if self.started || m["role"] != "assistant" || m["content"].as_array().is_none_or(|a| !a.is_empty()) { return Err("invalid Messages message_start".into()); }
                (self.started, self.usage) = (true, event["message"]["usage"].take());
            }
            Some("content_block_start") => {
                let bt = event["content_block"]["type"].as_str();
                if !self.started || self.reason.is_some() || event["index"].as_u64() != Some(self.blocks.len() as u64)
                    || (self.blocks.iter().any(|b| !b.closed) && matches!(bt, Some("text" | "thinking"))) || self.blocks.len() >= MAX_TOOL_CALLS * 4
                { return Err("invalid Messages block index or order".into()); }
                let kind = BlockKind::from_value(event["content_block"].take())?;
                match &kind {
                    BlockKind::Text(t) => { reply.content.push_str(t); if !t.is_empty() { on_delta(StreamDelta::Content(t.clone())); } }
                    BlockKind::Thinking { thinking, .. } => *partial |= !thinking.is_empty(),
                    BlockKind::RedactedThinking(_) | BlockKind::ToolUse { .. } => *partial = true,
                }
                self.blocks.push(Block { kind, closed: false });
            }
            Some("content_block_delta" | "content_block_stop") if is_cut(self.reason.as_deref()) => {}
            Some("content_block_delta" | "content_block_stop") => {
                let idx = event["index"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or("invalid Messages block index")?;
                let b = self.blocks.get_mut(idx).filter(|b| !b.closed).ok_or("Messages delta for absent or closed block")?;
                if event["type"] != "content_block_stop" { return Err("invalid Messages delta value".into()); }
                if let BlockKind::ToolUse { input, arguments, .. } = &mut b.kind {
                    if !arguments.is_empty() { *input = serde_json::from_str(arguments).map_err(|_| "invalid Messages tool JSON")?; }
                }
                if !b.kind.is_valid() { return Err("invalid or unsupported Messages content block".into()); }
                b.closed = true;
                if let BlockKind::ToolUse { id, name, input, .. } = &b.kind {
                    if self.ready_ids.len() < MAX_TOOL_CALLS && !self.ready_ids.contains(id) {
                        if let Some(tc) = try_ready_tool_call(id, name, &input.to_string()) {
                            self.ready_ids.insert(id.clone());
                            on_delta(StreamDelta::ToolCallReady(tc));
                        }
                    }
                }
            }
            Some("message_delta") => {
                let stop = event["delta"]["stop_reason"].as_str();
                if self.started && is_cut(stop) {
                    self.blocks.retain_mut(|b| {
                        b.closed |= matches!(b.kind, BlockKind::Text(_));
                        self.dropped_cut_tool_use |= !b.closed && matches!(b.kind, BlockKind::ToolUse { .. });
                        self.dropped_cut_thinking |= !b.closed && matches!(b.kind, BlockKind::Thinking { .. } | BlockKind::RedactedThinking(_));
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
    resp: reqwest::Response, cancelled: &CancelToken, idle: Duration, prefix: Option<&ring::digest::Digest>, on_delta: &mut impl FnMut(StreamDelta), partial: &mut bool,
) -> (CompletionResult, Option<Unfinished>) {
    let close = conn_closes(&resp);
    let mut reply = CompletionResult { finish_reason: TRUNCATED.into(), ..Default::default() };
    let request_id = header_str(&resp, "request-id").map(str::to_owned);
    let failure = |error: &Value| {
        let mut f = server_failure(error, &error.to_string());
        f.retryable |= error["type"] == "api_error";
        append_request_id(&mut f.message, request_id.as_deref());
        Some(Unfinished::Failed(f))
    };
    if header_str(&resp, "content-type").is_some_and(|v| v.contains("application/json")) {
        let bytes = match read_body(resp, cancelled, idle).await { Ok(Some(b)) => b, Ok(None) => return (cancelled_response(), None), Err(e) => return (reply, fatal(e)) };
        let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else { return (reply, fatal("invalid Messages JSON")); };
        if let Some(error) = v.get("error") { return (reply, failure(error)); }
        if v["type"] != "message" || v["role"] != "assistant" { return (reply, fatal("invalid Messages response envelope")); }
        let Some(bs) = v["content"].as_array_mut() else { return (reply, fatal("Messages response lacks content")); };
        let blocks = match bs.drain(..).map(BlockKind::from_value).collect::<Result<Vec<_>, _>>() { Ok(b) => b, Err(e) => return (reply, fatal(e)) };
        let usage = v["usage"].take();
        return match complete(blocks, v["stop_reason"].as_str().unwrap_or(""), usage, prefix) {
            Ok(done) => {
                if !done.content.is_empty() { on_delta(StreamDelta::Content(done.content.clone())); }
                if cancelled.is_cancelled() { (CompletionResult { content: done.content, finish_reason: "cancelled".into(), ..reply }, None) } else { (done, None) }
            }
            Err(e) => (reply, fatal(e)),
        };
    }
    static DELTA_FINDER: std::sync::OnceLock<memchr::memmem::Finder<'static>> = std::sync::OnceLock::new();
    let delta_finder = DELTA_FINDER.get_or_init(|| memchr::memmem::Finder::new(b"\"content_block_delta\""));
    let (mut stream, mut events, mut received, mut st) = (resp.bytes_stream(), SseEvents::default(), 0usize, StreamState::default());
    loop {
        match feed_sse(&mut stream, &mut events, cancelled, idle, &mut received, "Messages stream ended before message_stop").await {
            SseFeed::Fed => {}
            SseFeed::Cancelled => { reply.finish_reason = "cancelled".into(); return (reply, None); }
            SseFeed::OverLimit => return (reply, None),
            SseFeed::Ended(u) => { reply.usage = parse_usage(&st.usage).filter(|_| st.started); return (reply, Some(u)); }
        }
        while let Some(data) = events.next_event() {
            let is_stop = match st.try_delta(data, delta_finder, &mut reply, on_delta, partial) {
                Ok(true) => false,
                Err(e) => return (reply, fatal(e)),
                Ok(false) if data == b"{\"type\":\"message_stop\"}" => true,
                Ok(false) => {
                    let Ok(mut event) = serde_json::from_slice::<Value>(data) else { return (reply, fatal("invalid Messages event")); };
                    let applied = st.apply(&mut event, &mut reply, on_delta, partial);
                    if cancelled.is_cancelled() { reply.finish_reason = "cancelled".into(); return (reply, None); }
                    if let Err(e) = applied { return (reply, fatal(e)); }
                    if event["type"] == "error" { return (reply, failure(&event["error"])); }
                    event["type"] == "message_stop"
                }
            };
            if cancelled.is_cancelled() { reply.finish_reason = "cancelled".into(); return (reply, None); }
            if is_stop {
                if !st.started || st.blocks.iter().any(|b| !b.closed) { return (reply, fatal("Messages stopped before blocks completed")); }
                if !close { drain(stream); }
                return match complete(st.blocks.into_iter().map(|b| b.kind).collect(), st.reason.as_deref().unwrap_or(""), st.usage, prefix) {
                    Ok(mut done) => { (done.dropped_cut_tool_use, done.dropped_cut_thinking) = (st.dropped_cut_tool_use, st.dropped_cut_thinking); (done, None) }
                    Err(e) => (reply, fatal(e)),
                };
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn serialize_with_prefix_for_test(
        client: &ChatClient, messages: &[ChatMessage], limit: usize, tools: &str,
    ) -> Result<(Vec<u8>, Vec<u8>, bool), String> {
        let (b, d, ch) = serialize_with_prefix(client, messages, limit, tools)?;
        Ok((b, d.as_ref().to_vec(), ch))
    }

    pub(crate) fn fast_anth_delta_for_test(data: &[u8]) -> Option<(usize, u8, &str)> {
        fast_anth_delta(data)
    }

    pub(crate) fn run_stream_events_for_test(
        events: &[&[u8]],
        prefix: Option<&ring::digest::Digest>,
    ) -> Result<(CompletionResult, Vec<String>, Vec<String>, bool), String> {
        let finder = memchr::memmem::Finder::new(b"\"content_block_delta\"");
        let (mut st, mut reply, mut partial) = (StreamState::default(), CompletionResult::default(), false);
        let (mut texts, mut thoughts) = (Vec::new(), Vec::new());
        let mut on = |d: StreamDelta| match d {
            StreamDelta::Content(s) => texts.push(s),
            StreamDelta::Reasoning(s) => thoughts.push(s),
            _ => {}
        };
        for &data in events {
            let is_stop = match st.try_delta(data, &finder, &mut reply, &mut on, &mut partial)? {
                true => false,
                false if data == b"{\"type\":\"message_stop\"}" => true,
                false => {
                    let mut ev: Value = serde_json::from_slice(data).map_err(|_| "invalid Messages event")?;
                    st.apply(&mut ev, &mut reply, &mut on, &mut partial)?;
                    ev["type"] == "message_stop"
                }
            };
            if is_stop {
                if !st.started || st.blocks.iter().any(|b| !b.closed) {
                    return Err("Messages stopped before blocks completed".into());
                }
                let mut done = complete(st.blocks.into_iter().map(|b| b.kind).collect(), st.reason.as_deref().unwrap_or(""), st.usage, prefix)?;
                (done.dropped_cut_tool_use, done.dropped_cut_thinking) = (st.dropped_cut_tool_use, st.dropped_cut_thinking);
                return Ok((done, texts, thoughts, partial));
            }
        }
        Err("Messages stream ended before message_stop".into())
    }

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
