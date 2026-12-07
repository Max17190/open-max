use super::*;
use ring::digest::{Context, SHA256};

#[derive(Serialize)]
struct AnthEnv<'a> {
    max_tokens: usize,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<EffortObj>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<TypeTag>,
}
enum BlockKind {
    Text(String),
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    RedactedThinking(Value),
    ToolUse {
        id: String,
        name: String,
        input: Value,
        arguments: String,
    },
    ToolResult {
        tool_use_id: String,
        content: TextOrParts<'static>,
    },
}
impl BlockKind {
    fn from_value(mut v: Value) -> Result<Self, &'static str> {
        match v["type"].as_str() {
            Some("text") => Ok(Self::Text(
                v["text"].as_str().ok_or("invalid Messages text")?.into(),
            )),
            Some("thinking") => Ok(Self::Thinking {
                thinking: v["thinking"]
                    .as_str()
                    .ok_or("invalid Messages thinking")?
                    .into(),
                signature: match v.get("signature") {
                    None => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(Value::Null) => Some(String::new()),
                    _ => return Err("invalid Messages block field"),
                },
            }),
            Some("redacted_thinking") => Ok(Self::RedactedThinking(v)),
            Some("tool_use") => {
                let (input, arguments) = match v["input"].take() {
                    v @ Value::Object(_) => (v, String::new()),
                    Value::Null => (json!({}), String::new()),
                    other => (json!({}), other.to_string()),
                };
                Ok(Self::ToolUse {
                    id: v["id"].as_str().unwrap_or_default().into(),
                    name: v["name"].as_str().unwrap_or_default().into(),
                    input,
                    arguments,
                })
            }
            _ => Err("unsupported Messages content block"),
        }
    }
    fn is_valid(&self) -> bool {
        match self {
            Self::Text(_) => true,
            Self::Thinking { signature, .. } => signature.as_deref().is_none_or(|s| !s.is_empty()),
            Self::RedactedThinking(v) => v["data"].as_str().is_some_and(|s| !s.is_empty()),
            Self::ToolUse { id, name, .. } => !id.is_empty() && valid_name(name),
            Self::ToolResult { .. } => false,
        }
    }
    fn is_cacheable(&self) -> bool {
        matches!(
            self,
            Self::Text(_) | Self::ToolResult { .. } | Self::ToolUse { .. }
        )
    }
    fn is_milestone_text(&self) -> bool {
        matches!(self, Self::Text(t) if t.starts_with(crate::compaction::MILESTONE_PREFIX))
    }
}
// Emits keys in strict alphabetical order to preserve Anthropic wire-prefix SHA-256 parity.
struct MarkedBlock<'a>(&'a BlockKind, bool);
impl Serialize for MarkedBlock<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if let BlockKind::RedactedThinking(v) = self.0 {
            return v.serialize(s);
        }
        let mut m = s.serialize_map(None)?;
        macro_rules! put { ($($k:literal => $v:expr),*) => {{ $(m.serialize_entry($k, $v)?;)* }}; }
        if self.1 {
            put!("cache_control" => &EPHEMERAL);
        }
        match self.0 {
            BlockKind::Text(t) => put!("text" => t, "type" => "text"),
            BlockKind::Thinking {
                thinking,
                signature,
            } => {
                if let Some(sig) = signature {
                    put!("signature" => sig);
                }
                put!("thinking" => thinking, "type" => "thinking");
            }
            BlockKind::ToolResult {
                tool_use_id,
                content,
            } => put!("content" => content, "tool_use_id" => tool_use_id, "type" => "tool_result"),
            BlockKind::ToolUse {
                id, name, input, ..
            } => put!("id" => id, "input" => input, "name" => name, "type" => "tool_use"),
            BlockKind::RedactedThinking(_) => unreachable!(),
        }
        m.end()
    }
}
impl Serialize for BlockKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        MarkedBlock(self, false).serialize(s)
    }
}
struct PendingMsg {
    role: &'static str,
    content: Vec<BlockKind>,
    output_config: Option<EffortObj>,
}
impl PendingMsg {
    fn write_to(&self, w: impl std::io::Write, a: Option<usize>, b: Option<usize>) -> Result<(), String> {
        struct Seq<'a>(&'a [BlockKind], Option<usize>, Option<usize>);
        impl Serialize for Seq<'_> {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_seq(self.0.iter().enumerate().map(|(i, b)| MarkedBlock(b, self.1 == Some(i) || self.2 == Some(i))))
            }
        }
        #[derive(Serialize)]
        struct Msg<'a> {
            content: Seq<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            output_config: Option<EffortObj>,
            role: &'static str,
        }
        let m = Msg { content: Seq(&self.content, a, b), output_config: self.output_config, role: self.role };
        serde_json::to_writer(w, &m).map_err(|_| "cannot serialize Messages request".into())
    }
}

#[derive(Default)]
pub(super) struct PrefixCache {
    wp: WirePrefix,
    tools_arc: Option<Arc<ParsedTools>>,
    sys_fp: u64,
    prefix: Option<Context>,
    last: Option<PendingMsg>,
    ms_range: Option<(usize, usize)>,
    ms_marked: Vec<u8>,
    ms_in_last: Option<usize>,
    last_marked: Vec<u8>,
    final_digest: Option<ring::digest::Digest>,
    dirty: bool,
}
impl PrefixCache {
    fn digest(&self) -> ring::digest::Digest {
        let mut p = self.prefix.as_ref().unwrap().clone();
        if let Some(last) = &self.last {
            let _ = last.write_to(HashWriter(&mut p), None, None);
            p.update(b"\n");
        }
        p.finish()
    }
    fn freeze_last(&mut self) -> Result<(), String> {
        let Some(last) = self.last.take() else {
            return Ok(());
        };
        if !self.wp.bytes.is_empty() {
            self.wp.bytes.push(b',');
        }
        let lo = self.wp.bytes.len();
        last.write_to(&mut self.wp.bytes, None, None)?;
        let hi = self.wp.bytes.len();
        let p = self.prefix.as_mut().unwrap();
        p.update(&self.wp.bytes[lo..hi]);
        p.update(b"\n");
        if let Some(bi) = self.ms_in_last.take() {
            self.ms_marked.clear();
            last.write_to(&mut self.ms_marked, Some(bi), None)?;
            self.ms_range = Some((lo, hi));
        }
        Ok(())
    }
    fn append(&mut self, msgs: &[ChatMessage], start: usize, (origin, images, changes): (&str, bool, &[(usize, ReasoningEffort)])) -> Result<(), String> {
        for (i, m) in msgs.iter().enumerate().skip(start) {
            if m.role == "system" {
                continue;
            }
            let text = m.content.as_deref().unwrap_or_default();
            if let Some((_, level)) = changes.iter().find(|(at, _)| *at == i) {
                self.freeze_last()?;
                self.last = Some(PendingMsg {
                    role: "system",
                    content: Vec::new(),
                    output_config: Some(EffortObj { effort: *level }),
                });
                self.dirty = true;
            }
            let role: &'static str = match m.role.as_str() {
                "tool" | "user" => "user",
                "assistant" => "assistant",
                _ => return Err("unsupported Messages role".into()),
            };
            let mut blocks = Vec::new();
            if let Some(raw) = m
                .reasoning_details
                .as_deref()
                .filter(|_| role == "assistant" && m.reasoning_origin.as_deref() == Some(origin))
            {
                let mut stored: Value = serde_json::from_str(raw.get())
                    .map_err(|_| "invalid stored Messages content")?;
                let matches = stored["content"].as_array().is_some_and(|cs| {
                    stored["prefix"] == crate::text::hex(self.digest().as_ref()) && {
                        let t: String = cs
                            .iter()
                            .filter(|b| b["type"] == "text")
                            .filter_map(|b| b["text"].as_str())
                            .collect();
                        let us: Vec<_> = cs.iter().filter(|b| b["type"] == "tool_use").collect();
                        let exp = m.tool_calls.as_deref().unwrap_or(&[]);
                        t == text
                            && us.len() == exp.len()
                            && us.iter().zip(exp).all(|(b, tc)| {
                                b["id"] == tc.id
                                    && b["name"] == tc.function.name
                                    && serde_json::from_str::<Value>(&tc.function.arguments)
                                        .is_ok_and(|a| a.is_object() && a == b["input"])
                            })
                    }
                });
                if matches {
                    let cs = stored["content"].as_array_mut().unwrap();
                    blocks = cs
                        .drain(..)
                        .map(BlockKind::from_value)
                        .collect::<Result<_, _>>()
                        .map_err(|_| "invalid or unsupported Messages content block")?;
                    check_blocks(&blocks)?;
                }
            }
            if blocks.is_empty() {
                if m.role == "tool" {
                    let id = m
                        .tool_call_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .ok_or("Messages tool result lacks call ID")?;
                    let content = tool_content_parts(
                        Cow::Owned(text.to_owned()),
                        "text",
                        m.images.as_deref().filter(|_| images),
                        |img| json!({"type":"image","source":{"type":"base64","media_type":img.mime,"data":img.data}}),
                    );
                    blocks.push(BlockKind::ToolResult {
                        tool_use_id: id.to_owned(),
                        content,
                    });
                } else {
                    if !text.is_empty() && !(role == "assistant" && text.trim().is_empty()) {
                        blocks.push(BlockKind::Text(text.to_owned()));
                    }
                    for call in m.tool_calls.iter().flatten() {
                        let input = match serde_json::from_str::<Value>(&call.function.arguments) {
                            Ok(v) if v.is_object() => v,
                            Ok(v) => json!({"_raw": v}),
                            Err(_) => json!({}),
                        };
                        blocks.push(BlockKind::ToolUse {
                            id: call.id.clone(),
                            name: call.function.name.clone(),
                            input,
                            arguments: String::new(),
                        });
                    }
                }
            }
            if !blocks.is_empty() {
                let base = if role == "user" && self.last.as_ref().is_some_and(|x| x.role == "user")
                {
                    let arr = &mut self.last.as_mut().unwrap().content;
                    let n = arr.len();
                    arr.extend(blocks);
                    n
                } else {
                    self.freeze_last()?;
                    self.last = Some(PendingMsg {
                        role,
                        content: blocks,
                        output_config: None,
                    });
                    0
                };
                if role == "user" {
                    if let Some(off) = self.last.as_ref().unwrap().content[base..]
                        .iter()
                        .rposition(BlockKind::is_milestone_text)
                    {
                        self.ms_in_last = Some(base + off);
                    }
                }
                self.dirty = true;
            }
        }
        Ok(())
    }
}
type ParsedTools = (Vec<u8>, Option<Vec<u8>>);
fn parse_tools(tools: &str) -> Result<Arc<ParsedTools>, String> {
    static CACHE: ToolCache<ParsedTools> = OnceLock::new();
    cached_tools(&CACHE, tools, |raw| {
        let mut fns = Vec::new();
        for s in serde_json::from_str::<Vec<Value>>(raw).map_err(|_| "invalid frozen tools")? {
            let f = &s["function"];
            let name = f["name"]
                .as_str()
                .filter(|n| valid_name(n))
                .ok_or("invalid Messages tool name")?;
            if !f["parameters"].is_object() {
                return Err("invalid Messages tool schema".into());
            }
            let mut t = json!({"name": name, "input_schema": f["parameters"]});
            if let Some(d) = f.get("description") {
                t["description"] = d.clone();
            }
            fns.push(t);
        }
        let mut bytes = serde_json::to_vec(&fns).map_err(|_| "invalid Messages tool schema")?;
        let raw_fns = (!fns.is_empty()).then(|| bytes.clone());
        bytes.push(b'\n');
        Ok((bytes, raw_fns))
    })
}
fn is_sys(m: &ChatMessage) -> bool {
    m.role == "system" && m.content.as_deref().is_some_and(|t| !t.is_empty())
}
#[cfg(test)]
pub(crate) fn serialize(
    c: &ChatClient,
    m: &[ChatMessage],
    l: usize,
    t: &str,
) -> Result<Vec<u8>, String> {
    Ok(serialize_clean(c, m, l, t, 0)?.0)
}
#[cfg(test)]
pub(super) fn serialize_with_prefix(
    c: &ChatClient,
    m: &[ChatMessage],
    l: usize,
    t: &str,
) -> Result<(Vec<u8>, ring::digest::Digest, bool), String> {
    serialize_clean(c, m, l, t, 0)
}
pub(super) fn serialize_clean(
    c: &ChatClient,
    msgs: &[ChatMessage],
    limit: usize,
    tools: &str,
    clean: usize,
) -> Result<(Vec<u8>, ring::digest::Digest, bool), String> {
    let (origin, (effort, changes)) = (c.origin_arc(), c.effort_plan(msgs));
    let parsed_tools = parse_tools(tools)?;
    let (fn_bytes, fn_raw) = (&parsed_tools.0, parsed_tools.1.as_deref());
    let mut guard = crate::lock(&c.anthropic_prefix);
    let cache = &mut *guard;
    let flags = u8::from(c.images);
    let trusted = cache
        .prefix
        .as_ref()
        .filter(|_| {
            cache
                .tools_arc
                .as_ref()
                .is_some_and(|t| Arc::ptr_eq(t, &parsed_tools))
        })
        .and_then(|_| {
            cache
                .wp
                .trusted_len(&origin, flags, msgs.len(), &changes, clean)
        });
    let sys_fp = if trusted.is_some_and(|t| t > 0 && !msgs[t..].iter().any(is_sys)) {
        cache.sys_fp
    } else {
        msgs.iter()
            .filter(|m| is_sys(m))
            .fold(0x517c_c1b7_2722_0a95u64, |h, m| {
                (h ^ m.wire_fp())
                    .rotate_left(27)
                    .wrapping_mul(0xbf58_476d_1ce4_e5b9)
            })
    };
    let n = cache.wp.fps.len();
    let start = if trusted
        .is_some_and(|t| cache.sys_fp == sys_fp && prefix_hit(&cache.wp.fps[t..], &msgs[t..n]))
    {
        n
    } else {
        let mut sys: Vec<_> = msgs
            .iter()
            .filter(|m| is_sys(m))
            .map(|m| MarkedText {
                cache_control: None,
                text: m.content.as_deref().unwrap(),
                kind: "text",
            })
            .collect();
        let mut p = Context::new(&SHA256);
        p.update(b"native-prefix-v1\n");
        let _ = serde_json::to_writer(HashWriter(&mut p), &sys);
        p.update(b"\n");
        p.update(fn_bytes);
        let mut head = Vec::new();
        if let Some(last) = sys.last_mut() {
            last.cache_control = Some(EPHEMERAL);
            head.extend_from_slice(b",\"system\":");
            let _ = serde_json::to_writer(&mut head, &sys);
        }
        *cache = PrefixCache {
            wp: WirePrefix {
                key: (origin.to_string(), flags),
                head,
                ..Default::default()
            },
            tools_arc: Some(Arc::clone(&parsed_tools)),
            sys_fp,
            prefix: Some(p),
            dirty: true,
            ..Default::default()
        };
        0
    };
    if let Err(e) = cache.append(msgs, start, (&origin, c.images, &changes)) {
        cache.prefix = None;
        return Err(e);
    }
    if cache.dirty {
        cache.final_digest = Some(cache.digest());
        cache.last_marked.clear();
        if let Some(last) = &cache.last {
            let tail = last
                .content
                .len()
                .checked_sub(1)
                .filter(|&i| last.content[i].is_cacheable());
            last.write_to(&mut cache.last_marked, cache.ms_in_last, tail)?;
        }
        cache.dirty = false;
    }
    let env = AnthEnv {
        max_tokens: limit,
        model: &c.model,
        output_config: effort.map(|effort| EffortObj { effort }),
        stream: true,
        temperature: c.temperature,
        tool_choice: fn_raw.is_some().then_some(TypeTag { kind: "auto" }),
    };
    let raw: [&[u8]; 3] = match cache.ms_range.filter(|_| cache.ms_in_last.is_none()) {
        Some((lo, hi)) => [
            &cache.wp.bytes[..lo],
            &cache.ms_marked,
            &cache.wp.bytes[hi..],
        ],
        None => [&cache.wp.bytes, &[], &[]],
    };
    let buf = splice_body(&env, &[&cache.wp.head, b",\"messages\":["], &raw, &[&cache.last_marked], fn_raw)?;
    let has_changes = !changes.is_empty();
    cache.wp.commit(&msgs[start..], changes);
    Ok((buf, cache.final_digest.unwrap(), has_changes))
}
struct HashWriter<'a>(&'a mut Context);
impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn is_cut(reason: Option<&str>) -> bool {
    matches!(reason, Some("max_tokens" | "model_context_window_exceeded"))
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
fn check_blocks(blocks: &[BlockKind]) -> Result<(), String> {
    let mut ids = HashSet::new();
    for b in blocks {
        if !b.is_valid() || matches!(b, BlockKind::ToolUse { id, .. } if !ids.insert(id.as_str())) {
            return Err("invalid or unsupported Messages content block".into());
        }
    }
    if ids.len() > MAX_TOOL_CALLS {
        return Err("Messages exceeded the tool-call limit".into());
    }
    Ok(())
}
fn complete(
    blocks: Vec<BlockKind>,
    reason: &str,
    usage: Value,
    prefix: Option<&ring::digest::Digest>,
) -> Result<CompletionResult, String> {
    check_blocks(&blocks)?;
    let finish_reason = match reason {
        "end_turn" | "stop_sequence" => "stop",
        "refusal" => "refusal",
        "tool_use" => "tool_calls",
        "max_tokens" | "model_context_window_exceeded" => "length",
        _ => return Err("Messages returned an unsupported stop reason".into()),
    }
    .into();
    let mut reply = CompletionResult {
        finish_reason,
        usage: parse_usage(&usage),
        ..Default::default()
    };
    let mut has_thinking = false;
    for b in &blocks {
        match b {
            BlockKind::Text(t) => reply.content.push_str(t),
            BlockKind::Thinking { .. } | BlockKind::RedactedThinking(_) => has_thinking = true,
            BlockKind::ToolUse { id, name, input, arguments } => {
                let raw = if arguments.is_empty() { input.to_string() } else { arguments.clone() };
                reply.tool_calls.push(make_tool_call(id.clone(), name.clone(), raw, None));
            }
            BlockKind::ToolResult { .. } => {}
        }
    }
    if reason == "tool_use" && reply.tool_calls.is_empty() {
        return Err("Messages stopped for tool use without a call".into());
    }
    let cut = is_cut(Some(reason));
    if reason != "tool_use" && !cut && !reply.tool_calls.is_empty() {
        return Err("Messages returned tool calls without a tool-use stop".into());
    }
    reply.calls_complete = cut && !reply.tool_calls.is_empty();
    if has_thinking {
        #[derive(Serialize)]
        struct Stamped<'a> {
            prefix: String,
            content: &'a [BlockKind],
        }
        reply.reasoning_details = Some(match prefix {
            Some(p) => serde_json::value::to_raw_value(&Stamped {
                prefix: crate::text::hex(p.as_ref()),
                content: &blocks,
            })
            .map_err(|_| "cannot preserve Messages content")?,
            None => serde_json::value::to_raw_value(&blocks)
                .map_err(|_| "invalid Messages reasoning")?,
        });
    }
    Ok(reply)
}
struct Block {
    kind: BlockKind,
    closed: bool,
}
#[derive(Default)]
struct StreamState {
    started: bool,
    blocks: Vec<Block>,
    ready_ids: HashSet<String>,
    reason: Option<String>,
    usage: Value,
    dropped_cut_tool_use: bool,
    dropped_cut_thinking: bool,
}
#[derive(Deserialize)]
struct AnthDelta<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    index: usize,
    #[serde(borrow)]
    delta: AnthD<'a>,
}
#[derive(Deserialize)]
struct AnthD<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    text: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    thinking: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    signature: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    partial_json: Option<Cow<'a, str>>,
}
#[inline]
fn fast_anth_delta(data: &[u8]) -> Option<(usize, u8, &str)> {
    let (idx, after) =
        fast_u64(data.strip_prefix(b"{\"type\":\"content_block_delta\",\"index\":")?)?;
    let d = after.strip_prefix(b",\"delta\":{\"type\":\"")?;
    let (k, r) = if let Some(r) = d.strip_prefix(b"text_delta\",\"text\":\"") {
        (0u8, r)
    } else if let Some(r) = d.strip_prefix(b"thinking_delta\",\"thinking\":\"") {
        (1, r)
    } else if let Some(r) = d.strip_prefix(b"signature_delta\",\"signature\":\"") {
        (2, r)
    } else {
        (
            3,
            d.strip_prefix(b"input_json_delta\",\"partial_json\":\"")?,
        )
    };
    let (v, tail) = fast_str::<false>(r)?;
    (tail == b"}}").then_some((usize::try_from(idx).ok()?, k, v))
}
impl StreamState {
    fn try_delta(
        &mut self,
        data: &[u8],
        finder: &memchr::memmem::Finder<'_>,
        r: &mut CompletionResult,
        on: &mut dyn FnMut(StreamDelta),
        p: &mut bool,
    ) -> Result<bool, String> {
        let (idx, kind, val) = if let Some((i, k, v)) = fast_anth_delta(data) {
            (i, k, Some(Cow::Borrowed(v)))
        } else {
            let Some(ev) = finder
                .find(data)
                .and_then(|_| serde_json::from_slice::<AnthDelta>(data).ok())
                .filter(|e| e.kind == "content_block_delta")
            else {
                return Ok(false);
            };
            let (k, v) = match ev.delta.kind.as_ref() {
                "text_delta" => (0u8, ev.delta.text),
                "thinking_delta" => (1, ev.delta.thinking),
                "signature_delta" => (2, ev.delta.signature),
                "input_json_delta" => (3, ev.delta.partial_json),
                _ => (4, None),
            };
            (ev.index, k, v)
        };
        if is_cut(self.reason.as_deref()) {
            return Ok(true);
        }
        let b = self
            .blocks
            .get_mut(idx)
            .filter(|b| !b.closed)
            .ok_or("Messages delta for absent or closed block")?;
        let need = || val.ok_or("invalid Messages delta value");
        match (&mut b.kind, kind) {
            (BlockKind::Text(s), 0) => {
                let v = need()?;
                s.push_str(&v);
                push_content(&mut r.content, v, on);
            }
            (BlockKind::Thinking { thinking, .. }, 1) => {
                let v = need()?;
                thinking.push_str(&v);
                *p |= !v.is_empty();
                on(StreamDelta::Reasoning(v.into_owned()));
            }
            (BlockKind::Thinking { signature, .. }, 2) => {
                signature.get_or_insert_default().push_str(&need()?)
            }
            (BlockKind::ToolUse { arguments, .. }, 3) => arguments.push_str(&need()?),
            _ => return Err("unsupported Messages block delta".into()),
        }
        Ok(true)
    }
    fn apply(
        &mut self,
        event: &mut Value,
        reply: &mut CompletionResult,
        on_delta: &mut dyn FnMut(StreamDelta),
        partial: &mut bool,
    ) -> Result<(), String> {
        match event["type"].as_str() {
            Some("message_start") => {
                let m = &event["message"];
                if self.started
                    || m["role"] != "assistant"
                    || m["content"].as_array().is_none_or(|a| !a.is_empty())
                {
                    return Err("invalid Messages message_start".into());
                }
                (self.started, self.usage) = (true, event["message"]["usage"].take());
            }
            Some("content_block_start") => {
                let bt = event["content_block"]["type"].as_str();
                if !self.started
                    || self.reason.is_some()
                    || event["index"].as_u64() != Some(self.blocks.len() as u64)
                    || (self.blocks.iter().any(|b| !b.closed)
                        && matches!(bt, Some("text" | "thinking")))
                    || self.blocks.len() >= MAX_TOOL_CALLS * 4
                {
                    return Err("invalid Messages block index or order".into());
                }
                let kind = BlockKind::from_value(event["content_block"].take())?;
                match &kind {
                    BlockKind::Text(t) => {
                        reply.content.push_str(t);
                        if !t.is_empty() {
                            on_delta(StreamDelta::Content(t.clone()));
                        }
                    }
                    BlockKind::Thinking { thinking, .. } => *partial |= !thinking.is_empty(),
                    BlockKind::RedactedThinking(_) | BlockKind::ToolUse { .. } => *partial = true,
                    _ => {}
                }
                self.blocks.push(Block {
                    kind,
                    closed: false,
                });
            }
            Some("content_block_delta" | "content_block_stop")
                if is_cut(self.reason.as_deref()) => {}
            Some("content_block_delta" | "content_block_stop") => {
                let idx = event["index"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("invalid Messages block index")?;
                let b = self
                    .blocks
                    .get_mut(idx)
                    .filter(|b| !b.closed)
                    .ok_or("Messages delta for absent or closed block")?;
                if event["type"] != "content_block_stop" {
                    return Err("invalid Messages delta value".into());
                }
                if let BlockKind::ToolUse { input, arguments, .. } = &mut b.kind {
                    if arguments.trim().is_empty() {
                        arguments.clear();
                    } else if let Some(v) = serde_json::from_str::<Value>(arguments).ok().filter(Value::is_object) {
                        (*input, _) = (v, arguments.clear());
                    }
                }
                if !b.kind.is_valid() {
                    return Err("invalid or unsupported Messages content block".into());
                }
                b.closed = true;
                if let BlockKind::ToolUse { id, name, input, arguments } = &b.kind {
                    if arguments.is_empty() {
                        emit_ready_tool_once(&mut self.ready_ids, id, name, &input.to_string(), on_delta);
                    }
                }
            }
            Some("message_delta") => {
                let stop = event["delta"]["stop_reason"].as_str();
                if self.started && is_cut(stop) {
                    self.blocks.retain_mut(|b| {
                        b.closed |= matches!(b.kind, BlockKind::Text(_));
                        self.dropped_cut_tool_use |=
                            !b.closed && matches!(b.kind, BlockKind::ToolUse { .. });
                        self.dropped_cut_thinking |= !b.closed
                            && matches!(
                                b.kind,
                                BlockKind::Thinking { .. } | BlockKind::RedactedThinking(_)
                            );
                        b.closed
                    });
                }
                if !self.started || self.blocks.iter().any(|b| !b.closed) {
                    return Err("Messages ended with an open block".into());
                }
                if let Some(s) = stop {
                    self.reason = Some(s.to_owned());
                }
                if let Some(counts) = event["usage"].as_object_mut() {
                    if !self.usage.is_object() {
                        self.usage = json!({});
                    }
                    self.usage.as_object_mut().unwrap().append(counts);
                }
            }
            _ => {}
        }
        Ok(())
    }
}
pub(super) async fn read(
    resp: reqwest::Response,
    cancelled: &CancelToken,
    idle: Duration,
    prefix: Option<&ring::digest::Digest>,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    partial: &mut bool,
) -> (CompletionResult, Option<Unfinished>) {
    let req_id = header_str(&resp, "request-id").map(str::to_owned);
    let failure = |err: &Value| {
        let mut f = server_failure(err, &err.to_string());
        f.retryable |= err["type"] == "api_error";
        append_request_id(&mut f.message, req_id.as_deref());
        Some(Unfinished::Failed(f))
    };
    if is_json(&resp) {
        let reply = CompletionResult {
            finish_reason: TRUNCATED.into(),
            ..Default::default()
        };
        let (_, mut v) = match read_json(resp, cancelled, idle, "invalid Messages JSON").await {
            Ok(Some(x)) => x,
            Ok(None) => return (cancelled_response(), None),
            Err(e) => return (reply, fatal(e)),
        };
        if let Some(err) = v.get("error") {
            return (reply, failure(err));
        }
        if v["type"] != "message" || v["role"] != "assistant" {
            return (reply, fatal("invalid Messages response envelope"));
        }
        let Some(bs) = v["content"].as_array_mut() else {
            return (reply, fatal("Messages response lacks content"));
        };
        let blocks = match bs
            .drain(..)
            .map(BlockKind::from_value)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(b) => b,
            Err(e) => return (reply, fatal(e)),
        };
        let usage = v["usage"].take();
        return match complete(
            blocks,
            v["stop_reason"].as_str().unwrap_or(""),
            usage,
            prefix,
        ) {
            Ok(done) => {
                if !done.content.is_empty() {
                    on_delta(StreamDelta::Content(done.content.clone()));
                }
                if cancelled.is_cancelled() {
                    (
                        CompletionResult {
                            content: done.content,
                            ..cancelled_response()
                        },
                        None,
                    )
                } else {
                    (done, None)
                }
            }
            Err(e) => (reply, fatal(e)),
        };
    }
    static DELTA_FINDER: OnceLock<memchr::memmem::Finder<'static>> = OnceLock::new();
    let finder =
        DELTA_FINDER.get_or_init(|| memchr::memmem::Finder::new(b"\"content_block_delta\""));
    let mut st = StreamState::default();
    let (mut reply, unf) = {
        let mut on_ev = |data: &[u8], reply: &mut CompletionResult, _: &mut SseCtrl| {
        let stop = match st.try_delta(data, finder, reply, on_delta, partial) {
            Ok(true) => false,
            Err(e) => return SseAction::Done(fatal(e)),
            Ok(false) if data == b"{\"type\":\"message_stop\"}" => true,
            Ok(false) => {
                let Ok(mut ev) = serde_json::from_slice::<Value>(data) else {
                    return SseAction::Done(fatal("invalid Messages event"));
                };
                if let Err(e) = st.apply(&mut ev, reply, on_delta, partial) {
                    return SseAction::Done(fatal(e));
                }
                if ev["type"] == "error" {
                    return SseAction::Done(failure(&ev["error"]));
                }
                ev["type"] == "message_stop"
            }
        };
        if !stop {
            return SseAction::Continue;
        }
        if !st.started || st.blocks.iter().any(|b| !b.closed) {
            return SseAction::Done(fatal("Messages stopped before blocks completed"));
        }
        let blocks = std::mem::take(&mut st.blocks)
            .into_iter()
            .map(|b| b.kind)
            .collect();
        match complete(
            blocks,
            st.reason.as_deref().unwrap_or(""),
            std::mem::take(&mut st.usage),
            prefix,
        ) {
            Ok(mut done) => {
                (done.dropped_cut_tool_use, done.dropped_cut_thinking) =
                    (st.dropped_cut_tool_use, st.dropped_cut_thinking);
                SseAction::Finish(done)
            }
            Err(e) => SseAction::Done(fatal(e)),
        }
        };
        drive_sse((resp, cancelled, idle), "Messages stream ended before message_stop", true, &mut on_ev).await
    };
    if matches!(
        unf,
        Some(Unfinished::Interrupted(_) | Unfinished::Silent(_))
    ) && st.started
    {
        reply.usage = parse_usage(&st.usage);
    }
    (reply, unf)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn serialize_with_prefix_for_test(
        client: &ChatClient,
        messages: &[ChatMessage],
        limit: usize,
        tools: &str,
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
        let (mut st, mut reply, mut partial) =
            (StreamState::default(), CompletionResult::default(), false);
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
                    let mut ev: Value =
                        serde_json::from_slice(data).map_err(|_| "invalid Messages event")?;
                    st.apply(&mut ev, &mut reply, &mut on, &mut partial)?;
                    ev["type"] == "message_stop"
                }
            };
            if is_stop {
                if !st.started || st.blocks.iter().any(|b| !b.closed) {
                    return Err("Messages stopped before blocks completed".into());
                }
                let mut done = complete(
                    st.blocks.into_iter().map(|b| b.kind).collect(),
                    st.reason.as_deref().unwrap_or(""),
                    st.usage,
                    prefix,
                )?;
                (done.dropped_cut_tool_use, done.dropped_cut_thinking) =
                    (st.dropped_cut_tool_use, st.dropped_cut_thinking);
                return Ok((done, texts, thoughts, partial));
            }
        }
        Err("Messages stream ended before message_stop".into())
    }

    fn fresh_client(model: &str, effort: Option<ReasoningEffort>) -> ChatClient {
        let mut c = ChatClient::new(
            "https://api.anthropic.com/v1".into(),
            Some("k".into()),
            model.into(),
            Some(0.2),
            1024,
        );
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
            assert_eq!(
                (p_inc.as_ref(), c_inc),
                (p_cold.as_ref(), c_cold),
                "prefix mismatch at {label}"
            );
            assert_eq!(b_inc, b_cold, "wire JSON mismatch at {label}");
            p_inc
        };

        let mut msgs = vec![
            ChatMessage::system("sys prompt"),
            ChatMessage {
                effort: Some(format!("default {origin}")),
                ..ChatMessage::user("step 1")
            },
        ];
        let p0 = assert_parity(&inc, &msgs, &tools_a, "initial");
        assert_parity(&inc, &msgs, &tools_a, "retry");

        let mut a1 = ChatMessage::assistant(
            Some("planning".into()),
            Some(vec![
                make_tool_call(
                    "t1".into(),
                    "read_file".into(),
                    r#"{"path":"a.rs"}"#.into(),
                    None,
                ),
                make_tool_call(
                    "t2".into(),
                    "read_file".into(),
                    r#"{"path":"b.rs"}"#.into(),
                    None,
                ),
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
            ..ChatMessage::user(format!(
                "{}milestone 1",
                crate::compaction::MILESTONE_PREFIX
            ))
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

    #[test]
    fn v24_bug_sse_2_malformed_and_non_object_tool_arguments_preserved_and_replayed() {
        let mut client = ChatClient::new(
            "https://api.anthropic.com".into(),
            None,
            "claude-opus-4-6".into(),
            None,
            64,
        );
        client.wire_api = crate::providers::WireApi::Anthropic;

        // 1. Streaming malformed partial_json preserves raw string and does NOT emit ToolCallReady.
        let finder = memchr::memmem::Finder::new(b"\"content_block_delta\"");
        let (mut st, mut reply, mut partial) =
            (StreamState::default(), CompletionResult::default(), false);
        let mut ready_calls = Vec::new();
        let mut emit = |d: StreamDelta| {
            if let StreamDelta::ToolCallReady(c) = d {
                ready_calls.push(c);
            }
        };
        let events = [
            json!({"type":"message_start","message":{"id":"m1","role":"assistant","content":[],"usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_bad","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"note\".txt\"}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ];
        for ev in events {
            let raw = ev.to_string();
            if !st.try_delta(raw.as_bytes(), &finder, &mut reply, &mut emit, &mut partial).unwrap() {
                let mut v = ev;
                st.apply(&mut v, &mut reply, &mut emit, &mut partial).unwrap();
            }
        }
        let blocks = st.blocks.into_iter().map(|b| b.kind).collect();
        let r = complete(blocks, st.reason.as_deref().unwrap_or(""), st.usage, None)
            .expect("malformed partial_json must complete recoverably");
        assert!(ready_calls.is_empty(), "malformed call must NOT emit eager ToolCallReady");
        assert_eq!(r.finish_reason, "tool_calls");
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].id, "call_bad");
        assert_eq!(r.tool_calls[0].function.arguments, "{\"path\":\"note\".txt\"}");

        // 2. Non-streaming JSON tool_use with non-object input (`[1,2]`) preserves raw `"[1,2]"`.
        let block = BlockKind::from_value(json!({"type": "tool_use", "id": "call_arr", "name": "read_file", "input": [1, 2]}))
            .expect("non-object input must be preserved");
        let r2 = complete(vec![block], "tool_use", json!({"input_tokens": 5, "output_tokens": 2}), None)
            .expect("non-object input must complete");
        assert_eq!(r2.finish_reason, "tool_calls");
        assert_eq!(r2.tool_calls[0].function.arguments, "[1,2]");

        // 3. Replaying malformed/non-object tool calls through both fresh & PrefixCache emits valid object `input`.
        let mut msgs = vec![
            ChatMessage::user("go"),
            ChatMessage::assistant(None, Some(vec![r.tool_calls[0].clone(), r2.tool_calls[0].clone()])),
            ChatMessage::tool("call_bad", "invalid JSON"),
            ChatMessage::tool("call_arr", "expected object"),
        ];
        let (wire_bytes, _, _) = serialize_with_prefix(&client, &msgs, 64, "[]").unwrap();
        let wire: Value = serde_json::from_slice(&wire_bytes).unwrap();
        let blocks = wire["messages"][1]["content"].as_array().unwrap();
        assert!(blocks[0]["input"].is_object(), "malformed call replay input must be object: {blocks:?}");
        assert_eq!(blocks[1]["input"], json!({"_raw": [1, 2]}));
        // Second call exercises PrefixCache hit & append parity.
        msgs.push(ChatMessage::user("retry"));
        let (wire2, _, _) = serialize_with_prefix(&client, &msgs, 64, "[]").unwrap();
        let fresh = ChatClient {
            wire_api: crate::providers::WireApi::Anthropic,
            ..ChatClient::new(client.base_url.clone(), None, client.model.clone(), None, 64)
        };
        assert_eq!(wire2, serialize_with_prefix(&fresh, &msgs, 64, "[]").unwrap().0);
    }
}
