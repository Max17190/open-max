pub(crate) mod anthropic;
mod responses;
use std::collections::HashMap;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use crate::config::ReasoningEffort;
use crate::providers::{self, WireApi};
use crate::state::CancelToken;
use crate::types::{ChatMessage, ToolCall, ToolCallFunction};
#[derive(Default)]
pub(super) struct WirePrefix {
    pub key: (String, u8),
    pub changes: Vec<(usize, ReasoningEffort)>,
    pub msgs: Vec<ChatMessage>,
    pub head: Vec<u8>,
    pub bytes: Vec<u8>,
}
impl WirePrefix {
    pub(super) fn prepare(&mut self, origin: &str, flags: u8, msgs: &[ChatMessage], ch: &[(usize, ReasoningEffort)]) -> usize {
        let n = self.msgs.len();
        let ok = self.key.0 == origin && self.key.1 == flags && ch.iter().take_while(|(a, _)| *a < n).eq(&self.changes);
        if ok && prefix_hit(&self.msgs, msgs, flags & 1 != 0, flags & 2 != 0) { return n; }
        (self.key, self.msgs, self.head, self.bytes) = ((origin.to_owned(), flags), Vec::new(), Vec::new(), Vec::new());
        0
    }
}
pub(super) fn push_json_elem(dst: &mut Vec<u8>, s: &[u8]) {
    if !s.is_empty() { if !dst.is_empty() { dst.push(b','); } dst.extend_from_slice(s); }
}
pub(super) fn splice_array(out: &mut Vec<u8>, pfx: &[u8], segs: &[&[u8]], tools: Option<&[u8]>) {
    let extra = pfx.len()
        + segs.iter().map(|s| s.len() + 1).sum::<usize>()
        + tools.map_or(0, |t| 9 + t.len())
        + 2;
    out.reserve(extra);
    out.pop();
    out.extend_from_slice(pfx);
    let at = out.len();
    for s in segs.iter().filter(|s| !s.is_empty()) {
        if out.len() > at { out.push(b','); }
        out.extend_from_slice(s);
    }
    out.push(b']');
    if let Some(t) = tools { out.extend_from_slice(b",\"tools\":"); out.extend_from_slice(t); }
    out.push(b'}');
}
fn raw_s(r: &Option<Box<RawValue>>) -> Option<&str> { r.as_deref().map(RawValue::get) }
pub(super) fn prefix_hit(c: &[ChatMessage], m: &[ChatMessage], img: bool, plain: bool) -> bool {
    m.len() >= c.len() && c.iter().zip(m).all(|(a, b)| {
        let (ca, cb) = (a.tool_calls.as_deref().unwrap_or(&[]), b.tool_calls.as_deref().unwrap_or(&[]));
        (&a.role, &a.content, &a.tool_call_id, &a.reasoning_origin) == (&b.role, &b.content, &b.tool_call_id, &b.reasoning_origin)
            && raw_s(&a.reasoning_details) == raw_s(&b.reasoning_details)
            && (!plain || (&a.reasoning_content, &a.reasoning) == (&b.reasoning_content, &b.reasoning))
            && (!img || a.images == b.images) && ca.len() == cb.len()
            && ca.iter().zip(cb).all(|(p, q)| p.id == q.id && p.function == q.function && (!plain || raw_s(&p.extra_content) == raw_s(&q.extra_content)))
    })
}
struct WireMessages<'a>(&'a [ChatMessage], &'a str, bool, bool, bool, bool);
#[derive(Deserialize)]
struct ReasoningTextBlock<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: std::borrow::Cow<'a, str>,
    #[serde(default, borrow)]
    text: std::borrow::Cow<'a, str>,
}
pub(crate) fn details_repeat_plaintext(raw: &RawValue, mut rem: &str, allow_other: bool) -> bool {
    let raw = raw.get();
    if rem.is_empty() || raw.len() > MAX_RESPONSE_BYTES { return false; }
    let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw) else { return false };
    for block in blocks {
        let s = block.get().trim_start();
        let Ok(b) = s.starts_with('{').then(|| serde_json::from_str::<ReasoningTextBlock<'_>>(s).ok()).flatten().ok_or(()) else { return false };
        match b.kind.as_ref() {
            "reasoning.text" if allow_other || !b.text.is_empty() => {}
            _ if allow_other => continue,
            _ => return false,
        }
        let Some(tail) = rem.strip_prefix(b.text.as_ref()) else { return false };
        rem = tail;
    }
    rem.is_empty()
}
fn chat_replay(m: &ChatMessage, origin: &str, prefer_details: bool) -> (bool, bool) {
    let replay = m.reasoning_origin.as_deref() == Some(origin);
    let mut pt = [m.reasoning_content.as_deref(), m.reasoning.as_deref()].into_iter().flatten();
    let repeated = replay
        && prefer_details
        && pt.next().is_some_and(|t| {
            pt.all(|o| o == t)
                && m.reasoning_details.as_deref().is_some_and(|r| {
                    m.cached_details_repeat_plaintext(r, t, true, details_repeat_plaintext)
                })
        });
    (replay, replay && !repeated)
}
pub(crate) fn blank_on_wire(m: &ChatMessage, replay: bool) -> bool {
    m.role == "assistant"
        && m.content.as_deref().is_none_or(|c| c.trim().is_empty())
        && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
        && !(replay
            && (m.reasoning_content.is_some() || m.reasoning.is_some() || m.reasoning_details.is_some()))
}
impl Serialize for WireMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self(messages, origin, marks, prefer, use_img, has_tail) = *self;
        let sent: Vec<&ChatMessage> = messages.iter().filter(|m| !blank_on_wire(m, m.reasoning_origin.as_deref() == Some(origin))).collect();
        let (last, mut run) = (sent.len().saturating_sub(1), 0);
        serializer.collect_seq(sent.iter().enumerate().flat_map(|(at, m)| {
            let (replay, plain) = chat_replay(m, origin, prefer);
            if m.role != "tool" { run = at + 1; }
            let ends_run = m.role == "tool" && sent.get(at + 1).is_none_or(|n| n.role != "tool");
            let images: Vec<(&str, &crate::types::Image)> = sent[run..=at].iter().filter(|_| use_img && ends_run).flat_map(|m| {
                let first = m.content.as_deref().and_then(|s| s.lines().next()).unwrap_or("").trim();
                let clean = first.strip_suffix(", shown to you as an image").unwrap_or(first);
                let lbl = clean[..clean.char_indices().nth(120).map_or(clean.len(), |(i, _)| i)].trim();
                let fb = if lbl.is_empty() { m.tool_call_id.as_deref().unwrap_or("tool result") } else { lbl };
                m.images.iter().flatten().map(move |img| (img.label.as_deref().filter(|l| !l.is_empty()).unwrap_or(fb), img))
            }).collect();
            let is_last = !has_tail && at == last;
            let mark = marks && ((is_last && images.is_empty()) || m.role == "system");
            let text_mark = mark && matches!(m.role.as_str(), "system" | "user");
            let text = m.content.as_deref().and_then(|t| {
                if m.role != "assistant" || m.tool_calls.as_deref().is_none_or(<[_]>::is_empty) { Some(t) }
                else { Some(t.trim_end()).filter(|t| !t.is_empty()) }
            });
            let msg = WireMessage {
                role: &m.role,
                content: text.map(|text| WireContent { text, mark: text_mark }),
                tool_calls: m.tool_calls.as_deref().map(|calls| WireToolCalls { calls, replay }),
                tool_call_id: m.tool_call_id.as_deref(),
                reasoning_content: m.reasoning_content.as_deref().filter(|_| plain),
                reasoning: m.reasoning.as_deref().filter(|_| plain),
                reasoning_details: m.reasoning_details.as_deref().filter(|_| replay),
                cache_control: (mark && !text_mark).then(|| json!({"type": "ephemeral"})),
            };
            let imgs = (!images.is_empty()).then(|| {
                let parts = images.iter().enumerate().flat_map(|(idx, (lbl, img))| [
                    json!({"type": "text", "text": format!("Image {}: {lbl}", idx + 1)}),
                    json!({"type": "image_url", "image_url": {"url": img.data_url()}}),
                ]);
                let mut content: Vec<Value> = std::iter::once(json!({"type": "text", "text": "The images the tool results above returned."})).chain(parts).collect();
                if marks && is_last { content.last_mut().unwrap()["cache_control"] = json!({"type": "ephemeral"}); }
                WireItem::Images(json!({"role": "user", "content": content}))
            });
            std::iter::once(WireItem::Message(msg)).chain(imgs)
        }))
    }
}
#[derive(Serialize)]
#[serde(untagged)]
enum WireItem<'a> { Message(WireMessage<'a>), Images(Value) }
// Field order matches `ChatMessage` for prefix-cache byte stability.
#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<WireContent<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<WireToolCalls<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<Value>,
}
struct WireContent<'a> {
    text: &'a str,
    mark: bool,
}
impl Serialize for WireContent<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.mark && !self.text.is_empty() {
            s.collect_seq([json!({"type": "text", "text": self.text, "cache_control": {"type": "ephemeral"}})])
        } else {
            s.serialize_str(self.text)
        }
    }
}
struct WireToolCalls<'a> {
    calls: &'a [ToolCall],
    replay: bool,
}
impl Serialize for WireToolCalls<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.calls.iter().map(|c| WireToolCall {
            id: &c.id,
            kind: &c.kind,
            function: &c.function,
            extra_content: c.extra_content.as_deref().filter(|_| self.replay),
        }))
    }
}
#[derive(Serialize)]
struct WireToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    function: &'a ToolCallFunction,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_content: Option<&'a RawValue>,
}
fn is_openrouter_host(url: &str) -> bool {
    url.as_bytes().windows(13).any(|w| w.eq_ignore_ascii_case(b"openrouter.ai"))
        && providers::url_host(url).is_some_and(|h| { let h = h.to_ascii_lowercase(); h == "openrouter.ai" || h.ends_with(".openrouter.ai") })
}
fn serialize_chat_request_body(
    client: &ChatClient,
    messages: &[ChatMessage],
    limit: usize,
    tools_wire: &str,
) -> Result<Vec<u8>, String> {
    let include_tools = !tools_wire.is_empty() && tools_wire != "[]";
    let tools: Option<&RawValue> = include_tools
        .then(|| serde_json::from_str(tools_wire))
        .transpose()
        .map_err(|e| format!("invalid tools wire JSON: {e}"))?;
    let err = |e| format!("failed to serialize chat request: {e}");
    let (origin, comp, i) = (client.origin_arc(), client.use_max_completion_tokens, client.images);
    let (m, p) = (client.cache_marks(), client.prefers_reasoning_details());
    let flags = u8::from(i) | 2 | (u8::from(m) << 2) | (u8::from(p) << 3);
    let is_blank = |x: &ChatMessage| blank_on_wire(x, x.reasoning_origin.as_deref() == Some(origin.as_ref()));
    let mut freeze = messages.iter().rposition(|x| !is_blank(x)).unwrap_or(0);
    while freeze > 0 && (messages[freeze - 1].role == "tool" || is_blank(&messages[freeze - 1])) { freeze -= 1; }
    let mut cache = client.chat_prefix.lock().unwrap_or_else(|e| e.into_inner());
    let start = cache.prepare(&origin, flags, &messages[..freeze], &[]);
    if freeze > start {
        let part = serde_json::to_vec(&WireMessages(&messages[start..freeze], &origin, m, p, i, true)).map_err(err)?;
        push_json_elem(&mut cache.bytes, &part[1..part.len() - 1]);
        cache.msgs.extend_from_slice(&messages[start..freeze]);
    }
    let tail = serde_json::to_vec(&WireMessages(&messages[freeze..], &origin, m, p, i, false)).map_err(err)?;
    let mut body = json!({"model": client.model, "stream": true});
    body[if comp { "max_completion_tokens" } else { "max_tokens" }] = json!(limit);
    if let Some(t) = client.temperature { body["temperature"] = json!(t); }
    if let Some(e) = client.wire_reasoning_effort() {
        if is_openrouter_host(&client.base_url) {
            body["reasoning"] = if e == ReasoningEffort::None {
                json!({"enabled": false})
            } else {
                json!({"effort": e})
            };
        } else {
            body["reasoning_effort"] = json!(e);
        }
    }
    if client.send_stream_options { body["stream_options"] = json!({"include_usage": true}); }
    if include_tools { body["tool_choice"] = json!("auto"); }
    let mut out = serde_json::to_vec(&body).map_err(err)?;
    let t = &tail[1..tail.len() - 1];
    splice_array(&mut out, b",\"messages\":[", &[&cache.bytes, t], tools.map(|r| r.get().as_bytes()));
    Ok(out)
}
pub enum StreamDelta {
    Content(String),
    Reasoning(String),
    Retry { attempt: u32, max_attempts: u32, reason: String },
    Usage(Usage),
    ThoughtRepresentationRefused,
}
pub const TRUNCATED: &str = "truncated";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_CALLS: usize = 128;
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const FINISHED_GRACE: Duration = Duration::from_secs(5);
const FINISHED_USAGE_GRACE: Duration = Duration::from_millis(500);
fn conn_closes(resp: &reqwest::Response) -> bool {
    header_str(resp, "connection").is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")))
}
fn drain(mut stream: impl futures_util::Stream + Send + Unpin + 'static) {
    for _ in 0..4 { match futures_util::FutureExt::now_or_never(stream.next()) { Some(None) => return, Some(Some(_)) => {} None => break } }
    tokio::spawn(tokio::time::timeout(Duration::from_secs(1), async move { while stream.next().await.is_some() {} }));
}
#[derive(Default)]
pub struct CompletionResult {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub reasoning_content: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_details: Option<Box<RawValue>>,
    pub finish_reason: String,
    pub usage: Option<Usage>,
    pub calls_complete: bool,
    pub dropped_cut_tool_use: bool,
    pub dropped_cut_thinking: bool,
}
impl CompletionResult {
    pub(crate) fn hit_output_cap(&self, limit: usize) -> bool {
        self.finish_reason == "length"
            || self.usage.is_some_and(|u| u.completion_tokens == limit as u64)
            || self.tool_calls.last().is_some_and(|c| {
                !c.function.arguments.trim().is_empty()
                    && serde_json::from_str::<Value>(&c.function.arguments).is_err_and(|e| e.is_eof())
            })
    }
    pub(crate) fn repeats_a_stop(&self, stops: &mut Vec<u64>, limit: usize) -> bool {
        let floor = 4096u64.min((limit / 2) as u64);
        let Some(n) = self
            .usage
            .map(|u| u.reasoning_tokens.unwrap_or(u.completion_tokens))
            .filter(|&n| n >= floor && n < limit as u64)
        else { return false };
        stops.push(n);
        stops[..stops.len() - 1].iter().any(|&c| c.abs_diff(n) <= 1)
    }
    pub(crate) fn empty_reply_error(&self) -> String {
        let out = self.usage.map(|u| format!(" after {} output tokens", u.completion_tokens)).unwrap_or_default();
        format!("the model's reply had no text and no tool call (finish_reason {}{out}), so the turn ended without an answer", self.finish_reason)
    }
    fn normalize_empty_tool_arguments(mut self, limit: usize) -> Self {
        let complete = self.tool_calls.len().saturating_sub(usize::from(self.hit_output_cap(limit)));
        for c in self.tool_calls.iter_mut().take(complete) {
            if c.function.arguments.trim().is_empty() {
                c.function.arguments = "{}".into();
            }
        }
        self
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}
#[derive(Clone)]
struct OriginCache {
    wire_api: WireApi,
    base_url: String,
    model: String,
    api_key: Option<String>,
    chatgpt_id: Option<String>,
    headers: Vec<(String, String)>,
    origin: Arc<str>,
}
#[derive(Default)]
struct OriginSlot(std::sync::Mutex<Option<OriginCache>>);
impl Clone for OriginSlot {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()))
    }
}
#[derive(Clone)]
pub struct ChatClient {
    wire_api: WireApi,
    chatgpt: Option<crate::chatgpt::Connection>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub reply_reserve: usize,
    pub headers: Vec<(String, String)>,
    pub use_max_completion_tokens: bool,
    pub send_stream_options: bool,
    prefer_reasoning_details: bool,
    pub(crate) images: bool,
    idle_timeout: Duration,
    key_hint: Option<String>,
    cache_key: Option<String>,
    pub(crate) reply_bounds: (usize, usize),
    http: reqwest::Client,
    origin_cache: OriginSlot,
    anthropic_prefix: Arc<std::sync::Mutex<anthropic::PrefixCache>>,
    responses_prefix: Arc<std::sync::Mutex<WirePrefix>>,
    chat_prefix: Arc<std::sync::Mutex<WirePrefix>>,
}
#[derive(Default)]
struct PartialToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    name_repeats: usize,
    arguments: String,
    extra_content: Option<Box<RawValue>>,
}
#[derive(Default)]
struct FirstChoice<'a>(Option<StreamChoice<'a>>);
impl<'de: 'a, 'a> serde::Deserialize<'de> for FirstChoice<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for V<'a> {
            type Value = FirstChoice<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str("choices") }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = seq.next_element()?;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(FirstChoice(first))
            }
        }
        d.deserialize_seq(V(std::marker::PhantomData))
    }
}
#[derive(Deserialize)]
struct StreamChunk<'a> { #[serde(default, borrow)] choices: Option<FirstChoice<'a>>, usage: Option<Value>, error: Option<Value> }
fn parse_usage(usage: &Value) -> Option<Usage> {
    if !usage.is_object() { return None; }
    let n = |k: &str| usage.pointer(k).and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0).map(|f| f as u64)));
    let inp = ["/input_tokens", "/cache_creation_input_tokens", "/cache_read_input_tokens"];
    let prompt_tokens = n("/prompt_tokens").unwrap_or_else(|| inp.iter().filter_map(|k| n(k)).fold(0, u64::saturating_add));
    let completion_tokens = n("/completion_tokens").or_else(|| n("/output_tokens")).unwrap_or(0);
    let reasoning_tokens = ["/completion_tokens_details/reasoning_tokens", "/output_tokens_details/reasoning_tokens", "/reasoning_tokens"].into_iter().find_map(n);
    let beside = reasoning_tokens.filter(|r| n("/total_tokens") == Some(prompt_tokens.saturating_add(completion_tokens).saturating_add(*r)));
    Some(Usage {
        prompt_tokens,
        completion_tokens,
        output_tokens: completion_tokens.saturating_add(beside.unwrap_or(0)),
        cached_tokens: ["/prompt_tokens_details/cached_tokens", "/prompt_cache_hit_tokens", "/input_tokens_details/cached_tokens", inp[2]].into_iter().find_map(n),
        reasoning_tokens,
        cache_write_tokens: [inp[1], "/prompt_tokens_details/cache_write_tokens", "/input_tokens_details/cache_write_tokens"].into_iter().find_map(n),
    })
}
#[derive(Deserialize)]
struct StreamChoice<'a> {
    finish_reason: Option<String>,
    #[serde(default, borrow)] delta: Option<StreamDeltaJson<'a>>,
    message: Option<serde::de::IgnoredAny>,
    error: Option<Value>,
}
#[derive(Deserialize, Default)]
struct StreamDeltaJson<'a> {
    #[serde(default, borrow)] content: Option<Cow<'a, str>>,
    #[serde(default, borrow)] reasoning_content: Option<Cow<'a, str>>,
    #[serde(default, borrow)] reasoning: Option<Cow<'a, str>>,
    reasoning_details: Option<Value>,
    tool_calls: Option<Vec<ToolCallDelta>>,
    refusal: Option<String>,
}
#[derive(Deserialize)]
struct ToolCallDelta {
    index: Option<u64>,
    id: Option<String>,
    function: Option<ToolCallFnDelta>,
    extra_content: Option<Box<RawValue>>,
}
#[derive(Deserialize)]
struct ToolCallFnDelta {
    name: Option<String>,
    arguments: Option<Value>,
}
impl ChatClient {
    pub fn new(
        base_url: String,
        api_key: Option<String>,
        model: String,
        temperature: Option<f32>,
        reply_reserve: usize,
    ) -> Self {
        static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
        let http = HTTP.get_or_init(|| {
            let b = reqwest::Client::builder()
                .tcp_nodelay(true)
                .tcp_keepalive(Some(Duration::from_secs(30)))
                .pool_idle_timeout(Duration::from_secs(300))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::custom(same_server_redirect));
            #[cfg(test)]
            let b = b.no_proxy();
            b.build().expect("failed to build http client")
        }).clone();
        Self {
            wire_api: WireApi::ChatCompletions,
            chatgpt: None,
            base_url,
            api_key,
            model,
            temperature,
            reasoning_effort: None,
            reply_reserve,
            headers: Vec::new(),
            use_max_completion_tokens: false,
            send_stream_options: true,
            prefer_reasoning_details: false,
            images: false,
            idle_timeout: IDLE_TIMEOUT,
            key_hint: None,
            cache_key: None,
            reply_bounds: (usize::MAX, usize::MAX),
            http,
            origin_cache: OriginSlot::default(),
            anthropic_prefix: Arc::default(),
            responses_prefix: Arc::default(),
            chat_prefix: Arc::default(),
        }
    }
    pub fn from_endpoint(ep: &providers::ActiveEndpoint) -> Self {
        Self {
            wire_api: ep.wire_api,
            reasoning_effort: ep.reasoning_effort,
            chatgpt: ep.chatgpt.clone(),
            idle_timeout: ep.idle_timeout_secs.map_or(IDLE_TIMEOUT, |s| Duration::from_secs(s.max(1))),
            key_hint: ep.key_hint.clone(),
            headers: ep.headers.clone(),
            use_max_completion_tokens: ep.compat.use_max_completion_tokens,
            send_stream_options: ep.compat.send_stream_options,
            prefer_reasoning_details: ep.compat.prefer_reasoning_details,
            images: ep.image_input,
            reply_bounds: (ep.reply_ceiling, ep.context_tokens),
            ..Self::new(ep.base_url.clone(), ep.api_key.clone(), ep.model.clone(), ep.temperature, ep.reply_reserve)
        }
    }
    pub fn for_conversation(mut self, root: &str) -> Self {
        let mut key = crate::text::sha256_hex(format!("prompt cache\n{root}").as_bytes());
        key.truncate(16);
        self.cache_key = Some(key);
        self
    }
    fn prefers_reasoning_details(&self) -> bool {
        self.wire_api == WireApi::ChatCompletions
            && (self.prefer_reasoning_details || is_openrouter_host(&self.base_url))
    }
    pub(crate) fn message_estimator<'a>(&self, origin: &'a str) -> (String, impl Fn(&ChatMessage) -> usize + 'a) {
        let (chat, prefer, images) = (self.wire_api == WireApi::ChatCompletions, self.prefers_reasoning_details(), self.images);
        let ratio_origin = if prefer { format!("{origin}:details") } else { origin.to_owned() };
        let estimate = move |m: &ChatMessage| {
            let (replay, plain) = if chat { chat_replay(m, origin, prefer) } else { (m.reasoning_origin.as_deref() == Some(origin), false) };
            m.estimated_tokens_with_replay(replay, plain) - if images { 0 } else { m.image_tokens() }
        };
        (ratio_origin, estimate)
    }
    fn cache_route(&self) -> Option<(&'static str, &str)> {
        let key = (self.wire_api == WireApi::ChatCompletions).then_some(self.cache_key.as_deref()?)?;
        let name = providers::cache_route_header(&self.base_url, &self.model)?;
        (!self.headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(name))).then_some((name, key))
    }
    fn request_headers(&self, key: Option<&str>, beta: Option<&str>) -> Vec<(String, String)> {
        let (mut out, mut betas, eq) = (Vec::<(String, String)>::new(), Vec::<&str>::new(), str::eq_ignore_ascii_case);
        let has = |v: &[(String, String)], k| v.iter().any(|(n, _)| eq(n, k));
        for (n, v) in self.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).chain(beta.map(|b| ("anthropic-beta", b))) {
            if eq(n, "anthropic-beta") {
                for p in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if !betas.iter().any(|x| eq(x, p)) { betas.push(p); }
                }
            } else if !((eq(n, "content-type") || eq(n, "authorization")) && has(&out, n)) {
                out.push((n.into(), v.into()));
            }
        }
        let msg = self.wire_api == WireApi::Anthropic;
        let extra = [
            (!has(&out, "content-type")).then(|| ("content-type", "application/json".into())),
            key.filter(|_| msg).map(|k| ("x-api-key", k.into())),
            key.filter(|_| !msg && !has(&out, "authorization")).map(|k| ("authorization", format!("Bearer {k}"))),
            (msg && !has(&out, "anthropic-version")).then(|| ("anthropic-version", "2023-06-01".into())),
            (!betas.is_empty()).then(|| ("anthropic-beta", betas.join(","))),
            self.cache_route().map(|(n, v)| (n, v.into())),
        ];
        out.extend(extra.into_iter().flatten().map(|(k, v)| (k.into(), v)));
        out
    }
    fn cache_marks(&self) -> bool {
        if self.wire_api != WireApi::ChatCompletions || !self.base_url.as_bytes().windows(13).any(|w| w.eq_ignore_ascii_case(b"openrouter.ai")) { return false; }
        let (host, model) = (providers::url_host(&self.base_url), self.model.trim_start_matches('~').to_ascii_lowercase());
        providers::CACHE_MARKS.iter().any(|(h, p)| host.as_deref() == Some(*h) && model.starts_with(p))
    }
    pub(crate) fn wire_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort.filter(|&e| !(e == ReasoningEffort::None && self.model.to_ascii_lowercase().contains("ergo")))
    }
    pub(crate) fn effort_plan(&self, messages: &[ChatMessage]) -> (Option<ReasoningEffort>, Vec<(usize, ReasoningEffort)>) {
        let current = (self.wire_reasoning_effort(), Vec::new());
        let model = self.model.rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
        if self.chatgpt.is_some()
            || !providers::EFFORT_UPDATES.iter().any(|(w, p)| *w == self.wire_api && model.starts_with(p))
        {
            return current;
        }
        let origin = self.origin_arc();
        let mut chosen = messages.iter().enumerate().filter_map(|(i, m)| {
            let (level, route) = m.effort.as_deref()?.split_once(' ')?;
            let answered = messages[i + 1..].iter().find(|m| m.effort.is_some() || m.role == "assistant").is_none_or(|m| m.role == "assistant");
            Some((i, ReasoningEffort::parse(level).ok().filter(|_| route == origin.as_ref() && answered)?))
        });
        let Some((_, opening)) = chosen.next() else { return current };
        let (mut running, mut changes) = (opening, Vec::new());
        for (i, effort) in chosen {
            if effort == running { continue; }
            let Some(level) = effort else { return current };
            changes.push((i, level));
            running = effort;
        }
        if running == self.reasoning_effort { (opening, changes) } else { current }
    }
    fn sends_credential_with(&self, url: Option<&reqwest::Url>) -> bool {
        self.chatgpt.is_some()
            || self.api_key.as_deref().is_some_and(|k| !k.is_empty())
            || self.headers.iter().any(|(n, _)| is_credential_header(n))
            || url.is_some_and(|u| !u.username().is_empty() || u.password().is_some())
    }
    #[cfg(test)]
    fn sends_credential(&self) -> bool { self.sends_credential_with(reqwest::Url::parse(self.base_url.trim()).ok().as_ref()) }
    pub(crate) fn effort_stamp(&self) -> String {
        format!("{} {}", self.reasoning_effort.map_or("default", ReasoningEffort::as_str), self.origin_arc())
    }
    pub(crate) fn supports_effort_updates(&self) -> bool {
        providers::route_supports_effort_updates(self.wire_api, &self.model, self.chatgpt.is_some())
    }
    pub(crate) fn low_effort_notes(&self, sent: &[ChatMessage]) -> Option<(Self, Vec<ChatMessage>)> {
        use ReasoningEffort::{High, Low, Max, Medium, XHigh};
        if !self.supports_effort_updates() || !matches!(self.reasoning_effort, Some(Medium | High | XHigh | Max))
            || !providers::effort_levels(&self.base_url, self.wire_api, &self.model).contains(&"low")
        { return None; }
        let orig = self.effort_plan(&crate::compaction::notes_messages(self, sent));
        let mut low = self.clone();
        low.reasoning_effort = Some(Low);
        let notes = crate::compaction::notes_messages(&low, sent);
        let lp = low.effort_plan(&notes);
        let n = sent.len();
        (lp.0 == orig.0 && lp.1.iter().filter(|(i, _)| *i < n).eq(orig.1.iter().filter(|(i, _)| *i < n))).then_some((low, notes))
    }
    pub(crate) fn origin_arc(&self) -> Arc<str> {
        let chatgpt_id = self.chatgpt.as_ref().map(|a| a.identity.as_str());
        let mut slot = self.origin_cache.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = slot.as_ref().filter(|c| {
            c.wire_api == self.wire_api
                && c.base_url == self.base_url
                && c.model == self.model
                && c.api_key == self.api_key
                && c.chatgpt_id.as_deref() == chatgpt_id
                && c.headers == self.headers
        }) {
            return Arc::clone(&c.origin);
        }
        let tag = match self.wire_api { WireApi::Responses => "\nresponses", WireApi::Anthropic => "\nanthropic", WireApi::ChatCompletions => "" };
        let mut key = format!("{}\n{}\n{}{tag}", self.base_url.trim_end_matches('/'), self.model, self.api_key.as_deref().unwrap_or(""));
        if let Some(id) = chatgpt_id { key.push_str(&format!("\n{id}")); }
        for (n, v) in &self.headers { key.push_str(&format!("\n{}:{v}", n.to_ascii_lowercase())); }
        let mut origin = crate::text::sha256_hex(key.as_bytes());
        origin.truncate(16);
        let arc: Arc<str> = Arc::from(origin);
        *slot = Some(OriginCache {
            wire_api: self.wire_api,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            chatgpt_id: chatgpt_id.map(str::to_owned),
            headers: self.headers.clone(),
            origin: Arc::clone(&arc),
        });
        arc
    }
    pub fn origin(&self) -> String { self.origin_arc().to_string() }
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        limit: usize,
        tools_wire: &str,
        cancelled: Arc<CancelToken>,
        mut on_delta: impl FnMut(StreamDelta),
    ) -> Result<CompletionResult, String> {
        if self.reasoning_effort.is_some() { providers::validate_reasoning_effort(&self.base_url, self.wire_api, &self.model, self.reasoning_effort)?; }
        if self.wire_api == WireApi::Anthropic
            && self.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("x-api-key")).count() > usize::from(self.api_key.is_none())
        {
            return Err("native Messages requires one API key source".into());
        }
        if self.chatgpt.is_some()
            && (self.wire_api != WireApi::Responses || self.base_url != crate::chatgpt::API || !self.headers.is_empty() || self.api_key.is_some())
        {
            return Err("ChatGPT credentials require the fixed OpenAI endpoint without custom credentials or headers".into());
        }
        let base = reqwest::Url::parse(self.base_url.trim());
        if let Some(refusal) = base.as_ref().ok().filter(|u| self.sends_credential_with(Some(u))).and_then(plain_http_refusal_url) { return Err(refusal); }
        let (body, anthropic_prefix, beta, suffix) = match self.wire_api {
            WireApi::Anthropic => {
                let (b, p, has_changes) = anthropic::serialize_with_prefix(self, messages, limit, tools_wire)?;
                (b, Some(p), has_changes.then_some(providers::EFFORT_BETA), "messages")
            }
            WireApi::Responses => (responses::serialize(self, messages, limit, tools_wire)?, None, None, "responses"),
            WireApi::ChatCompletions => (serialize_chat_request_body(self, messages, limit, tools_wire)?, None, None, "chat/completions"),
        };
        let mut url = base.map_err(|e| format!("request failed: {e}"))?;
        if !url.cannot_be_a_base() && url.query().is_none() && url.fragment().is_none() { url.set_path(&format!("{}/{suffix}", url.path().trim_end_matches('/'))); }
        else { url = reqwest::Url::parse(&format!("{}/{suffix}", self.base_url.trim().trim_end_matches('/'))).map_err(|e| format!("request failed: {e}"))?; }
        let base_req = self.http.post(url).body(body);
        let (mut attempt, mut unreached, mut cuts, mut budget, idle) = (0u32, 0u32, 0u32, MAX_ATTEMPTS, self.idle_timeout);
        let cancel = &cancelled;
        macro_rules! retry {
            ($last:expr, $msg:expr, $wait:expr) => {{
                on_delta(StreamDelta::Retry { attempt: attempt + 1, max_attempts: $last, reason: $msg.to_string() });
                if tokio::select! { _ = tokio::time::sleep($wait) => false, _ = cancel.cancelled() => true } { return Ok(cancelled_response()); }
            }};
        }
        loop {
            attempt += 1;
            let access = if let Some(auth) = &self.chatgpt {
                tokio::select! { r = auth.access() => Some(r?), _ = cancel.cancelled() => return Ok(cancelled_response()) }
            } else { None };
            let key = access.as_deref().or(self.api_key.as_deref()).filter(|k| !k.is_empty());
            let mut req = base_req.try_clone().ok_or_else(|| "request failed: uncloneable request".to_string())?;
            if self.headers.is_empty() && beta.is_none() && self.cache_route().is_none() {
                req = req.header(reqwest::header::CONTENT_TYPE, reqwest::header::HeaderValue::from_static("application/json"));
                if self.wire_api == WireApi::Anthropic { req = req.header("anthropic-version", reqwest::header::HeaderValue::from_static("2023-06-01")); if let Some(k) = key { req = req.header("x-api-key", k); } }
                else if let Some(k) = key { req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {k}")); }
            } else { req = self.request_headers(key, beta).into_iter().fold(req, |r, (n, v)| r.header(n, v)); }
            let send = tokio::select! { r = tokio::time::timeout(idle, req.send()) => r, _ = cancel.cancelled() => return Ok(cancelled_response()) };
            let resp = match send {
                Ok(Ok(r)) => r,
                Err(_) => {
                    unreached = 0;
                    let msg = format!("request failed: {}", silence(idle));
                    if attempt < budget { retry!(budget, &msg, backoff(attempt, None)); continue; }
                    return Err(msg);
                }
                Ok(Err(e)) => {
                    unreached = if e.is_connect() || e.is_timeout() { unreached + 1 } else { 0 };
                    let last = if unreached == 0 { budget } else { budget.min(attempt + UNREACHED_ATTEMPTS - unreached) };
                    let proxied = e.url().is_some_and(|u| !cfg!(test) && u.as_str().parse().map_or(true, |u| hyper_util::client::proxy::matcher::Matcher::from_system().intercept(&u).is_some()));
                    let (msg, repair) = never_connected(&e, proxied).unwrap_or_else(|| (format!("request failed: {}", describe_transport(&e)), ""));
                    if attempt < last && (e.is_connect() || e.is_timeout() || e.is_request()) { retry!(last, &msg, backoff(attempt, None)); continue; }
                    return Err(if repair.is_empty() { msg } else { format!("{msg}: {repair}") });
                }
            };
            unreached = 0;
            let status = resp.status();
            let asked = resp.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse().ok());
            let beyond_cap = asked.filter(|&s| s > RETRY_AFTER_CAP_SECS);
            if !status.is_success() {
                let (code, req_id) = (status.as_u16(), header_str(&resp, "x-request-id").map(str::to_string));
                let body = match read_body(resp, cancel, idle).await {
                    Ok(Some(b)) => b,
                    Ok(None) => return Ok(cancelled_response()),
                    Err(_) if (is_gateway_status(code) || matches!(code, 408 | 429)) && !cancel.is_cancelled() => Vec::new(),
                    Err(e) => return Err(format!("backend returned {status}: {e}")),
                };
                let text = String::from_utf8_lossy(&body);
                let message = if self.wire_api == WireApi::Responses { responses::http_failure(&text, req_id.as_deref()) } else { describe_backend(&text) };
                if matches!(code, 400 | 422)
                    && (thought_requires_text(&message)
                        || serde_json::from_str::<Value>(&text).ok().is_some_and(|b| b["error"]["metadata"]["raw"].as_str().is_some_and(thought_requires_text)))
                {
                    let origin = self.origin_arc();
                    if messages.iter().any(|m| m.reasoning_origin.as_deref() == Some(origin.as_ref()) && blank_on_wire(m, false) && !blank_on_wire(m, true)) {
                        on_delta(StreamDelta::ThoughtRepresentationRefused);
                    }
                }
                let mut err = format!("backend returned {status}: {message}");
                if let Some(sent) = self.temperature.filter(|_| message.to_ascii_lowercase().contains("temperature")) {
                    err.push_str(&format!(" (settings.json sets temperature {sent}; older versions wrote 0.2 there on every save, so if you did not choose it, delete the key and the server's default applies)"));
                }
                if let Some(h) = self.key_hint.as_deref().filter(|_| code == 401) { err.push_str(h); }
                let exhausted = quota_exhausted(&text) || (self.wire_api == WireApi::Responses && responses::plan_limit(&text));
                if code == 429 && !exhausted { budget = budget.max(RATE_LIMIT_ATTEMPTS); } else if is_gateway_status(code) { budget = budget.max(GATEWAY_ATTEMPTS); }
                if attempt < budget && is_retryable_status(code) && !exhausted && beyond_cap.is_none() { retry!(budget, &err, backoff(attempt, asked)); continue; }
                return Err(naming_wait(err, beyond_cap));
            }
            if self.wire_api == WireApi::ChatCompletions && header_str(&resp, "content-type").is_some_and(|ct| ct.contains("application/json")) {
                let Some(body) = read_body(resp, cancel, idle).await? else { return Ok(cancelled_response()); };
                let v: Value = serde_json::from_slice(&body).map_err(|e| format!("bad JSON response: {e}"))?;
                let choice = &v["choices"][0];
                let error = [&v["error"], &choice["error"]].into_iter().find(|e| !e.is_null());
                if error.is_some() || choice["finish_reason"] == "error" {
                    let f = server_failure(error.unwrap_or(&Value::Null), &String::from_utf8_lossy(&body));
                    budget = f.budget(budget);
                    if f.retryable && attempt < budget && beyond_cap.is_none() { retry!(budget, &f.message, backoff(attempt, asked)); continue; }
                    return Err(naming_wait(f.message, beyond_cap));
                }
                return parse_complete_response(&v, &mut on_delta).map(|r| r.normalize_empty_tool_arguments(limit));
            }
            let mut streamed = false;
            let (reply, unfinished) = match self.wire_api {
                WireApi::Anthropic => Box::pin(anthropic::read(resp, cancel, idle, anthropic_prefix.as_ref(), &mut on_delta, &mut streamed)).await,
                WireApi::Responses => Box::pin(responses::read(resp, cancel, idle, &mut on_delta, &mut streamed)).await,
                WireApi::ChatCompletions => read_sse(resp, cancel, idle, &mut on_delta).await,
            };
            if let Some(Unfinished::Failed(f)) = &unfinished { budget = f.budget(budget); }
            let partial = streamed || !reply.content.is_empty() || !reply.tool_calls.is_empty()
                || reply.reasoning_details.is_some()
                || [&reply.reasoning_content, &reply.reasoning].into_iter().flatten().any(|s| !s.is_empty());
            let (restartable, cut) = (!partial && attempt < budget, partial && attempt < budget && cuts < CUT_RETRIES);
            let (again, cut_last) = (" and is asked for again from its start", budget.min(attempt + CUT_RETRIES - cuts));
            let (reason, wait, last) = match unfinished {
                Some(Unfinished::Interrupted(r) | Unfinished::Silent(r)) if restartable => (r, backoff(attempt, None), budget),
                Some(Unfinished::Silent(r)) if cut && reply.content.is_empty() => (r, backoff(attempt, None), cut_last),
                Some(Unfinished::Interrupted(r)) if cut => (format!("the reply was cut short ({r}){again}"), backoff(attempt, None), cut_last),
                Some(Unfinished::Failed(f)) if f.retryable && restartable && beyond_cap.is_none() => (f.message, backoff(attempt, asked), budget),
                Some(Unfinished::Failed(f)) if f.retryable && cut && beyond_cap.is_none() => (format!("the reply failed partway ({}){again}", f.message), backoff(attempt, asked), cut_last),
                Some(Unfinished::Failed(f)) => return Err(naming_wait(f.message, beyond_cap)),
                _ => return Ok(reply.normalize_empty_tool_arguments(limit)),
            };
            cuts += u32::from(cut);
            if let Some(usage) = reply.usage { on_delta(StreamDelta::Usage(usage)); }
            retry!(last, &reason, wait);
        }
    }
}
pub(super) enum Unfinished { Interrupted(String), Silent(String), Failed(ServerFailure) }
#[derive(Default)]
pub(super) struct ServerFailure { pub(super) message: String, pub(super) retryable: bool, pub(super) limited: bool, pub(super) gateway: bool }
impl ServerFailure {
    fn budget(&self, b: u32) -> u32 { b.max(u32::from(self.limited) * RATE_LIMIT_ATTEMPTS).max(u32::from(self.gateway) * GATEWAY_ATTEMPTS) }
}
pub(super) fn fatal(msg: impl Into<String>) -> Option<Unfinished> { Some(Unfinished::Failed(ServerFailure { message: msg.into(), ..Default::default() })) }
pub(super) fn append_request_id(msg: &mut String, id: Option<&str>) {
    if let Some(id) = id { msg.push_str(&format!(" (request ID: {})", truncate(id, 120))); }
}
pub(super) type ToolCache<T> = std::sync::OnceLock<std::sync::Mutex<Vec<(String, Arc<T>)>>>;
pub(super) fn cached_tools<T>(c: &ToolCache<T>, tools: &str, f: impl FnOnce(&str) -> Result<T, String>) -> Result<Arc<T>, String> {
    let mut g = c.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, v)) = g.iter().find(|(k, _)| k == tools) { return Ok(Arc::clone(v)); }
    let v = Arc::new(f(tools)?);
    if g.len() >= 8 { g.remove(0); }
    g.push((tools.to_owned(), Arc::clone(&v)));
    Ok(v)
}
pub(super) fn make_tool_call(id: String, name: String, arguments: String, extra_content: Option<Box<RawValue>>) -> ToolCall {
    ToolCall { id, kind: "function".into(), function: ToolCallFunction { name, arguments }, extra_content }
}
/// L2.1 prep helper: returns a ready `ToolCall` once streamed arguments form a
/// complete JSON object (for speculative dispatch once `StreamDelta::ToolCallReady`
/// is wired into `stream.rs` + `agent.rs` post-merge).
#[allow(dead_code)]
pub(crate) fn try_ready_tool_call(id: &str, name: &str, arguments: &str) -> Option<ToolCall> {
    if id.is_empty() || name.is_empty() { return None; }
    let trimmed = arguments.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') { return None; }
    serde_json::from_str::<serde::de::IgnoredAny>(trimmed).ok()?;
    Some(make_tool_call(id.to_owned(), name.to_owned(), arguments.to_owned(), None))
}
pub(super) enum SseFeed { Fed, Cancelled, OverLimit, Ended(Unfinished) }
pub(super) async fn feed_sse<S, B, E>(
    stream: &mut S, events: &mut SseEvents, cancelled: &CancelToken, idle: Duration, received: &mut usize, eof_msg: &str,
) -> SseFeed
where S: futures_util::Stream<Item = Result<B, E>> + Unpin, B: AsRef<[u8]> {
    let next = if cancelled.is_cancelled() { return SseFeed::Cancelled; }
        else if let Some(c) = futures_util::FutureExt::now_or_never(stream.next()) { Ok(c) }
        else { tokio::select! { c = tokio::time::timeout(idle, stream.next()) => c, _ = cancelled.cancelled() => return SseFeed::Cancelled } };
    let Ok(Some(Ok(chunk))) = next else {
        return SseFeed::Ended(if next.is_err() { Unfinished::Silent(silence(idle)) } else { Unfinished::Interrupted(eof_msg.into()) });
    };
    let bytes = chunk.as_ref();
    if bytes.len() > MAX_RESPONSE_BYTES - *received { return SseFeed::OverLimit; }
    *received += bytes.len();
    if events.cursor == events.buffer.len() {
        events.buffer.clear();
        events.scanned = 0;
    } else if events.cursor > 0 {
        events.buffer.drain(..events.cursor);
        events.scanned = events.scanned.saturating_sub(events.cursor);
    }
    events.cursor = 0;
    events.buffer.extend_from_slice(bytes);
    SseFeed::Fed
}
fn server_failure(error: &Value, raw: &str) -> ServerFailure {
    let code = &error["code"];
    let status = code.as_u64().or_else(|| code.as_str()?.parse().ok());
    let kinds = || [code, &error["type"]].into_iter().filter_map(Value::as_str);
    let quota = kinds().any(|k| k.contains("quota"));
    let message = error["message"].as_str().or(error.as_str()).map_or_else(|| describe_backend(raw), |m| truncate(m, 600));
    let low = message.to_ascii_lowercase();
    let msg_rl = status.is_none() && !quota && !low.contains("insufficient_quota") && (low.contains("rate limit reached") || low.contains("too many requests"));
    let retryable = !quota && match status {
        Some(s) => u16::try_from(s).is_ok_and(is_retryable_status),
        None => msg_rl || kinds().any(|k| ["rate_limit", "overloaded", "server_error"].iter().any(|w| k.contains(w))),
    };
    let limited = retryable && (status == Some(429) || msg_rl || kinds().any(|k| k.contains("rate_limit")));
    let gateway = retryable && status.is_some_and(|s| u16::try_from(s).is_ok_and(is_gateway_status));
    let code = match code { Value::Null => String::new(), Value::String(c) => format!(" ({c})"), c => format!(" ({c})") };
    ServerFailure { message: format!("backend reported an error{code}: {message}"), retryable, limited, gateway }
}
#[inline]
fn fast_plain_str(b: &[u8]) -> Option<(&str, &[u8])> {
    let end = memchr::memchr2(b'"', b'\\', b)?;
    (b[end] == b'"' && !b[..end].iter().any(|&c| c < 0x20)).then(|| Some((std::str::from_utf8(&b[..end]).ok()?, &b[end + 1..]))).flatten()
}
#[inline]
fn fast_uint(b: &[u8]) -> Option<&[u8]> {
    match *b.first()? {
        b'0' => (!b.get(1).is_some_and(u8::is_ascii_digit)).then_some(&b[1..]),
        b'1'..=b'9' => {
            let n = b.iter().position(|c| !c.is_ascii_digit()).unwrap_or(b.len());
            (n <= 18).then_some(&b[n..])
        }
        _ => None,
    }
}
#[inline]
fn fast_content_delta(data: &[u8]) -> Option<&str> {
    if let Some(r) = data.strip_prefix(b"{\"choices\":[{\"delta\":{\"content\":\"") {
        let (t, tail) = fast_plain_str(r)?;
        return matches!(tail, b"}}]}" | b"},\"finish_reason\":null}]}").then_some(t);
    }
    let mut s = data.strip_prefix(b"{")?;
    while s.strip_prefix(b"\"choices\":[{").is_none() {
        let (k, r) = fast_plain_str(s.strip_prefix(b"\"")?)?;
        if !matches!(k, "id" | "object" | "created" | "model" | "system_fingerprint" | "service_tier" | "provider") { return None; }
        let r = r.strip_prefix(b":")?;
        s = (if let Some(v) = r.strip_prefix(b"\"") { fast_plain_str(v)?.1 } else if let Some(v) = r.strip_prefix(b"null") { v } else { fast_uint(r)? }).strip_prefix(b",")?;
    }
    s = s.strip_prefix(b"\"choices\":[{")?;
    if let Some(r) = s.strip_prefix(b"\"index\":") { s = fast_uint(r)?.strip_prefix(b",")?; }
    let (t, tail) = fast_plain_str(s.strip_prefix(b"\"delta\":{\"content\":\"")?)?;
    let (mut tail, mut fin) = (tail.strip_prefix(b"}")?, false);
    while let Some(r) = tail.strip_prefix(b",") {
        tail = if let Some(x) = r.strip_prefix(b"\"logprobs\":null") { x }
            else if let Some(x) = r.strip_prefix(b"\"finish_reason\":null") { if fin { return None; } fin = true; x }
            else { fast_uint(r.strip_prefix(b"\"index\":")?)? };
    }
    matches!(tail.strip_prefix(b"}]")?, b"}" | b",\"usage\":null}").then_some(t)
}
async fn read_sse(
    resp: reqwest::Response, cancelled: &CancelToken, idle: Duration, on_delta: &mut impl FnMut(StreamDelta),
) -> (CompletionResult, Option<Unfinished>) {
    let close = conn_closes(&resp);
    let mut res = CompletionResult { finish_reason: "stop".into(), ..Default::default() };
    let (mut refusal, mut details, mut open_details, mut partials) = (String::new(), Vec::<Value>::new(), OpenDetails::new(), Vec::<PartialToolCall>::new());
    let (mut saw_term, mut deadline, mut unfinished) = (false, None::<tokio::time::Instant>, None);
    let (mut buf, mut stream, mut received) = (Vec::<u8>::new(), resp.bytes_stream(), 0usize);
    'outer: loop {
        let wait = match deadline {
            Some(d) => match d.checked_duration_since(tokio::time::Instant::now()) {
                Some(l) if !l.is_zero() => l,
                _ => { if saw_term && !close { drain(stream); } break }
            },
            None => idle,
        };
        let next = if cancelled.is_cancelled() { res.finish_reason = "cancelled".into(); break; }
            else if let Some(c) = futures_util::FutureExt::now_or_never(stream.next()) { Ok(c) }
            else { tokio::select! { c = tokio::time::timeout(wait, stream.next()) => c, _ = cancelled.cancelled() => { res.finish_reason = "cancelled".into(); break; } } };
        let Ok(next) = next else {
            if saw_term { if !close { drain(stream); } }
            else { (res.finish_reason, unfinished) = (TRUNCATED.into(), Some(Unfinished::Silent(silence(idle)))); }
            break;
        };
        let Some(chunk) = next else {
            if !saw_term { unfinished = Some(Unfinished::Interrupted("the stream ended before the reply finished".into())); }
            break;
        };
        let chunk = match chunk {
            Ok(c) if c.len() <= MAX_RESPONSE_BYTES - received => c,
            Ok(_) => { (saw_term, res.finish_reason) = (false, TRUNCATED.into()); break; }
            Err(_) if saw_term => break,
            Err(e) => { (res.finish_reason, unfinished) = (TRUNCATED.into(), Some(Unfinished::Interrupted(describe_transport(&e)))); break; }
        };
        received += chunk.len();
        let (mut pos, mut used_buf) = (0usize, false);
        loop {
            if used_buf { buf.clear(); used_buf = false; }
            let Some(rel) = memchr::memchr(b'\n', &chunk[pos..]) else {
                if pos < chunk.len() { buf.extend_from_slice(&chunk[pos..]); }
                break;
            };
            let (start, end) = (pos, pos + rel);
            pos = end + 1 + usize::from(chunk.get(end + 1) == Some(&b'\n'));
            let raw_line: &[u8] = if !buf.is_empty() { buf.extend_from_slice(&chunk[start..end]); used_buf = true; &buf } else { &chunk[start..end] };
            let line = raw_line.trim_ascii();
            if line.is_empty() || line.first() == Some(&b':') { continue; }
            let Some(data) = data_line(line) else { continue };
            if data == b"[DONE]" { saw_term = true; if !close { drain(stream); } break 'outer; }
            if let Some(text) = fast_content_delta(data) {
                if !text.is_empty() {
                    if res.content.is_empty() { res.content.reserve((chunk.len() / 4).clamp(1024, 16384)); }
                    res.content.push_str(text); on_delta(StreamDelta::Content(text.to_owned()));
                }
                continue;
            }
            let parsed = match serde_json::from_slice::<StreamChunk>(data) {
                Ok(c) => c,
                Err(_) if saw_term => break 'outer,
                Err(e) => {
                    (res.finish_reason, unfinished) = (TRUNCATED.into(), Some(Unfinished::Interrupted(format!("the stream carried a line this client cannot read: {e}"))));
                    break 'outer;
                }
            };
            let has_usage = parsed.usage.as_ref().is_some_and(Value::is_object);
            if let Some(u) = parsed.usage.as_ref().and_then(parse_usage) {
                res.usage = Some(u);
                if saw_term {
                    let soon = tokio::time::Instant::now() + idle.min(FINISHED_USAGE_GRACE);
                    deadline = Some(deadline.map_or(soon, |d| d.min(soon)));
                }
            }
            let mut choice = parsed.choices.and_then(|c| c.0);
            let error = parsed.error.or_else(|| choice.as_mut()?.error.take());
            if error.is_some() || choice.as_ref().is_some_and(|c| c.finish_reason.as_deref() == Some("error")) {
                unfinished = Some(error.map_or_else(
                    || Unfinished::Interrupted("the server ended the stream with finish_reason error and no error".into()),
                    |err| Unfinished::Failed(server_failure(&err, &String::from_utf8_lossy(data))),
                ));
                break 'outer;
            }
            let Some(choice) = choice else {
                if saw_term && has_usage { if !close { drain(stream); } break 'outer; }
                continue;
            };
            if choice.delta.is_none() && choice.message.is_some() && res.content.is_empty() && partials.is_empty() {
                let whole = serde_json::from_slice::<Value>(data).map_err(|e| format!("bad JSON response: {e}"));
                match whole.and_then(|v| parse_complete_response(&v, on_delta)) {
                    Ok(reply) => return (reply, None),
                    Err(msg) => { unfinished = fatal(msg); break 'outer; }
                }
            }
            if let Some(reason) = choice.finish_reason {
                saw_term = true;
                let g = if has_usage { FINISHED_USAGE_GRACE } else { FINISHED_GRACE };
                let target = tokio::time::Instant::now() + idle.min(g);
                deadline = Some(deadline.map_or(target, |d| d.min(target)));
                res.finish_reason = reason;
            }
            let delta = choice.delta.unwrap_or_default();
            if let Some(text) = delta.content.filter(|t| !t.is_empty()) {
                if res.content.is_empty() { res.content.reserve((chunk.len() / 4).clamp(1024, 16384)); }
                res.content.push_str(&text); on_delta(StreamDelta::Content(text.into_owned()));
            }
            refusal.push_str(delta.refusal.as_deref().unwrap_or_default());
            if let Some(t) = delta.reasoning_content.as_deref() { res.reasoning_content.get_or_insert_with(String::new).push_str(t); }
            if let Some(t) = delta.reasoning.as_deref() { res.reasoning.get_or_insert_with(String::new).push_str(t); }
            if let Some(t) = delta.reasoning_content.or(delta.reasoning).filter(|t| !t.is_empty()) { on_delta(StreamDelta::Reasoning(t.into_owned())); }
            if let Some(Value::Array(parts)) = delta.reasoning_details {
                for p in parts { merge_reasoning_detail(&mut details, &mut open_details, p); }
            }
            for tc in delta.tool_calls.into_iter().flatten() {
                let (name, args) = tc.function.map_or((None, None), |f| (f.name, f.arguments));
                let (id, name) = (tc.id.filter(|s| !s.is_empty()), name.filter(|s| !s.is_empty()));
                let Some(at) = tool_slot(&mut partials, tc.index, id.as_deref(), name.as_deref(), args.as_ref()) else {
                    (saw_term, res.finish_reason) = (false, TRUNCATED.into());
                    break 'outer;
                };
                let call = &mut partials[at];
                if let Some(id) = id.filter(|_| call.id.is_empty()) { call.id = id; }
                match name {
                    Some(n) if n == call.name => call.name_repeats += 1,
                    Some(n) => { call.name.push_str(&call.name.repeat(std::mem::take(&mut call.name_repeats))); call.name.push_str(&n); }
                    None => {}
                }
                match args { Some(Value::String(a)) => call.arguments.push_str(&a), Some(a) => call.arguments = a.to_string(), None => {} }
                if let Some(extra) = tc.extra_content { call.extra_content = Some(extra); }
            }
        }
        if used_buf { buf.clear(); }
    }
    if !saw_term && res.finish_reason != "cancelled" { res.finish_reason = TRUNCATED.into(); }
    res.reasoning_details = (!details.is_empty()).then(|| serde_json::value::to_raw_value(&details).ok()).flatten();
    let (res, empty_tc) = finish_chat_result(res, refusal, partials, on_delta);
    if empty_tc && unfinished.is_none() { unfinished = fatal("backend ended the reply with finish_reason tool_calls but sent no tool call"); }
    (res, unfinished)
}
fn finish_chat_result(mut r: CompletionResult, refusal: String, mut partials: Vec<PartialToolCall>, on_delta: &mut impl FnMut(StreamDelta)) -> (CompletionResult, bool) {
    partials.retain(|p| !p.name.is_empty());
    let mut taken: std::collections::HashSet<_> = partials.iter().map(|p| p.id.clone()).collect();
    let mut seen = std::collections::HashSet::with_capacity(partials.len());
    r.tool_calls = partials.into_iter().enumerate().map(|(i, p)| {
        let id = if !p.id.is_empty() && seen.insert(p.id.clone()) { p.id } else {
            let (pre, start) = if p.id.is_empty() { ("call", i) } else { (p.id.as_str(), 1) };
            (start..).map(|k| format!("{pre}_{k}")).find(|c| taken.insert(c.clone())).unwrap()
        };
        make_tool_call(id, p.name, p.arguments, p.extra_content)
    }).collect();
    if !r.tool_calls.is_empty() && r.finish_reason == "stop" { r.finish_reason = "tool_calls".into(); }
    let empty_tc = r.tool_calls.is_empty() && r.content.is_empty() && r.finish_reason == "tool_calls";
    let ne = |k: &Option<String>| k.as_deref().is_some_and(|t| !t.is_empty());
    (r.reasoning_content, r.reasoning) = if ne(&r.reasoning_content) || (r.reasoning_content.is_some() && !ne(&r.reasoning)) { (r.reasoning_content, None) } else { (None, r.reasoning) };
    if r.content.is_empty() && !refusal.is_empty() {
        if r.tool_calls.is_empty() && r.finish_reason == "stop" { r.finish_reason = "refusal".into(); }
        on_delta(StreamDelta::Content(refusal.clone()));
        r.content = refusal;
    }
    (r, empty_tc)
}
type OpenDetails = HashMap<(u64, &'static str), usize>;
fn merge_reasoning_detail(details: &mut Vec<Value>, open: &mut OpenDetails, part: Value) {
    let tk = match part["type"].as_str() { Some("reasoning.text") => "text", Some("reasoning.summary") => "summary", _ => { details.push(part); return; } };
    let Some(idx) = part["index"].as_u64() else { details.push(part); return; };
    let cont = open.get(&(idx, tk)).map(|&at| &mut details[at]).filter(|e| e["id"].is_null() || part["id"].is_null() || e["id"] == part["id"]);
    let Some(Value::Object(entry)) = cont else { open.insert((idx, tk), details.len()); details.push(part); return; };
    let Value::Object(part) = part else { return };
    for (k, v) in part {
        match entry.get_mut(&k) {
            Some(Value::String(h)) if k == tk => if let Value::String(m) = v { h.push_str(&m); },
            Some(h) if !h.is_null() && h.as_str() != Some("") => {}
            _ => { entry.insert(k, v); }
        }
    }
}
fn cancelled_response() -> CompletionResult {
    CompletionResult { finish_reason: "cancelled".into(), ..Default::default() }
}
async fn read_body(resp: reqwest::Response, cancelled: &CancelToken, idle: Duration) -> Result<Option<Vec<u8>>, String> {
    let (mut body, mut stream) = (Vec::new(), resp.bytes_stream());
    loop {
        let next = tokio::select! { _ = cancelled.cancelled() => return Ok(None), n = tokio::time::timeout(idle, stream.next()) => n };
        let Ok(next) = next else { return Err(format!("response body failed: {}", silence(idle))); };
        let Some(chunk) = next else { return Ok(Some(body)); };
        let chunk = chunk.map_err(|e| format!("response body failed: {e}"))?;
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() { return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes")); }
        body.extend_from_slice(&chunk);
    }
}
pub(crate) fn strip_leading_think(content: &str) -> Option<String> {
    let trimmed = content.trim_start();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>")] {
        if let Some(body) = trimmed.strip_prefix(open) {
            let rest = body.find(close).map_or("", |i| &body[i + close.len()..]);
            return Some(rest.trim_start().to_string());
        }
    }
    None
}
pub(super) fn header_str<'a>(resp: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}
pub(super) fn image_content_parts(
    text: &str,
    text_type: &str,
    imgs: &[crate::types::Image],
    mk_img: impl Fn(&crate::types::Image) -> Value,
) -> Value {
    Value::Array(
        std::iter::once(json!({"type": text_type, "text": text}))
            .chain(imgs.iter().enumerate().flat_map(|(i, img)| {
                let lbl = (imgs.len() >= 2).then(|| img.label.as_deref().filter(|l| !l.is_empty())).flatten()
                    .map(|l| json!({"type": text_type, "text": format!("Image {}: {l}", i + 1)}));
                lbl.into_iter().chain(std::iter::once(mk_img(img)))
            }))
            .collect(),
    )
}
fn data_line(line: &[u8]) -> Option<&[u8]> {
    match line.strip_prefix(b"data:") {
        Some(d) => Some(d.trim_ascii()).filter(|d| !d.is_empty()),
        None => matches!(line.first(), Some(b'{' | b'[')).then_some(line),
    }
}
#[derive(Default)]
pub(super) struct SseEvents {
    buffer: Vec<u8>,
    cursor: usize,
    scanned: usize,
    data: Vec<u8>,
    single: Option<(usize, usize)>,
    clear_data: bool,
}
impl SseEvents {
    pub(super) fn next_event(&mut self) -> Option<&[u8]> {
        if std::mem::take(&mut self.clear_data) { self.data.clear(); }
        while let Some(rel) = memchr::memchr(b'\n', &self.buffer[self.scanned..]) {
            let (start, pos) = (self.cursor, self.scanned + rel);
            (self.cursor, self.scanned) = (pos + 1, pos + 1);
            let line = self.buffer[start..pos].trim_ascii();
            if let Some(bytes) = data_line(line) {
                let lo = bytes.as_ptr() as usize - self.buffer.as_ptr() as usize;
                let hi = lo + bytes.len();
                if self.data.is_empty() && self.single.is_none() {
                    if self.buffer.get(pos + 1) == Some(&b'\n') { (self.cursor, self.scanned) = (pos + 2, pos + 2); return Some(&self.buffer[lo..hi]); }
                    self.single = Some((lo, hi));
                } else {
                    if let Some((a, b)) = self.single.take() { self.data.extend_from_slice(&self.buffer[a..b]); }
                    self.data.push(b'\n');
                    self.data.extend_from_slice(&self.buffer[lo..hi]);
                }
            } else if line.is_empty() {
                if let Some((a, b)) = self.single.take() { return Some(&self.buffer[a..b]); }
                if !self.data.is_empty() { self.clear_data = true; return Some(&self.data); }
            }
        }
        self.scanned = self.buffer.len();
        if let Some((a, b)) = self.single.take() { self.data.extend_from_slice(&self.buffer[a..b]); }
        None
    }
}
fn parse_complete_response(v: &Value, on_delta: &mut impl FnMut(StreamDelta)) -> Result<CompletionResult, String> {
    let choice = v["choices"].get(0).ok_or_else(|| format!("response had no choices: {}", truncate(&v.to_string(), 400)))?;
    let msg = &choice["message"];
    let content = msg["content"].as_str().unwrap_or("").to_string();
    if !content.is_empty() { on_delta(StreamDelta::Content(content.clone())); }
    let mut partials = Vec::new();
    if let Some(calls) = msg["tool_calls"].as_array() {
        if calls.len() > MAX_TOOL_CALLS { return Err(format!("response exceeded {MAX_TOOL_CALLS} tool calls")); }
        for tc in calls {
            let arguments = match &tc["function"]["arguments"] { Value::String(a) => a.clone(), Value::Null => String::new(), a => a.to_string() };
            partials.push(PartialToolCall {
                id: tc["id"].as_str().unwrap_or("").into(), name: tc["function"]["name"].as_str().unwrap_or("").into(),
                arguments, extra_content: opaque(&tc["extra_content"]), ..Default::default()
            });
        }
    }
    let rd = Some(&msg["reasoning_details"]).filter(|d| d.as_array().is_some_and(|a| !a.is_empty())).and_then(opaque);
    let base = CompletionResult {
        content, reasoning_content: msg["reasoning_content"].as_str().map(str::to_string),
        reasoning: msg["reasoning"].as_str().map(str::to_string), reasoning_details: rd,
        finish_reason: choice["finish_reason"].as_str().unwrap_or("stop").into(), usage: parse_usage(&v["usage"]), ..Default::default()
    };
    let (result, empty_tc) = finish_chat_result(base, msg["refusal"].as_str().unwrap_or_default().into(), partials, on_delta);
    if empty_tc { return Err("backend ended the reply with finish_reason tool_calls but sent no tool call".into()); }
    Ok(result)
}
fn opaque(v: &Value) -> Option<Box<RawValue>> {
    (!v.is_null()).then(|| serde_json::value::to_raw_value(v).ok()).flatten()
}
fn tool_slot(
    partials: &mut Vec<PartialToolCall>, index: Option<u64>, id: Option<&str>, name: Option<&str>, args: Option<&Value>,
) -> Option<usize> {
    if index.is_some_and(|i| i >= MAX_TOOL_CALLS as u64) { return None; }
    let latest = match index {
        Some(i) => partials.iter().rposition(|c| c.index.unwrap_or(0) == i),
        None => id.and_then(|id| partials.iter().rposition(|c| c.id == id)).or(partials.len().checked_sub(1)),
    };
    let ok = |a: &str| serde_json::from_str::<serde::de::IgnoredAny>(a).is_ok();
    let starts = |c: &PartialToolCall| {
        if name.is_none() || c.name.is_empty() { return false; }
        match id {
            Some(id) if !c.id.is_empty() => id != c.id,
            _ if index.is_some() => false,
            _ => ok(&c.arguments) && match args { Some(Value::String(a)) => a.trim_start().starts_with('{') && ok(a), Some(a) => a.is_object(), None => false },
        }
    };
    if let Some(at) = latest.filter(|&at| !starts(&partials[at])) { return Some(at); }
    if partials.len() >= MAX_TOOL_CALLS { return None; }
    partials.push(PartialToolCall { index, ..Default::default() });
    Some(partials.len() - 1)
}
fn describe_transport(e: &reqwest::Error) -> String {
    use std::error::Error;
    let (mut out, mut src) = (e.to_string(), e.source());
    while let Some(c) = src {
        let t = c.to_string();
        if !out.contains(&t) { out.push_str(": "); out.push_str(&t); }
        src = c.source();
    }
    truncate(&out, 600)
}
fn never_connected(e: &reqwest::Error, proxied: bool) -> Option<(String, &'static str)> {
    use std::error::Error;
    if !e.is_connect() || proxied { return None; }
    let chain = || std::iter::successors(e.source(), |&c| c.source());
    let io_kind = |k| chain().any(|c| std::iter::successors(c.downcast_ref::<std::io::Error>(), |io| io.get_ref()?.downcast_ref()).any(|io| io.kind() == k));
    let inner = || truncate(&chain().last().map_or_else(|| e.to_string(), ToString::to_string), 600);
    let (cause, repair) = if e.is_timeout() {
        ("timed out".into(), "nothing answered; check that the host is up and that base_url names it (openmax --spec settings)")
    } else if io_kind(std::io::ErrorKind::ConnectionRefused) {
        ("connection refused".into(), "nothing is listening there; start the server or fix base_url (openmax --spec settings)")
    } else if chain().any(|c| c.to_string() == "dns error") {
        let w = inner();
        (format!("DNS lookup failed: {}", w.strip_prefix("failed to lookup address information: ").unwrap_or(&w)), "fix the host in base_url or check the network (openmax --spec settings)")
    } else if io_kind(std::io::ErrorKind::InvalidData) { (format!("TLS handshake failed: {}", inner()), "") }
    else { (inner(), "") };
    let server = e.url().and_then(|u| Some(format!("{}:{}", u.host_str()?, u.port_or_known_default()?))).unwrap_or_else(|| "base_url".into());
    Some((format!("cannot connect to {server} ({cause})"), repair))
}
fn describe_backend(body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let err = &parsed["error"];
    truncate(err.get("message").unwrap_or(err).as_str().unwrap_or(body), 600)
}
fn thought_requires_text(m: &str) -> bool {
    m.contains("content items of type 'thinking' must be followed by content items of type 'text'")
}
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max { s.to_string() } else { format!("{}…", &s[..crate::text::floor_char_boundary(s, max)]) }
}
const MAX_ATTEMPTS: u32 = 8;
const GATEWAY_ATTEMPTS: u32 = 14;
const RATE_LIMIT_ATTEMPTS: u32 = 20;
const UNREACHED_ATTEMPTS: u32 = 3;
const CUT_RETRIES: u32 = 2;
#[cfg(not(test))]
const BACKOFF_UNIT: Duration = Duration::from_secs(1);
#[cfg(test)]
const BACKOFF_UNIT: Duration = Duration::from_millis(1);
const BACKOFF_CAP: u32 = 16;
const RETRY_AFTER_CAP_SECS: u64 = 60;
fn is_retryable_status(c: u16) -> bool { matches!(c, 408 | 429 | 500 | 502..=504 | 520 | 522 | 524 | 529) }
fn is_gateway_status(c: u16) -> bool { matches!(c, 502..=504 | 522 | 524) }
fn quota_exhausted(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return false };
    let Some(err) = v.get("error") else { return false };
    ["code", "type"].iter().any(|k| err.get(k).and_then(Value::as_str) == Some("insufficient_quota"))
}
fn backoff(attempt: u32, asked: Option<u64>) -> Duration {
    let set = cfg!(all(debug_assertions, not(test)))
        .then(|| std::env::var("OPENMAX_TEST_BACKOFF_UNIT_MS").ok()?.parse().ok())
        .flatten();
    let unit = set.map_or(BACKOFF_UNIT, Duration::from_millis);
    let floor = unit.saturating_mul(1u32 << attempt.saturating_sub(1).min(8)).min(unit * BACKOFF_CAP);
    let asked = unit.saturating_mul(asked.unwrap_or(0).min(RETRY_AFTER_CAP_SECS) as u32);
    let draw = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), attempt);
    floor.max(asked) + floor.mul_f64(draw as f64 / u64::MAX as f64 / 4.0)
}
fn silence(idle: Duration) -> String { format!("the endpoint sent nothing for {}s", idle.as_secs_f64()) }
fn plain_http_refusal_url(url: &reqwest::Url) -> Option<String> {
    let host = (url.scheme() == "http").then(|| url.host_str()).flatten()?;
    (!providers::is_loopback_host(host, true)).then(|| {
        format!("refusing to send credentials over plain http to {host}, where anyone on the network path can read them: use an https base_url, or a loopback address (127.0.0.1, ::1, or localhost) for a server on this machine. A server that needs no key works over http once none is configured for it (api_key, api_key_env, OPENMAX_API_KEY, a credential header such as Authorization or X-API-Key, or user:password in the base_url)")
    })
}
#[cfg(test)]
fn plain_http_refusal(base_url: &str) -> Option<String> { plain_http_refusal_url(&reqwest::Url::parse(base_url.trim()).ok()?) }
pub fn is_credential_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["auth", "key", "token", "secret", "password", "credential", "cookie"].iter().any(|w| n.contains(w))
}
fn same_server_redirect(attempt: reqwest::redirect::Attempt) -> reqwest::redirect::Action {
    let server = |u: &reqwest::Url| (u.scheme().to_string(), u.host_str().map(str::to_string), u.port_or_known_default());
    let next = server(attempt.url());
    if attempt.previous().len() > 10 {
        attempt.error("too many redirects")
    } else if attempt.previous().first().map(server) == Some(next) {
        attempt.follow()
    } else {
        let to = attempt.url().origin().ascii_serialization();
        attempt.error(format!("refusing to follow a redirect to {to}, a server other than the one base_url names: a request and its credentials go only to that server, by scheme, host, and port. If {to} is the endpoint, point base_url at it"))
    }
}
fn naming_wait(mut err: String, beyond_cap: Option<u64>) -> String {
    if let Some(s) = beyond_cap { err.push_str(&format!(" (the server asks for a retry after {s}s)")); }
    err
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    const FINISHED: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    const SILENT_FOR: std::time::Duration = std::time::Duration::from_millis(250);

    fn finished_response() -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{FINISHED}")
    }

    fn spawn_sse_once(sse: &str) -> String {
        serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"), None, None)
    }

    pub(crate) fn spawn_recording_once(response: String) -> (String, std::sync::mpsc::Receiver<String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (serve_once(response, None, Some(tx)), rx)
    }

    fn read_http_req(stream: &mut std::net::TcpStream) -> Option<String> {
        use std::io::Read as _;
        let (mut buf, mut byte) = (Vec::new(), [0u8; 1]);
        while !buf.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).ok()? != 1 { return None; }
            buf.push(byte[0]);
        }
        let headers = String::from_utf8_lossy(&buf).into_owned();
        let len: usize = headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
        }).unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 && stream.read_exact(&mut body).is_err() { return None; }
        Some(format!("{headers}{}", String::from_utf8_lossy(&body)))
    }

    fn serve_once(response: String, hold: Option<std::sync::mpsc::Receiver<()>>, head: Option<std::sync::mpsc::Sender<String>>) -> String {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let Some(req) = read_http_req(&mut stream) else { return };
            if let Some(tx) = head { let _ = tx.send(req); }
            let _ = stream.write_all(response.as_bytes());
            if let Some(h) = hold { let _ = h.recv(); }
        });
        format!("http://{addr}/v1")
    }

    pub(crate) fn spawn_sse_sequence(bodies: Vec<String>) -> (String, Arc<std::sync::Mutex<usize>>) {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(std::sync::Mutex::new(0usize));
        let count = served.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for sse in bodies {
                let Ok((mut stream, _)) = listener.accept() else { return };
                if read_http_req(&mut stream).is_none() { return; }
                *count.lock().unwrap() += 1;
                if sse.is_empty() { continue; }
                if sse == "SILENT" { held.push(stream); continue; }
                if let Some(p) = sse.strip_prefix("STALL:") {
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{p}\r\n", p.len()).as_bytes());
                    held.push(stream);
                    continue;
                }
                if let Some(p) = sse.strip_prefix("KEEPALIVE:") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
                    for _ in 0..12 { std::thread::sleep(SILENT_FOR / 5); let _ = stream.write_all(b": keepalive\n\n"); }
                    let _ = stream.write_all(p.as_bytes());
                    continue;
                }
                let raw = if let Some(r) = sse.strip_prefix("RAW:") {
                    r.to_string()
                } else if let Some(p) = sse.strip_prefix("CHUNKED:") {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{p}\r\n", p.len())
                } else if let Some(j) = sse.strip_prefix("JSON:") {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{j}", j.len())
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}")
                };
                let _ = stream.write_all(raw.as_bytes());
            }
        });
        (format!("http://{addr}/v1"), served)
    }

    fn status_response(status: &str, headers: &str, body: &str) -> String {
        format!("RAW:HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    fn gateway_error_chunk(code: Value, message: &str) -> String {
        format!("data: {}\n\ndata: [DONE]\n\n", json!({"id":"g","object":"chat.completion.chunk","error":{"code":code,"message":message},"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]}))
    }

    async fn stream_once(sse: &str) -> CompletionResult {
        let c = ChatClient::new(spawn_sse_once(sse), None, "m".into(), None, 64);
        c.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap()
    }

    async fn try_seq(bodies: Vec<String>, idle: std::time::Duration) -> (Result<CompletionResult, String>, Vec<String>, usize) {
        let (url, served) = spawn_sse_sequence(bodies);
        let mut deltas = Vec::new();
        let mut c = ChatClient::new(url, None, "m".into(), None, 64);
        c.idle_timeout = idle;
        let res = c.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |d| {
            deltas.push(match d {
                StreamDelta::Content(t) => format!("c:{t}"),
                StreamDelta::Reasoning(t) => format!("r:{t}"),
                StreamDelta::Retry { attempt, max_attempts, reason } => format!("retry:{attempt}/{max_attempts}:{reason}"),
                StreamDelta::Usage(u) => format!("u:{}", u.completion_tokens),
                StreamDelta::ThoughtRepresentationRefused => "refused".into(),
            });
        }).await;
        let n = *served.lock().unwrap();
        (res, deltas, n)
    }

    fn bash_call() -> ToolCall {
        ToolCall { id: "c1".into(), kind: "function".into(), function: ToolCallFunction { name: "bash".into(), arguments: "{}".into() }, extra_content: None }
    }

    fn wire(messages: &[ChatMessage], origin: &str) -> String {
        serde_json::to_string(&WireMessages(messages, origin, false, false, false, false)).unwrap()
    }

    fn req_body(c: &ChatClient, messages: &[ChatMessage]) -> String {
        String::from_utf8(serialize_chat_request_body(c, messages, c.reply_reserve, "").unwrap()).unwrap()
    }

    #[tokio::test]
    async fn credential_host_isolation_plain_http_and_redirects() {
        let dir = std::env::temp_dir().join(format!("omx-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_cat = |url: &str| std::fs::write(crate::providers::providers_path(&dir), json!({"providers":{"local":{"base_url":url,"models":[{"id":"m","context_tokens":8192}]}}}).to_string()).unwrap();
        let mut settings = crate::config::Settings { provider: Some("local".into()), model: "m".into(), base_url: "https://api.example.com/v1".into(), api_key: Some("sk-settings".into()), ..Default::default() };
        let refusal = r#"{"error":{"message":"missing credentials"}}"#;
        let (url, heads) = spawn_recording_once(format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}", refusal.len()));
        write_cat(&url);
        let ep = crate::providers::resolve(&settings, &dir).unwrap();
        let err = ChatClient::from_endpoint(&ep).stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.err().unwrap();
        let h = heads.recv_timeout(std::time::Duration::from_secs(3)).unwrap().to_ascii_lowercase();
        assert!(!h.contains("sk-settings") && !h.contains("authorization") && err.contains("401"));
        let (url2, heads2) = spawn_recording_once(finished_response());
        write_cat(&url2);
        settings.base_url = url2.trim_end_matches("/v1").into();
        let ep2 = crate::providers::resolve(&settings, &dir).unwrap();
        assert_eq!(ChatClient::from_endpoint(&ep2).stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap().content, "all of it");
        assert!(heads2.recv_timeout(std::time::Duration::from_secs(3)).unwrap().to_ascii_lowercase().contains("authorization: bearer sk-settings"));
        let _ = std::fs::remove_dir_all(dir);

        for (u, key, hdrs) in [
            ("http://models.example.invalid/v1", Some("sk-test".into()), vec![]),
            ("http://models.example.invalid/v1", None, vec![("X-API-Key".into(), "sk-test".into())]),
            ("http://user:secret@models.example.invalid/v1", None, vec![]),
        ] {
            let mut c = ChatClient::new(u.into(), key, "m".into(), None, 64);
            c.headers = hdrs;
            let err = c.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.err().unwrap();
            assert!(err.starts_with("refusing to send") && !err.contains("secret"));
        }
        for ok in ["https://api.example.com/v1", "http://127.0.0.1:11434/v1", "http://localhost:1234/v1", "http://[::1]:8080/v1", "http://[::ffff:127.0.0.1]/v1"] { assert!(plain_http_refusal(ok).is_none(), "{ok}"); }
        for bad in ["http://api.example.com/v1", "http://192.168.1.5:8000/v1", "http://localhost.example.com/v1"] { assert!(plain_http_refusal(bad).is_some(), "{bad}"); }
        for (name, cred) in [("Authorization", true), ("X-API-Key", true), ("Cookie", true), ("X-Client-Secret", true), ("X-Route", false), ("HTTP-Referer", false)] {
            let mut c = ChatClient::new("http://models.example.invalid/v1".into(), None, "m".into(), None, 64);
            c.headers = vec![(name.into(), "v".into())];
            assert_eq!(c.sends_credential(), cred, "{name}");
        }

        let (elsewhere, e_heads) = spawn_recording_once(finished_response());
        let elsewhere = elsewhere.trim_end_matches("/v1").to_string();
        let moved = |loc: &str| status_response("307 Temporary Redirect", &format!("Location: {loc}\r\n"), "");
        let (url, served) = spawn_sse_sequence(vec![moved(&format!("{elsewhere}/v1/chat/completions"))]);
        let mut c = ChatClient::new(url, None, "m".into(), None, 64);
        c.headers = vec![("X-API-Key".into(), "sk-test".into())];
        let err = c.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.err().unwrap();
        assert!(err.contains("redirect") && !err.contains("sk-test") && e_heads.try_recv().is_err() && *served.lock().unwrap() == 1);
        let (url, served) = spawn_sse_sequence(vec![moved("/v2/chat/completions"), FINISHED.into()]);
        assert_eq!(ChatClient::new(url, None, "m".into(), None, 64).stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap().content, "all of it");
        assert_eq!(*served.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn streamed_tool_calls_indexless_interleaved_reused_and_bounds() {
        assert_eq!(stream_once(&format!("{}\ndata: [DONE]\n\n", "x".repeat(17 * 1024 * 1024))).await.finish_reason, TRUNCATED);
        assert_eq!(stream_once("data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":128,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n").await.finish_reason, TRUNCATED);

        let stream_calls = |lines: Vec<Value>| async move {
            let mut body: String = lines.into_iter().map(|c| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"tool_calls":c},"finish_reason":null}]}))).collect();
            body.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
            stream_once(&body).await
        };
        let flat = |r: CompletionResult| r.tool_calls.into_iter().map(|c| (c.id, c.function.name, c.function.arguments)).collect::<Vec<_>>();
        let (a, b) = (r#"{"path":"a.txt"}"#, r#"{"path":"b.txt"}"#);
        let sig = json!({"google":{"thought_signature":"sigA=="}});
        let r1 = stream_calls(vec![json!([{"id":"f1","type":"function","function":{"name":"read_file","arguments":a},"extra_content":sig},{"id":"f2","type":"function","function":{"name":"read_file","arguments":b}}])]).await;
        assert_eq!(r1.tool_calls[0].extra_content.as_deref().map(RawValue::get), Some(sig.to_string().as_str()));
        assert_eq!(flat(r1), vec![("f1".into(), "read_file".into(), a.into()), ("f2".into(), "read_file".into(), b.into())]);

        assert_eq!(flat(stream_calls(vec![
            json!([{"id":"a","function":{"name":"read_file","arguments":"{\"path\":"}},{"id":"b","function":{"name":"grep","arguments":"{\"pattern\":"}}]),
            json!([{"id":"a","function":{"name":"read_file","arguments":"\"a.txt\"}"}},{"id":"b","function":{"arguments":"\"x\"}"}}]),
        ]).await), vec![("a".into(), "read_file".into(), a.into()), ("b".into(), "grep".into(), r#"{"pattern":"x"}"#.into())]);

        assert_eq!(flat(stream_calls(vec![
            json!([{"index":0,"id":"c1","function":{"name":"list_dir","arguments":""}}]),
            json!([{"index":0,"id":"c2","function":{"name":"grep","arguments":""}}]),
            json!([{"index":0,"function":{"arguments":"{\"p\":1}"}}]),
        ]).await), vec![("c1".into(), "list_dir".into(), "{}".into()), ("c2".into(), "grep".into(), r#"{"p":1}"#.into())]);

        assert_eq!(flat(stream_calls(vec![
            json!([{"index":0,"id":"c1","function":{"name":"re","arguments":""}}]),
            json!([{"index":0,"function":{"name":"re"}}]),
            json!([{"index":0,"function":{"name":"nder","arguments":{}}}]),
            json!([{"index":0,"function":{"name":"rerender"}}]),
        ]).await), vec![("c1".into(), "rerender".into(), "{}".into())]);

        let whole = |i: usize| json!([{"id":format!("c{i}"),"function":{"name":"bash","arguments":"{}"}}]);
        assert_eq!(stream_calls((0..MAX_TOOL_CALLS).map(whole).collect()).await.tool_calls.len(), MAX_TOOL_CALLS);
        assert_eq!(stream_calls((0..=MAX_TOOL_CALLS).map(whole).collect()).await.finish_reason, TRUNCATED);
    }

    #[tokio::test]
    async fn sse_framing_truncation_cancel_transport_and_one_shot_json() {
        assert_eq!(strip_leading_think("<think>a</think>\nok").as_deref(), Some("ok"));
        assert_eq!(strip_leading_think("<think>open").as_deref(), Some(""));
        assert_eq!(strip_leading_think("hi <think>x</think>"), None);
        assert_eq!(fast_content_delta(r#"{"choices":[{"delta":{"content":"hi 🦀"}}]}"#.as_bytes()), Some("hi 🦀"));
        assert_eq!(fast_content_delta(br#"{"id":"c1","object":"chat.completion.chunk","created":1700,"model":"m","choices":[{"index":0,"delta":{"content":"ok"},"logprobs":null,"finish_reason":null}],"usage":null}"#), Some("ok"));
        for rej in [br#"{"choices":[{"delta":{"content":"a\nb"}}]}"#.as_slice(), br#"{"choices":[{"delta":{"content":"a"},"finish_reason":"stop"}]}"#, br#"{"choices":[{"delta":{"content":"a"}}],"usage":{"prompt_tokens":1}}"#, br#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#, br#"{"choices":[{"delta":{"content":"a"}}]}x"#, br#"{"choices":[{"delta":{"content":"a"},"finish_reason":null,"finish_reason":null}]}"#, b"{\"choices\":[{\"delta\":{\"content\":\"\x01\"}}]}"] {
            assert_eq!(fast_content_delta(rej), None, "{}", String::from_utf8_lossy(rej));
        }
        assert_eq!(serde_json::from_slice::<StreamChunk>(br#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#).unwrap().choices.unwrap().0.unwrap().delta.unwrap().content.as_deref(), Some("a"));

        let cut_body = "data: {\"choices\":[{\"delta\":{\"content\":\"half\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n";
        let (cut, _, served) = try_seq(vec![cut_body.into(); 1 + CUT_RETRIES as usize], IDLE_TIMEOUT).await;
        let cut = cut.unwrap();
        assert_eq!((cut.finish_reason.as_str(), cut.content.as_str(), cut.tool_calls.len(), served), (TRUNCATED, "half", 1, 1 + CUT_RETRIES as usize));

        let empty_tc = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let (res, _, _) = try_seq(vec![empty_tc.into(); 3], IDLE_TIMEOUT).await;
        assert!(res.is_err());

        let (res, _, served) = try_seq(vec!["CHUNKED:data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n".into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("ok", 1));

        let (res, _, served) = try_seq(vec!["data: not-json\n\n".into(), FINISHED.into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let (res, _, _) = try_seq(vec!["JSON:{\"choices\":[{\"message\":{\"content\":\"ans\",\"reasoning_content\":\"th\"},\"finish_reason\":\"stop\"}]}".into()], IDLE_TIMEOUT).await;
        let done = res.unwrap();
        assert_eq!((done.content.as_str(), done.reasoning_content.as_deref()), ("ans", Some("th")));

        for status in ["200 OK", "400 Bad Request"] {
            let (tx, rx) = std::sync::mpsc::channel();
            let url = serve_once(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 10000\r\n\r\n{{"), Some(rx), None);
            let cancel = Arc::new(crate::state::CancelToken::default());
            let c2 = cancel.clone();
            tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_millis(20)).await; c2.cancel(); });
            let out = tokio::time::timeout(std::time::Duration::from_secs(2), ChatClient::new(url, None, "m".into(), None, 64).stream_chat(&[ChatMessage::user("hi")], 64, "[]", cancel, |_| {})).await.unwrap().unwrap();
            let _ = tx.send(());
            assert_eq!(out.finish_reason, "cancelled");
        }
    }

    #[tokio::test]
    async fn retry_budgets_rate_limits_quota_gateway_and_cut_retries() {
        for c in [408, 429, 500, 502, 503, 504, 520, 522, 524, 529] { assert!(is_retryable_status(c), "{c}"); }
        for c in [400, 401, 403, 404, 413, 422, 501] { assert!(!is_retryable_status(c), "{c}"); }
        for c in [502, 503, 504, 522, 524] { assert!(is_gateway_status(c), "{c}"); }
        assert!(backoff(1, Some(40)) >= BACKOFF_UNIT * 40 && backoff(4, Some(3)) >= BACKOFF_UNIT * 8);
        assert!(quota_exhausted(r#"{"error":{"type":"insufficient_quota","code":null}}"#) && !quota_exhausted(r#"{"error":{"code":"rate_limit_exceeded"}}"#));

        let gw_502 = status_response("502 Bad Gateway", "", r#"{"error":{"message":"restarting"}}"#);
        let (res, deltas, served) = try_seq(vec![gw_502.clone(), FINISHED.into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));
        assert!(deltas[0].contains(&format!("retry:2/{GATEWAY_ATTEMPTS}:")));

        let (url, served) = spawn_sse_sequence(vec![gw_502; 2]);
        let cancel = Arc::new(crate::state::CancelToken::default());
        let c2 = cancel.clone();
        let res = ChatClient::new(url, None, "m".into(), None, 64).stream_chat(&[ChatMessage::user("hi")], 64, "[]", cancel, move |d| { if matches!(d, StreamDelta::Retry { .. }) { c2.cancel(); } }).await.unwrap();
        assert_eq!((res.finish_reason.as_str(), *served.lock().unwrap()), ("cancelled", 1));

        let quota = status_response("429 Too Many Requests", "", r#"{"error":{"message":"out","code":"insufficient_quota"}}"#);
        let (res, deltas, served) = try_seq(vec![quota, FINISHED.into()], IDLE_TIMEOUT).await;
        assert!(res.is_err() && served == 1 && deltas.is_empty());

        let huge_ra = status_response("429 Too Many Requests", "Retry-After: 99999\r\n", r#"{"error":{"message":"slow"}}"#);
        let (res, _, served) = try_seq(vec![huge_ra, FINISHED.into()], IDLE_TIMEOUT).await;
        assert!(res.is_err() && served == 1);

        let wrapped_429 = gateway_error_chunk(json!(429), "Rate limit reached");
        let (res, deltas, served) = try_seq(vec![wrapped_429; 10].into_iter().chain([FINISHED.into()]).collect(), IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 11));
        assert!(deltas[0].contains(&format!("retry:2/{RATE_LIMIT_ATTEMPTS}:")));

        let bare_err = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\ndata: [DONE]\n\n";
        let (res, _, served) = try_seq(vec![bare_err.into(), FINISHED.into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let r_cut = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n";
        let (res, _, served) = try_seq(vec![r_cut.into(); 5], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().finish_reason.as_str(), served), (TRUNCATED, 1 + CUT_RETRIES as usize));

        let call_429 = format!("data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c1\",\"function\":{{\"name\":\"read_file\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n{}", gateway_error_chunk(json!(429), "busy"));
        let (res, _, served) = try_seq(vec![call_429; 5], IDLE_TIMEOUT).await;
        assert!(res.is_err() && served == 1 + CUT_RETRIES as usize);

        let ant_cut = format!(
            "data: {}\n\ndata: {}\n\ndata: {}\n\n",
            json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":10}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"p"}})
        );
        let (url, served) = spawn_sse_sequence(vec![ant_cut; 5]);
        let mut ant = ChatClient::new(url, None, "m".into(), None, 64);
        ant.wire_api = crate::providers::WireApi::Anthropic;
        let out = ant.stream_chat(&[ChatMessage::user("go")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap();
        assert_eq!((out.finish_reason.as_str(), *served.lock().unwrap()), (TRUNCATED, 1 + CUT_RETRIES as usize));

        let after_text = "CHUNKED:data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"old\",\"content\":\"half\"},\"finish_reason\":null}]}\n\n";
        let (res, _, served) = try_seq(vec![after_text.into(), FINISHED.into()], IDLE_TIMEOUT).await;
        let done = res.unwrap();
        assert_eq!((done.content.as_str(), done.reasoning_content.as_deref(), served), ("all of it", None, 2));
    }

    #[tokio::test]
    async fn idle_timeout_keepalive_and_http_connection_reuse() {
        let (res, _, served) = tokio::time::timeout(std::time::Duration::from_secs(10), try_seq(vec!["SILENT".into(), FINISHED.into()], SILENT_FOR)).await.unwrap();
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let (res, _, served) = tokio::time::timeout(std::time::Duration::from_secs(10), try_seq(vec![format!("KEEPALIVE:{FINISHED}")], SILENT_FOR)).await.unwrap();
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 1));

        let stall_done = "STALL:data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n";
        let (res, _, served) = tokio::time::timeout(std::time::Duration::from_secs(2), try_seq(vec![stall_done.into()], std::time::Duration::from_secs(30))).await.unwrap();
        assert_eq!((res.unwrap().content.as_str(), served), ("done", 1));

        use crate::providers::WireApi;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        for (wire, reply) in [
            (WireApi::ChatCompletions, "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"),
            (WireApi::Responses, "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n"),
            (WireApi::Anthropic, concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":1}}}\n\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n")),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client = ChatClient::new(format!("http://{}", listener.local_addr().unwrap()), Some("k".into()), "m".into(), None, 64);
            client.wire_api = wire;
            let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let c = accepted.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let (sock, _) = listener.accept().await.unwrap();
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut sock = tokio::io::BufReader::new(sock);
                        loop {
                            let (mut line, mut len) = (String::new(), 0);
                            while sock.read_line(&mut line).await.unwrap_or(0) > 0 && line != "\r\n" {
                                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") { len = n.trim().parse().unwrap(); }
                                line.clear();
                            }
                            if line.is_empty() { return; }
                            sock.read_exact(&mut vec![0; len]).await.unwrap();
                            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{reply}\r\n", reply.len()).as_bytes()).await;
                            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                            let _ = sock.write_all(b"0\r\n\r\n").await;
                        }
                    });
                }
            });
            for _ in 0..3 {
                assert_eq!(client.stream_chat(&[ChatMessage::user("go")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {}).await.unwrap().content, "ok");
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            }
            srv.abort();
            assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1, "{wire:?}");
        }
    }

    #[tokio::test]
    async fn reasoning_replay_origin_details_merge_and_extra_content() {
        let mut legacy = ChatClient::new("https://example.invalid/v1".into(), Some("fixture-key".into()), "fixture-model".into(), None, 64);
        legacy.headers = vec![("X-Route".into(), "fixture".into())];
        assert_eq!(legacy.origin(), "c50bd9d1e91d9ebb");

        let detail = |p: &str| format!("data: {{\"choices\":[{{\"delta\":{{\"reasoning_details\":{p}}},\"finish_reason\":null}}]}}\n\n");
        let sse = [
            detail(r#"[{"type":"reasoning.summary","summary":"plan ","index":0},{"type":"reasoning.text","text":"think ","signature":null,"id":"t1","index":1}]"#),
            detail(r#"[{"type":"reasoning.summary","summary":"done","index":0},{"type":"reasoning.text","text":"more","signature":"sig1","index":1},{"type":"reasoning.encrypted","data":"A","id":"e1","index":2},{"type":"reasoning.encrypted","data":"B","id":"e2","index":2}]"#),
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\",\"reasoning_details\":{\"odd\":true}},\"finish_reason\":\"stop\"}]}\n\n".into(),
        ].concat();
        let res = stream_once(&sse).await;
        let details: Value = serde_json::from_str(res.reasoning_details.as_deref().unwrap().get()).unwrap();
        assert_eq!(details.as_array().unwrap().len(), 4);
        assert_eq!((details[0]["summary"].as_str(), details[1]["text"].as_str(), details[1]["signature"].as_str()), (Some("plan done"), Some("think more"), Some("sig1")));

        let (mut big, mut open) = (Vec::new(), OpenDetails::new());
        for i in 0..5_000u64 { merge_reasoning_detail(&mut big, &mut open, json!({"type":"reasoning.text","text":"a","index":i})); }
        merge_reasoning_detail(&mut big, &mut open, json!({"type":"reasoning.text","text":"b","index":0}));
        assert_eq!((big.len(), big[0]["text"].as_str()), (5_000, Some("ab")));

        let empty_r = stream_once("data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":null}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n").await;
        assert_eq!((empty_r.reasoning_content.as_deref(), empty_r.reasoning), (Some(""), None));

        let mut c = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        let origin = c.origin();
        let mut reply = ChatMessage::assistant(Some("ok\n\n ".into()), Some(vec![bash_call()]));
        reply.reasoning_content = Some("think".into());
        reply.reasoning_details = Some(RawValue::from_string(r#"[{"type":"reasoning.text","text":"think","signature":"s"}]"#.into()).unwrap());
        reply.reasoning_origin = Some(origin.clone());
        reply.tool_calls.as_mut().unwrap()[0].extra_content = Some(RawValue::from_string(r#"{"google":{"sig":"x"}}"#.into()).unwrap());
        let plain_wire = wire(std::slice::from_ref(&reply), &origin);
        assert!(plain_wire.contains(r#""content":"ok""#) && plain_wire.contains("extra_content") && !plain_wire.contains("reasoning_origin"));
        assert!(!wire(std::slice::from_ref(&reply), "other").contains("extra_content") && !wire(std::slice::from_ref(&reply), "other").contains("reasoning_content"));

        let (p_orig, _) = c.message_estimator(&origin);
        c.prefer_reasoning_details = true;
        let (d_orig, _) = c.message_estimator(&origin);
        assert_ne!(p_orig, d_orig);
        assert!(!req_body(&c, std::slice::from_ref(&reply)).contains(r#""reasoning_content":"think""#));

        let mut lone = ChatMessage::assistant(None, None);
        lone.reasoning_content = Some("orphan".into());
        let ms = [ChatMessage::system("p"), ChatMessage::user("go"), lone, ChatMessage::user("[cut]")];
        for w in [crate::providers::WireApi::ChatCompletions, crate::providers::WireApi::Responses, crate::providers::WireApi::Anthropic] {
            let cl = ChatClient { wire_api: w, ..ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64) };
            let b = match w {
                crate::providers::WireApi::ChatCompletions => serialize_chat_request_body(&cl, &ms, 64, "[]"),
                crate::providers::WireApi::Responses => responses::serialize(&cl, &ms, 64, "[]"),
                crate::providers::WireApi::Anthropic => anthropic::serialize(&cl, &ms, 64, "[]"),
            }.unwrap();
            assert!(!String::from_utf8(b).unwrap().contains("orphan"));
        }
    }

    #[test]
    fn images_cache_marks_routes_headers_ergo_and_usage_estimator() {
        let mut shown = ChatMessage::tool("c1", "a.png: image/png");
        shown.images = Some(vec![crate::types::Image { mime: "image/png".into(), data: "AAAA".into(), width: 750, height: 1, label: None }]);
        let msgs = vec![ChatMessage::user("look"), ChatMessage::assistant(None, Some(vec![bash_call()])), shown.clone(), ChatMessage::tool("c2", "plain")];
        let mut bare = msgs.clone();
        bare[2].images = None;
        let mut c = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        assert_eq!(c.message_estimator("o").1(&shown), ChatMessage::tool("c1", "a.png: image/png").estimated_tokens());
        c.images = true;
        assert_eq!(c.message_estimator("o").1(&shown), ChatMessage::tool("c1", "a.png: image/png").estimated_tokens() + 1);
        let chat: Value = serde_json::from_slice(&serialize_chat_request_body(&c, &msgs, 64, "[]").unwrap()).unwrap();
        assert_eq!(chat["messages"][4]["content"][2]["image_url"]["url"], "data:image/png;base64,AAAA");
        c.wire_api = crate::providers::WireApi::Responses;
        let resp: Value = serde_json::from_slice(&responses::serialize(&c, &msgs, 64, "[]").unwrap()).unwrap();
        assert!(resp.to_string().contains("input_image"));
        c.wire_api = crate::providers::WireApi::Anthropic;
        let ant: Value = serde_json::from_slice(&anthropic::serialize(&c, &msgs, 64, "[]").unwrap()).unwrap();
        assert!(ant.to_string().contains(r#""media_type":"image/png""#));
        c.images = false;
        assert_eq!(anthropic::serialize(&c, &msgs, 64, "[]").unwrap(), anthropic::serialize(&c, &bare, 64, "[]").unwrap());

        assert_eq!(crate::providers::CACHE_MARKS, [("openrouter.ai", "anthropic/"), ("openrouter.ai", "google/gemini-")]);
        assert!(ChatClient::new("https://openrouter.ai/api/v1".into(), None, "anthropic/claude-sonnet-5.5".into(), None, 64).cache_marks());
        assert!(!ChatClient::new("https://openrouter.ai/api/v1".into(), None, "openai/gpt-5.6".into(), None, 64).cache_marks());
        let marked = serde_json::to_value(WireMessages(&[ChatMessage::system("p"), ChatMessage::user("hi")], "o", true, false, false, false)).unwrap();
        assert_eq!(marked.to_string().matches("cache_control").count(), 2);

        assert_eq!(crate::providers::CACHE_ROUTES, [("api.x.ai", "grok-", "x-grok-conv-id"), ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key")]);
        assert_eq!(ChatClient::new("http://127.0.0.1/v1".into(), None, "grok-4.7".into(), None, 64).for_conversation("r").cache_route().map(|(h, _)| h), Some("x-grok-conv-id"));
        assert_eq!(ChatClient::new("http://127.0.0.1/v1".into(), None, "deepseek-ai/DeepSeek-V4.1-Flash".into(), None, 64).for_conversation("r").cache_route().map(|(h, _)| h), Some("modal-routing-affinity-key"));
        assert_eq!(ChatClient::new("https://api.us-west-2.modal.direct/v1".into(), None, "deepseek/deepseek-v4.1-flash".into(), None, 64).for_conversation("r").cache_route().map(|(h, _)| h), Some("modal-routing-affinity-key"));
        assert_eq!(ChatClient::new("https://api.deepseek.com/v1".into(), None, "deepseek-reasoner".into(), None, 64).for_conversation("r").cache_route().map(|(h, _)| h), Some("modal-routing-affinity-key"));
        assert_eq!(ChatClient::new("https://openrouter.ai/api/v1".into(), None, "deepseek/deepseek-r1".into(), None, 64).for_conversation("r").cache_route(), None);
        assert_eq!(ChatClient::new("http://127.0.0.1/v1".into(), None, "nvidia/GLM-5.3-Flash-NVFP4".into(), None, 64).for_conversation("r").cache_route(), None);

        let mut ah = ChatClient::new("https://api.anthropic.com/v1".into(), Some("sk".into()), "claude".into(), None, 64);
        ah.wire_api = crate::providers::WireApi::Anthropic;
        ah.headers = vec![("Anthropic-Beta".into(), "b1, b2".into()), ("anthropic-beta".into(), "b1".into()), ("Content-Type".into(), "application/json; charset=utf-8".into())];
        let hdrs = ah.request_headers(Some("sk"), Some(crate::providers::EFFORT_BETA));
        assert_eq!(hdrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta")).count(), 1);
        assert_eq!(hdrs.iter().filter(|(k, _)| k.eq_ignore_ascii_case("content-type")).count(), 1);

        // L4.1: OpenRouter emits native `reasoning` object (`{"effort": ...}` or `{"enabled": false}` for `none`);
        // non-OpenRouter Chat Completions hosts preserve `reasoning_effort`.
        let mut ergo = ChatClient::new("https://openrouter.ai/api/v1".into(), None, "amazon/ergo-1.0".into(), None, 64);
        ergo.reasoning_effort = Some(ReasoningEffort::None);
        let ergo_none: Value = serde_json::from_slice(&serialize_chat_request_body(&ergo, &[ChatMessage::user("hi")], 64, "[]").unwrap()).unwrap();
        assert!(ergo_none.get("reasoning_effort").is_none() && ergo_none.get("reasoning").is_none());
        ergo.reasoning_effort = Some(ReasoningEffort::High);
        let ergo_hi: Value = serde_json::from_slice(&serialize_chat_request_body(&ergo, &[ChatMessage::user("hi")], 64, "[]").unwrap()).unwrap();
        assert_eq!(ergo_hi["reasoning"], json!({"effort": "high"}));
        assert!(ergo_hi.get("reasoning_effort").is_none());

        let mut or_std = ChatClient::new("https://api.openrouter.ai/api/v1".into(), None, "anthropic/claude-sonnet-5.5".into(), None, 64);
        or_std.reasoning_effort = Some(ReasoningEffort::None);
        let or_none: Value = serde_json::from_slice(&serialize_chat_request_body(&or_std, &[ChatMessage::user("hi")], 64, "[]").unwrap()).unwrap();
        assert_eq!(or_none["reasoning"], json!({"enabled": false}));
        assert!(or_none.get("reasoning_effort").is_none());

        let mut direct = ChatClient::new("https://api.example.com/v1".into(), None, "deepseek-reasoner".into(), None, 64);
        direct.reasoning_effort = Some(ReasoningEffort::High);
        let direct_hi: Value = serde_json::from_slice(&serialize_chat_request_body(&direct, &[ChatMessage::user("hi")], 64, "[]").unwrap()).unwrap();
        assert_eq!(direct_hi["reasoning_effort"], "high");
        assert!(direct_hi.get("reasoning").is_none());

        // origin_arc caches across repeated calls and invalidates on field mutation.
        let o1 = direct.origin_arc();
        let o2 = direct.origin_arc();
        assert!(Arc::ptr_eq(&o1, &o2));
        direct.model = "other-model".into();
        let o3 = direct.origin_arc();
        assert_ne!(o1.as_ref(), o3.as_ref());

        // L2.1 prep helper: complete JSON object arguments produce a ready ToolCall; partial/empty reject.
        assert!(try_ready_tool_call("c1", "read_file", r#"{"path":"a.rs"}"#).is_some());
        assert!(try_ready_tool_call("c1", "read_file", r#"{"path":"a.rs""#).is_none());
        assert!(try_ready_tool_call("", "read_file", "{}").is_none());
        assert!(try_ready_tool_call("c1", "read_file", "").is_none());

        // O(N) SseEvents scanning across many chunks of a single large line.
        let big_payload = format!("data: {{\"blob\":\"{}\"}}\n\n", "a".repeat(200_000));
        let mut evs = SseEvents::default();
        let mut got = None;
        for chunk in big_payload.as_bytes().chunks(1_024) {
            if evs.cursor == evs.buffer.len() { evs.buffer.clear(); evs.scanned = 0; }
            else if evs.cursor > 0 { evs.buffer.drain(..evs.cursor); evs.scanned = evs.scanned.saturating_sub(evs.cursor); }
            evs.cursor = 0;
            evs.buffer.extend_from_slice(chunk);
            if let Some(e) = evs.next_event() { got = Some(e.to_vec()); }
        }
        assert_eq!(got.unwrap().len(), 200_011);

        let reg = crate::registry::Registry::builtin_only();
        let body = String::from_utf8(serialize_chat_request_body(&ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64), &[ChatMessage::user("hi")], 64, reg.tool_schemas_wire()).unwrap()).unwrap();
        assert!(body.contains(reg.tool_schemas_wire()));
        let orig = ChatMessage::tool("c", "out");
        let arch = ChatMessage { archived_tool_output: Some("ref".into()), ..orig.clone() };
        let cc = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        assert_eq!(serialize_chat_request_body(&cc, &[orig], 64, "[]").unwrap(), serialize_chat_request_body(&cc, &[arch], 64, "[]").unwrap());

        for (u, want) in [
            (json!({"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":80}}), (100, 7, 7, Some(80))),
            (json!({"input_tokens":10.0,"output_tokens":7.0,"cache_creation_input_tokens":3,"cache_read_input_tokens":4.0}), (17, 7, 7, Some(4))),
            (json!({"prompt_tokens":2243,"completion_tokens":55,"total_tokens":2333,"completion_tokens_details":{"reasoning_tokens":35}}), (2243, 55, 90, None)),
            (json!({"prompt_tokens":2243,"completion_tokens":90,"total_tokens":2333,"completion_tokens_details":{"reasoning_tokens":35}}), (2243, 90, 90, None)),
        ] {
            let p = parse_usage(&u).unwrap();
            assert_eq!((p.prompt_tokens, p.completion_tokens, p.output_tokens, p.cached_tokens), want);
        }

        let mut rc = ChatClient::new("https://api.openai.com/v1".into(), None, "f".into(), None, 64);
        rc.wire_api = crate::providers::WireApi::Responses;
        let ro = rc.origin();
        let plain = ChatMessage::assistant(Some("a".repeat(2000)), Some(vec![bash_call()]));
        let mut full = plain.clone();
        full.reasoning_details = Some(RawValue::from_string(json!([{"type":"reasoning","id":"r1","encrypted_content":"c".repeat(400)},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"a".repeat(2000)}]}]).to_string()).unwrap());
        full.reasoning_content = Some("d".repeat(2000));
        full.reasoning_origin = Some(ro.clone());
        let est = rc.message_estimator(&ro).1(&full);
        assert!(est > plain.estimated_tokens() && est < plain.estimated_tokens() + 250);
        full.reasoning_origin = Some("foreign".into());
        assert_eq!(rc.message_estimator(&ro).1(&full), plain.estimated_tokens());
    }

    #[tokio::test]
    async fn silent_cut_floor_stale_usage_grace_and_prefix_cache_parity() {
        // #4: repeats_a_stop uses 4096.min(limit / 2) so raised 131k/393k limits still catch silent cuts.
        let mut r = CompletionResult { finish_reason: "stop".into(), usage: Some(Usage { completion_tokens: 8192, ..Default::default() }), ..Default::default() };
        assert!(r.repeats_a_stop(&mut vec![8192], 131_072));
        r.usage = Some(Usage { completion_tokens: 4095, ..Default::default() });
        assert!(!r.repeats_a_stop(&mut vec![4095], 131_072));
        r.usage = Some(Usage { completion_tokens: 2048, ..Default::default() });
        assert!(r.repeats_a_stop(&mut vec![2048], 4096));

        // #20: earlier chunk usage does not shrink finish_reason grace to 500ms; trailing usage at 700ms is captured.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut req).await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let send = |s: &str| format!("{:x}\r\n{s}\r\n", s.len());
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, head.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, send("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n").as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, send("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n").as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, send("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":99}}\n\n").as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        let client = ChatClient::new(format!("http://{addr}"), None, "m".into(), None, 64);
        let t0 = std::time::Instant::now();
        let res = client.stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(CancelToken::default()), |_| {}).await.unwrap();
        assert_eq!((res.content.as_str(), res.usage.unwrap().completion_tokens), ("ok", 99));
        assert!(t0.elapsed() < Duration::from_secs(2), "should finish promptly once trailing usage arrives");
        srv.abort();

        // Prefix cache parity for Chat and Responses across incremental appends and mutation.
        let warm = ChatClient::new("https://openrouter.ai/api/v1".into(), None, "anthropic/claude-sonnet-5.5".into(), None, 64);
        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("u1"), ChatMessage::assistant(Some("a1".into()), Some(vec![bash_call()])), ChatMessage::tool("call_1", "ok")];
        let b1 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        msgs.push(ChatMessage::user("u2"));
        let b2 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        let cold = ChatClient::new("https://openrouter.ai/api/v1".into(), None, "anthropic/claude-sonnet-5.5".into(), None, 64);
        assert_eq!(serde_json::from_slice::<Value>(&b2).unwrap(), serde_json::from_slice::<Value>(&serialize_chat_request_body(&cold, &msgs, 64, "[]").unwrap()).unwrap());
        msgs[1].content = Some("edited".into());
        let b3 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        assert_ne!(b1, b3);
        let cold2 = ChatClient::new("https://openrouter.ai/api/v1".into(), None, "anthropic/claude-sonnet-5.5".into(), None, 64);
        assert_eq!(serde_json::from_slice::<Value>(&b3).unwrap(), serde_json::from_slice::<Value>(&serialize_chat_request_body(&cold2, &msgs, 64, "[]").unwrap()).unwrap());
    }
}
