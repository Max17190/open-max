pub(crate) mod anthropic;
pub(crate) mod responses;
use crate::config::ReasoningEffort;
use crate::providers::{self, WireApi};
use crate::state::CancelToken;
use crate::types::{ChatMessage, Image, ToolCall, ToolCallFunction};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{atomic::Ordering, Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Copy, Serialize)]
pub(super) struct TypeTag {
    #[serde(rename = "type")]
    pub kind: &'static str,
}
pub(super) const EPHEMERAL: TypeTag = TypeTag { kind: "ephemeral" };
#[derive(Clone, Copy, Serialize)]
pub(super) struct EffortObj {
    pub effort: ReasoningEffort,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum TextOrParts<'a> {
    Text(Cow<'a, str>),
    Parts(Value),
}
pub(super) fn tool_content_parts<'a>(text: Cow<'a, str>, tt: &str, imgs: Option<&[Image]>, mk: impl Fn(&Image) -> Value) -> TextOrParts<'a> {
    let Some(imgs) = imgs else {
        return TextOrParts::Text(text);
    };
    let head = std::iter::once(json!({"type": tt, "text": text}));
    TextOrParts::Parts(Value::Array(
        head.chain(imgs.iter().enumerate().flat_map(|(i, img)| {
            let lbl = (imgs.len() >= 2)
                .then(|| img.label.as_deref().filter(|l| !l.is_empty()))
                .flatten()
                .map(|l| json!({"type": tt, "text": format!("Image {}: {l}", i + 1)}));
            lbl.into_iter().chain(std::iter::once(mk(img)))
        }))
        .collect(),
    ))
}

#[derive(Default)]
pub(super) struct WirePrefix {
    pub key: (String, u8),
    pub changes: Vec<(usize, ReasoningEffort)>,
    pub fps: Vec<u64>,
    pub head: Vec<u8>,
    pub bytes: Vec<u8>,
}
impl WirePrefix {
    #[cfg(test)]
    pub(super) fn prepare(
        &mut self,
        o: &str,
        f: u8,
        m: &[ChatMessage],
        c: &[(usize, ReasoningEffort)],
    ) -> usize {
        self.prepare_with_clean_prefix(o, f, m, c, 0)
    }
    pub(super) fn trusted_len(&self, o: &str, f: u8, len: usize, ch: &[(usize, ReasoningEffort)], clean: usize) -> Option<usize> {
        let n = self.fps.len();
        (self.key == (o.to_owned(), f)
            && len >= n
            && ch.iter().take_while(|(a, _)| *a < n).eq(&self.changes))
        .then(|| clean.min(n))
    }
    pub(super) fn prepare_with_clean_prefix(&mut self, o: &str, f: u8, m: &[ChatMessage], ch: &[(usize, ReasoningEffort)], clean: usize) -> usize {
        if let Some(t) = self.trusted_len(o, f, m.len(), ch, clean) {
            if prefix_hit(&self.fps[t..], &m[t..self.fps.len()]) {
                return self.fps.len();
            }
        }
        *self = Self { key: (o.to_owned(), f), ..Default::default() };
        0
    }
    pub(super) fn commit(&mut self, tail: &[ChatMessage], changes: Vec<(usize, ReasoningEffort)>) {
        self.fps.extend(tail.iter().map(ChatMessage::wire_fp));
        self.changes = changes;
    }
}
pub(super) fn push_json_elem(dst: &mut Vec<u8>, s: &[u8]) {
    if !s.is_empty() {
        if !dst.is_empty() {
            dst.push(b',');
        }
        dst.extend_from_slice(s);
    }
}
pub(super) fn splice_body(h: &impl Serialize, pre: &[&[u8]], raw: &[&[u8]], com: &[&[u8]], ts: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut out = serde_json::to_vec(h).map_err(|e| format!("failed to serialize request: {e}"))?;
    let len = |xs: &[&[u8]], p| xs.iter().map(|s| s.len() + p).sum::<usize>();
    out.reserve(len(pre, 0) + len(raw, 0) + len(com, 1) + ts.map_or(0, |t| 9 + t.len()) + 2);
    out.pop();
    pre.iter().chain(raw).for_each(|s| out.extend_from_slice(s));
    let at = out.len() - len(raw, 0);
    for s in com.iter().filter(|s| !s.is_empty()) {
        if out.len() > at {
            out.push(b',');
        }
        out.extend_from_slice(s);
    }
    out.push(b']');
    if let Some(t) = ts {
        out.extend_from_slice(b",\"tools\":");
        out.extend_from_slice(t);
    }
    out.push(b'}');
    Ok(out)
}
pub(super) fn prefix_hit(fps: &[u64], msgs: &[ChatMessage]) -> bool {
    msgs.len() >= fps.len() && fps.iter().zip(msgs).all(|(&fp, m)| fp == m.wire_fp())
}
struct WireMessages<'a>(&'a [ChatMessage], &'a str, bool, bool, bool, bool);
#[derive(Deserialize)]
struct ReasoningTextBlock<'a> {
    #[serde(default, borrow, rename = "type")]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    text: Cow<'a, str>,
}
pub(crate) fn details_repeat_plaintext(raw: &RawValue, mut rem: &str, allow_other: bool) -> bool {
    let raw = raw.get();
    if rem.is_empty() || raw.len() > MAX_RESPONSE_BYTES {
        return false;
    }
    let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw) else {
        return false;
    };
    for block in blocks {
        let s = block.get().trim_start();
        let Some(b) = s
            .starts_with('{')
            .then(|| serde_json::from_str::<ReasoningTextBlock<'_>>(s).ok())
            .flatten()
        else {
            return false;
        };
        match b.kind.as_ref() {
            "reasoning.text" if allow_other || !b.text.is_empty() => {}
            _ if allow_other => continue,
            _ => return false,
        }
        let Some(tail) = rem.strip_prefix(b.text.as_ref()) else {
            return false;
        };
        rem = tail;
    }
    rem.is_empty()
}
fn chat_replay(m: &ChatMessage, origin: &str, prefer_details: bool) -> (bool, bool) {
    if m.reasoning_origin.as_deref() != Some(origin) {
        return (false, false);
    }
    if prefer_details && m.reasoning_details.is_some() {
        return (true, false);
    }
    let mut pt = [m.reasoning_content.as_deref(), m.reasoning.as_deref()]
        .into_iter()
        .flatten();
    let repeated = pt.next().is_some_and(|t| {
        pt.all(|o| o == t)
            && m.reasoning_details.as_deref().is_some_and(|r| {
                m.cached_details_repeat_plaintext(r, t, true, details_repeat_plaintext)
            })
    });
    (true, !repeated)
}
pub(crate) fn blank_on_wire(m: &ChatMessage, replay: bool) -> bool {
    m.role == "assistant"
        && m.content.as_deref().is_none_or(|c| c.trim().is_empty())
        && m.tool_calls.as_deref().is_none_or(<[_]>::is_empty)
        && !(replay && crate::compaction::has_reasoning(m))
}
fn run_images_item(run: &[&ChatMessage], mark_last: bool) -> Option<WireItem<'static>> {
    let (mut content, mut idx) = (Vec::new(), 0usize);
    for m in run {
        let s = m
            .content
            .as_deref()
            .and_then(|s| s.lines().next())
            .unwrap_or("")
            .trim();
        let s = s.strip_suffix(", shown to you as an image").unwrap_or(s);
        let lbl = s[..s.char_indices().nth(120).map_or(s.len(), |(i, _)| i)].trim();
        let fb = if lbl.is_empty() {
            m.tool_call_id.as_deref().unwrap_or("tool result")
        } else {
            lbl
        };
        for img in m.images.iter().flatten() {
            if content.is_empty() {
                content.push(
                    json!({"type": "text", "text": "The images the tool results above returned."}),
                );
            }
            idx += 1;
            let l = img.label.as_deref().filter(|l| !l.is_empty()).unwrap_or(fb);
            content.push(json!({"type": "text", "text": format!("Image {idx}: {l}")}));
            content.push(json!({"type": "image_url", "image_url": {"url": img.data_url()}}));
        }
    }
    if mark_last {
        if let Some(last) = content.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    (!content.is_empty()).then(|| WireItem::Images(json!({"role": "user", "content": content})))
}
impl Serialize for WireMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Self(messages, origin, marks, prefer, use_img, has_tail) = *self;
        let sent: Vec<_> = messages
            .iter()
            .filter(|m| !blank_on_wire(m, m.reasoning_origin.as_deref() == Some(origin)))
            .collect();
        let (last, mut run) = (sent.len().saturating_sub(1), 0);
        serializer.collect_seq(sent.iter().enumerate().flat_map(|(at, m)| {
            let (replay, plain) = chat_replay(m, origin, prefer);
            if m.role != "tool" {
                run = at + 1;
            }
            let is_last = !has_tail && at == last;
            let ends_run =
                use_img && m.role == "tool" && sent.get(at + 1).is_none_or(|n| n.role != "tool");
            let imgs = ends_run
                .then(|| run_images_item(&sent[run..=at], marks && is_last))
                .flatten();
            let mark = marks && ((is_last && imgs.is_none()) || m.role == "system");
            let text_mark = mark && matches!(m.role.as_str(), "system" | "user");
            let no_tc =
                m.role != "assistant" || m.tool_calls.as_deref().is_none_or(<[_]>::is_empty);
            let text = match m.content.as_deref() {
                Some(t) if no_tc => Some(t),
                Some(t) => Some(t.trim_end()).filter(|t| !t.is_empty()),
                None if m.role == "assistant" && no_tc => Some(""),
                None => None,
            };
            let msg = WireMessage {
                role: &m.role,
                content: text.map(|t| WireContent(t, text_mark)),
                tool_calls: m
                    .tool_calls
                    .as_deref()
                    .filter(|cs| !cs.is_empty())
                    .map(|cs| {
                        cs.iter()
                            .map(|c| WireToolCall {
                                id: &c.id,
                                kind: &c.kind,
                                function: &c.function,
                                extra_content: c.extra_content.as_deref().filter(|_| replay),
                            })
                            .collect()
                    }),
                tool_call_id: m.tool_call_id.as_deref(),
                reasoning_content: m.reasoning_content.as_deref().filter(|_| plain),
                reasoning: m.reasoning.as_deref().filter(|_| plain),
                reasoning_details: m.reasoning_details.as_deref().filter(|_| replay),
                cache_control: (mark && !text_mark).then_some(EPHEMERAL),
            };
            std::iter::once(WireItem::Message(msg)).chain(imgs)
        }))
    }
}
#[derive(Serialize)]
#[serde(untagged)]
enum WireItem<'a> {
    Message(WireMessage<'a>),
    Images(Value),
}
// Field order matches `ChatMessage` for prefix-cache byte stability.
#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<WireContent<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<WireToolCall<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<TypeTag>,
}
#[derive(Serialize)]
pub(super) struct MarkedText<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<TypeTag>,
    pub text: &'a str,
    #[serde(rename = "type")]
    pub kind: &'static str,
}
struct WireContent<'a>(&'a str, bool);
impl Serialize for WireContent<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.1 && !self.0.is_empty() {
            s.collect_seq([MarkedText {
                cache_control: Some(EPHEMERAL),
                text: self.0,
                kind: "text",
            }])
        } else {
            s.serialize_str(self.0)
        }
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
    url.as_bytes()
        .windows(13)
        .any(|w| w.eq_ignore_ascii_case(b"openrouter.ai"))
        && providers::url_host(url).is_some_and(|h| {
            let h = h.to_ascii_lowercase();
            h == "openrouter.ai" || h.ends_with(".openrouter.ai")
        })
}
#[derive(Serialize)]
struct OpenRouterReasoning {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<ReasoningEffort>,
}
#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}
#[derive(Serialize)]
struct ChatRequestHead<'a> {
    model: &'a str,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<OpenRouterReasoning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallel_tool_calls: Option<bool>,
}
fn validate_chat_tools(tools_wire: &str) -> Result<Option<Arc<Box<RawValue>>>, String> {
    if tools_wire.is_empty() || tools_wire == "[]" {
        return Ok(None);
    }
    static CACHE: ToolCache<Box<RawValue>> = OnceLock::new();
    cached_tools(&CACHE, tools_wire, |r| {
        serde_json::from_str::<Box<RawValue>>(r)
            .map_err(|e| format!("invalid tools wire JSON: {e}"))
    })
    .map(Some)
}
#[cfg(test)]
fn serialize_chat_request_body(
    c: &ChatClient,
    m: &[ChatMessage],
    l: usize,
    t: &str,
) -> Result<Vec<u8>, String> {
    ser_chat(c, m, l, t, 0)
}
fn ser_chat(c: &ChatClient, msgs: &[ChatMessage], limit: usize, tools_wire: &str, clean: usize) -> Result<Vec<u8>, String> {
    let tools = validate_chat_tools(tools_wire)?;
    let (has_tools, err) = (tools.is_some(), |e| format!("failed to serialize chat request: {e}"));
    let (origin, comp, img) = (c.origin_arc(), c.use_max_completion_tokens, c.images);
    let (m, p) = (c.cache_marks(), c.prefers_reasoning_details());
    let flags = u8::from(img) | 2 | (u8::from(m) << 2) | (u8::from(p) << 3);
    let blank = |x: &ChatMessage| blank_on_wire(x, x.reasoning_origin.as_deref() == Some(origin.as_ref()));
    let mut freeze = msgs.iter().rposition(|x| !blank(x)).unwrap_or(0);
    while freeze > 0 && (msgs[freeze - 1].role == "tool" || blank(&msgs[freeze - 1])) {
        freeze -= 1;
    }
    let mut cache = crate::lock(&c.chat_prefix);
    let start = cache.prepare_with_clean_prefix(&origin, flags, &msgs[..freeze], &[], clean);
    let wm = |s, has_tail| serde_json::to_vec(&WireMessages(s, &origin, m, p, img, has_tail)).map_err(err);
    if freeze > start {
        let part = wm(&msgs[start..freeze], true)?;
        push_json_elem(&mut cache.bytes, &part[1..part.len() - 1]);
        cache.commit(&msgs[start..freeze], Vec::new());
    }
    let tail = wm(&msgs[freeze..], false)?;
    let (reasoning, reasoning_effort) = match c.wire_reasoning_effort() {
        Some(e) if is_openrouter_host(&c.base_url) => (
            Some(OpenRouterReasoning {
                enabled: (e == ReasoningEffort::None).then_some(false),
                effort: (e != ReasoningEffort::None).then_some(e),
            }),
            None,
        ),
        e => (None, e),
    };
    let head = ChatRequestHead {
        model: &c.model,
        stream: true,
        max_tokens: (!comp).then_some(limit),
        max_completion_tokens: comp.then_some(limit),
        temperature: c.temperature,
        reasoning,
        reasoning_effort,
        stream_options: (c.send_stream_options && !c.drop_stream_options.load(Ordering::Relaxed))
            .then_some(StreamOptions { include_usage: true }),
        tool_choice: has_tools.then_some("auto"),
        parallel_tool_calls: (has_tools && c.parallel_tool_calls.load(Ordering::Relaxed)).then_some(true),
    };
    let ts = tools.as_deref().map(|r| r.get().as_bytes());
    splice_body(&head, &[b",\"messages\":["], &[], &[&cache.bytes, &tail[1..tail.len() - 1]], ts)
}
pub enum StreamDelta {
    Content(String),
    Reasoning(String),
    Retry {
        attempt: u32,
        max_attempts: u32,
        reason: String,
    },
    Usage(Usage),
    ThoughtRepresentationRefused,
    ToolCallReady(ToolCall),
}
pub const TRUNCATED: &str = "truncated";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_TOOL_CALLS: usize = 128;
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const FINISHED_GRACE: Duration = Duration::from_secs(5);
const FINISHED_USAGE_GRACE: Duration = Duration::from_millis(500);
fn conn_closes(resp: &reqwest::Response) -> bool {
    header_str(resp, "connection")
        .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")))
}
fn drain(mut stream: impl futures_util::Stream + Send + Unpin + 'static) {
    for _ in 0..4 {
        match futures_util::FutureExt::now_or_never(stream.next()) {
            Some(None) => return,
            Some(Some(_)) => {}
            None => break,
        }
    }
    tokio::spawn(tokio::time::timeout(Duration::from_secs(1), async move {
        while stream.next().await.is_some() {}
    }));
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
            || self
                .usage
                .is_some_and(|u| u.completion_tokens == limit as u64)
            || self.tool_calls.last().is_some_and(|c| {
                !c.function.arguments.trim().is_empty()
                    && serde_json::from_str::<Value>(&c.function.arguments)
                        .is_err_and(|e| e.is_eof())
            })
    }
    pub(crate) fn repeats_a_stop(&self, stops: &mut Vec<u64>, limit: usize) -> bool {
        let floor = 4096u64.min((limit / 2) as u64);
        let Some(n) = self
            .usage
            .map(|u| u.reasoning_tokens.unwrap_or(u.completion_tokens))
            .filter(|&n| n >= floor && n < limit as u64)
        else {
            return false;
        };
        stops.push(n);
        stops[..stops.len() - 1].iter().any(|&c| c.abs_diff(n) <= 1)
    }
    pub(crate) fn empty_reply_error(&self) -> String {
        let out = self
            .usage
            .map(|u| format!(" after {} output tokens", u.completion_tokens))
            .unwrap_or_default();
        format!("the model's reply had no text and no tool call (finish_reason {}{out}), so the turn ended without an answer", self.finish_reason)
    }
    fn has_partial(&self) -> bool {
        !self.content.is_empty()
            || !self.tool_calls.is_empty()
            || self.reasoning_details.is_some()
            || [&self.reasoning_content, &self.reasoning]
                .into_iter()
                .flatten()
                .any(|s| !s.is_empty())
    }
    fn normalize_empty_tool_arguments(mut self, limit: usize) -> Self {
        // CE-9A: on a length-cut reply, never fabricate "{}" for empty tool-call arguments.
        if self.finish_reason == "length" {
            return self;
        }
        let n = self
            .tool_calls
            .len()
            .saturating_sub(usize::from(self.hit_output_cap(limit)));
        for c in self.tool_calls.iter_mut().take(n) {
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
type OriginKey = (WireApi, String, String, Option<String>, Option<String>, Vec<(String, String)>);
#[derive(Default)]
struct OriginSlot(Mutex<Option<(OriginKey, Arc<str>)>>);
impl Clone for OriginSlot {
    fn clone(&self) -> Self {
        Self(Mutex::new(crate::lock(&self.0).clone()))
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
    parallel_tool_calls: Arc<std::sync::atomic::AtomicBool>,
    drop_stream_options: Arc<std::sync::atomic::AtomicBool>,
    origin_cache: OriginSlot,
    anthropic_prefix: Arc<Mutex<anthropic::PrefixCache>>,
    responses_prefix: Arc<Mutex<WirePrefix>>,
    chat_prefix: Arc<Mutex<WirePrefix>>,
}
fn shared_http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        let b = reqwest::Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_idle_timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::custom(same_server_redirect));
        #[cfg(test)]
        let b = b.no_proxy();
        b.build().expect("failed to build http client")
    })
}
#[derive(Default)]
struct PartialToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    name_repeats: usize,
    arguments: String,
    extra_content: Option<Box<RawValue>>,
    ready_emitted: bool,
}
#[derive(Deserialize)]
struct StreamChunk<'a> {
    #[serde(default, borrow)]
    choices: Option<Vec<StreamChoice<'a>>>,
    usage: Option<Value>,
    error: Option<Value>,
}
fn parse_usage(usage: &Value) -> Option<Usage> {
    if !usage.is_object() {
        return None;
    }
    let n = |k: &str| {
        usage.pointer(k).and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            })
        })
    };
    let pick = |ks: &str| ks.split(' ').find_map(n);
    let prompt_tokens = n("/prompt_tokens").unwrap_or_else(|| {
        "/input_tokens /cache_creation_input_tokens /cache_read_input_tokens"
            .split(' ')
            .filter_map(n)
            .fold(0, u64::saturating_add)
    });
    let completion_tokens = pick("/completion_tokens /output_tokens").unwrap_or(0);
    let reasoning_tokens = pick("/completion_tokens_details/reasoning_tokens /output_tokens_details/reasoning_tokens /reasoning_tokens");
    let beside = reasoning_tokens.filter(|r| {
        n("/total_tokens")
            == Some(
                prompt_tokens
                    .saturating_add(completion_tokens)
                    .saturating_add(*r),
            )
    });
    Some(Usage {
        prompt_tokens, completion_tokens, output_tokens: completion_tokens.saturating_add(beside.unwrap_or(0)), reasoning_tokens,
        cached_tokens: pick("/prompt_tokens_details/cached_tokens /prompt_cache_hit_tokens /input_tokens_details/cached_tokens /cache_read_input_tokens"),
        cache_write_tokens: pick("/cache_creation_input_tokens /prompt_tokens_details/cache_write_tokens /input_tokens_details/cache_write_tokens"),
    })
}
#[derive(Deserialize)]
struct StreamChoice<'a> {
    finish_reason: Option<String>,
    #[serde(default, borrow)]
    delta: Option<StreamDeltaJson<'a>>,
    message: Option<serde::de::IgnoredAny>,
    error: Option<Value>,
}
#[derive(Deserialize, Default)]
struct StreamDeltaJson<'a> {
    #[serde(default, borrow)]
    content: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    reasoning: Option<Cow<'a, str>>,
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
            parallel_tool_calls: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            drop_stream_options: Arc::new(std::sync::atomic::AtomicBool::new(false)),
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
            idle_timeout: ep
                .idle_timeout_secs
                .map_or(IDLE_TIMEOUT, |s| Duration::from_secs(s.max(1))),
            key_hint: ep.key_hint.clone(),
            headers: ep.headers.clone(),
            use_max_completion_tokens: ep.compat.use_max_completion_tokens,
            send_stream_options: ep.compat.send_stream_options,
            prefer_reasoning_details: ep.compat.prefer_reasoning_details,
            images: ep.image_input,
            reply_bounds: (ep.reply_ceiling, ep.context_tokens),
            ..Self::new(
                ep.base_url.clone(),
                ep.api_key.clone(),
                ep.model.clone(),
                ep.temperature,
                ep.reply_reserve,
            )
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
    pub(crate) fn message_estimator<'a>(
        &self,
        origin: &'a str,
    ) -> (String, impl Fn(&ChatMessage) -> usize + 'a) {
        let (chat, prefer, img) = (
            self.wire_api == WireApi::ChatCompletions,
            self.prefers_reasoning_details(),
            self.images,
        );
        let ratio_origin = if prefer {
            format!("{origin}:details")
        } else {
            origin.to_owned()
        };
        let est = move |m: &ChatMessage| {
            let (r, p) = if chat {
                chat_replay(m, origin, prefer)
            } else {
                (m.reasoning_origin.as_deref() == Some(origin), false)
            };
            m.estimated_tokens_with_replay(r, p) - if img { 0 } else { m.image_tokens() }
        };
        (ratio_origin, est)
    }
    fn cache_route(&self) -> Option<(&'static str, &str)> {
        let key =
            (self.wire_api == WireApi::ChatCompletions).then_some(self.cache_key.as_deref()?)?;
        let name = providers::cache_route_header(&self.base_url, &self.model)?;
        (!self
            .headers
            .iter()
            .any(|(h, _)| h.eq_ignore_ascii_case(name)))
        .then_some((name, key))
    }
    fn request_headers(&self, key: Option<&str>, beta: Option<&str>) -> Vec<(String, String)> {
        let (mut out, mut betas, eq) = (
            Vec::<(String, String)>::new(),
            Vec::<&str>::new(),
            str::eq_ignore_ascii_case,
        );
        let has = |v: &[(String, String)], k| v.iter().any(|(n, _)| eq(n, k));
        for (n, v) in self
            .headers
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .chain(beta.map(|b| ("anthropic-beta", b)))
        {
            if eq(n, "anthropic-beta") {
                for p in v.split(',').map(str::trim) {
                    if !p.is_empty() && !betas.iter().any(|x| eq(x, p)) {
                        betas.push(p);
                    }
                }
            } else if !((eq(n, "content-type") || eq(n, "authorization")) && has(&out, n)) {
                out.push((n.into(), v.into()));
            }
        }
        let msg = self.wire_api == WireApi::Anthropic;
        if !has(&out, "content-type") {
            out.push(("content-type".into(), "application/json".into()));
        }
        if let Some(k) = key.filter(|_| msg) {
            out.push(("x-api-key".into(), k.into()));
        }
        if let Some(k) = key.filter(|_| !msg && !has(&out, "authorization")) {
            out.push(("authorization".into(), format!("Bearer {k}")));
        }
        if msg && !has(&out, "anthropic-version") {
            out.push(("anthropic-version".into(), "2023-06-01".into()));
        }
        if !betas.is_empty() {
            out.push(("anthropic-beta".into(), betas.join(",")));
        }
        if let Some((n, v)) = self.cache_route() {
            out.push((n.into(), v.into()));
        }
        out
    }
    fn cache_marks(&self) -> bool {
        if self.wire_api != WireApi::ChatCompletions || !is_openrouter_host(&self.base_url) {
            return false;
        }
        let (host, model) = (
            providers::url_host(&self.base_url),
            self.model.trim_start_matches('~').to_ascii_lowercase(),
        );
        providers::CACHE_MARKS
            .iter()
            .any(|(h, p)| host.as_deref() == Some(*h) && model.starts_with(p))
    }
    pub(crate) fn wire_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort.filter(|&e| {
            !(e == ReasoningEffort::None && self.model.to_ascii_lowercase().contains("ergo"))
        })
    }
    pub(crate) fn effort_plan(
        &self,
        messages: &[ChatMessage],
    ) -> (Option<ReasoningEffort>, Vec<(usize, ReasoningEffort)>) {
        let current = (self.wire_reasoning_effort(), Vec::new());
        if !self.supports_effort_updates() {
            return current;
        }
        let origin = self.origin_arc();
        let mut chosen = messages.iter().enumerate().filter_map(|(i, m)| {
            let (lvl, route) = m.effort.as_deref()?.split_once(' ')?;
            let ans = messages[i + 1..]
                .iter()
                .find(|m| m.effort.is_some() || m.role == "assistant")
                .is_none_or(|m| m.role == "assistant");
            Some((
                i,
                ReasoningEffort::parse(lvl)
                    .ok()
                    .filter(|_| route == origin.as_ref() && ans)?,
            ))
        });
        let Some((_, opening)) = chosen.next() else {
            return current;
        };
        let (mut run, mut changes) = (opening, Vec::new());
        for (i, effort) in chosen {
            if effort == run {
                continue;
            }
            let Some(level) = effort else { return current };
            changes.push((i, level));
            run = effort;
        }
        if run == self.reasoning_effort {
            (opening, changes)
        } else {
            current
        }
    }
    fn sends_credential_with(&self, url: Option<&reqwest::Url>) -> bool {
        self.chatgpt.is_some()
            || self.api_key.as_deref().is_some_and(|k| !k.is_empty())
            || self.headers.iter().any(|(n, _)| is_credential_header(n))
            || url.is_some_and(|u| !u.username().is_empty() || u.password().is_some())
    }
    #[cfg(test)]
    fn sends_credential(&self) -> bool {
        self.sends_credential_with(reqwest::Url::parse(self.base_url.trim()).ok().as_ref())
    }
    pub(crate) fn effort_stamp(&self) -> String {
        format!(
            "{} {}",
            self.reasoning_effort
                .map_or("default", ReasoningEffort::as_str),
            self.origin_arc()
        )
    }
    pub(crate) fn supports_effort_updates(&self) -> bool {
        providers::route_supports_effort_updates(self.wire_api, &self.model, self.chatgpt.is_some())
    }
    pub(crate) fn low_effort_notes(
        &self,
        sent: &[ChatMessage],
    ) -> Option<(Self, Vec<ChatMessage>)> {
        use ReasoningEffort::{High, Low, Max, Medium, XHigh};
        if !self.supports_effort_updates()
            || !matches!(self.reasoning_effort, Some(Medium | High | XHigh | Max))
            || !providers::effort_levels(&self.base_url, self.wire_api, &self.model)
                .contains(&"low")
        {
            return None;
        }
        let orig = self.effort_plan(&crate::compaction::notes_messages(self, sent));
        let mut low = self.clone();
        low.reasoning_effort = Some(Low);
        let notes = crate::compaction::notes_messages(&low, sent);
        let lp = low.effort_plan(&notes);
        let n = sent.len();
        (lp.0 == orig.0
            && lp
                .1
                .iter()
                .filter(|(i, _)| *i < n)
                .eq(orig.1.iter().filter(|(i, _)| *i < n)))
        .then_some((low, notes))
    }
    pub(crate) fn origin_arc(&self) -> Arc<str> {
        let cid = self.chatgpt.as_ref().map(|a| a.identity.as_str());
        if let Some(((w, u, m, k, id, h), o)) = crate::lock(&self.origin_cache.0).as_ref() {
            if *w == self.wire_api
                && u == &self.base_url
                && m == &self.model
                && k == &self.api_key
                && id.as_deref() == cid
                && h == &self.headers
            {
                return Arc::clone(o);
            }
        }
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        let tag = match self.wire_api {
            WireApi::Responses => "\nresponses",
            WireApi::Anthropic => "\nanthropic",
            WireApi::ChatCompletions => "",
        };
        for s in [self.base_url.trim_end_matches('/'), "\n", &self.model, "\n", self.api_key.as_deref().unwrap_or(""), tag] {
            ctx.update(s.as_bytes());
        }
        if let Some(id) = cid {
            ctx.update(b"\n");
            ctx.update(id.as_bytes());
        }
        for (n, v) in &self.headers {
            for b in [b"\n".as_slice(), n.to_ascii_lowercase().as_bytes(), b":", v.as_bytes()] {
                ctx.update(b);
            }
        }
        let arc: Arc<str> = Arc::from(crate::text::hex(&ctx.finish().as_ref()[..8]));
        let key = (self.wire_api, self.base_url.clone(), self.model.clone(), self.api_key.clone(), cid.map(str::to_owned), self.headers.clone());
        *crate::lock(&self.origin_cache.0) = Some((key, Arc::clone(&arc)));
        arc
    }
    pub fn origin(&self) -> String {
        self.origin_arc().to_string()
    }
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        limit: usize,
        tools_wire: &str,
        cancelled: Arc<CancelToken>,
        mut on_delta: impl FnMut(StreamDelta) + Send,
    ) -> Result<CompletionResult, String> {
        self.stream_chat_inner(messages, limit, tools_wire, 0, cancelled, &mut on_delta).await
    }
    pub(crate) async fn stream_chat_with_clean_prefix(
        &self,
        msgs: &[ChatMessage],
        limit: usize,
        tools: &str,
        clean: usize,
        cancelled: Arc<CancelToken>,
        mut on_delta: impl FnMut(StreamDelta) + Send,
    ) -> Result<CompletionResult, String> {
        self.stream_chat_inner(msgs, limit, tools, clean, cancelled, &mut on_delta)
            .await
    }
    async fn stream_chat_inner(
        &self,
        msgs: &[ChatMessage],
        limit: usize,
        tools: &str,
        clean: usize,
        cancelled: Arc<CancelToken>,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<CompletionResult, String> {
        if self.reasoning_effort.is_some() {
            providers::validate_reasoning_effort(
                &self.base_url,
                self.wire_api,
                &self.model,
                self.reasoning_effort,
            )?;
        }
        if self.wire_api == WireApi::Anthropic
            && self
                .headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("x-api-key"))
                .count()
                > usize::from(self.api_key.is_none())
        {
            return Err("native Messages requires one API key source".into());
        }
        if self.chatgpt.is_some()
            && (self.wire_api != WireApi::Responses
                || self.base_url != crate::chatgpt::API
                || !self.headers.is_empty()
                || self.api_key.is_some())
        {
            return Err("ChatGPT credentials require the fixed OpenAI endpoint without custom credentials or headers".into());
        }
        let base = reqwest::Url::parse(self.base_url.trim());
        if let Some(r) = base
            .as_ref()
            .ok()
            .filter(|u| self.sends_credential_with(Some(u)))
            .and_then(plain_http_refusal_url)
        {
            return Err(r);
        }
        let (body, prefix, beta, suffix) = match self.wire_api {
            WireApi::Anthropic => {
                let (b, p, ch) = anthropic::serialize_clean(self, msgs, limit, tools, clean)?;
                (b, Some(p), ch.then_some(providers::EFFORT_BETA), "messages")
            }
            WireApi::Responses => (
                responses::serialize_clean(self, msgs, limit, tools, clean)?,
                None,
                None,
                "responses",
            ),
            WireApi::ChatCompletions => (ser_chat(self, msgs, limit, tools, clean)?, None, None, "chat/completions"),
        };
        let mut url = base.map_err(|e| format!("request failed: {e}"))?;
        if !url.cannot_be_a_base() && url.query().is_none() && url.fragment().is_none() {
            url.set_path(&format!("{}/{suffix}", url.path().trim_end_matches('/')));
        } else {
            url = reqwest::Url::parse(&format!(
                "{}/{suffix}",
                self.base_url.trim().trim_end_matches('/')
            ))
            .map_err(|e| format!("request failed: {e}"))?;
        }
        let mut base_req = shared_http().post(url.clone()).body(body);
        let (mut attempt, mut unreached, mut cuts) = (0u32, 0u32, 0u32);
        let (mut budget, idle, cancel) = (MAX_ATTEMPTS, self.idle_timeout, &cancelled);
        macro_rules! retry {
            ($last:expr, $msg:expr, $wait:expr) => {{
                on_delta(StreamDelta::Retry { attempt: attempt + 1, max_attempts: $last, reason: $msg.to_string() });
                if tokio::select! { _ = tokio::time::sleep($wait) => false, _ = cancel.cancelled() => true } { return Ok(cancelled_response()); }
            }};
        }
        loop {
            attempt += 1;
            let access = match &self.chatgpt {
                Some(auth) => {
                    tokio::select! { r = auth.access() => Some(r?), _ = cancel.cancelled() => return Ok(cancelled_response()) }
                }
                None => None,
            };
            let key = access
                .as_deref()
                .or(self.api_key.as_deref())
                .filter(|k| !k.is_empty());
            let req = base_req
                .try_clone()
                .ok_or_else(|| "request failed: uncloneable request".to_string())?;
            let req = self
                .request_headers(key, beta)
                .into_iter()
                .fold(req, |r, (n, v)| r.header(n, v));
            let resp = match tokio::select! { r = tokio::time::timeout(idle, req.send()) => r, _ = cancel.cancelled() => return Ok(cancelled_response()) }
            {
                Ok(Ok(r)) => r,
                res => {
                    let (last, can_retry, msg, repair) = match res {
                        Err(_) => {
                            unreached = 0;
                            (
                                budget,
                                true,
                                format!("request failed: {}", silence(idle)),
                                "",
                            )
                        }
                        Ok(Err(e)) => {
                            let retryable = e.is_connect() || e.is_timeout() || e.is_request();
                            unreached =
                                u32::from(e.is_connect() || e.is_timeout()) * (unreached + 1);
                            let last = if unreached == 0 {
                                budget
                            } else {
                                budget.min(attempt + UNREACHED_ATTEMPTS - unreached)
                            };
                            let (m, r) = never_connected(&e).unwrap_or_else(|| {
                                (format!("request failed: {}", describe_transport(e)), "")
                            });
                            (last, retryable, m, r)
                        }
                        Ok(Ok(_)) => unreachable!(),
                    };
                    if attempt < last && can_retry {
                        retry!(last, &msg, backoff(attempt, None));
                        continue;
                    }
                    return Err(if repair.is_empty() {
                        msg
                    } else {
                        format!("{msg}: {repair}")
                    });
                }
            };
            unreached = 0;
            let asked = header_str(&resp, "retry-after").and_then(|s| s.trim().parse().ok());
            let beyond_cap = asked.filter(|&s| s > RETRY_AFTER_CAP_SECS);
            let mut streamed = false;
            let (reply, unfinished) = if !resp.status().is_success() {
                let (status, code) = (resp.status(), resp.status().as_u16());
                let req_id = header_str(&resp, "x-request-id").map(str::to_string);
                let body = match read_body(resp, cancel, idle).await {
                    Ok(Some(b)) => b,
                    Ok(None) => return Ok(cancelled_response()),
                    Err(_)
                        if (is_gateway_status(code) || matches!(code, 408 | 429))
                            && !cancel.is_cancelled() =>
                    {
                        Vec::new()
                    }
                    Err(e) => return Err(format!("backend returned {status}: {e}")),
                };
                let text = String::from_utf8_lossy(&body);
                let err_v = serde_json::from_str::<Value>(&text).ok();
                let message = if self.wire_api == WireApi::Responses {
                    responses::http_failure(&text, req_id.as_deref())
                } else {
                    describe_backend(&text)
                };
                let low_msg = message.to_ascii_lowercase();
                let low_text = text.to_ascii_lowercase();
                let has_kw = |kw| low_msg.contains(kw) || low_text.contains(kw);
                let retry_chat = self.wire_api == WireApi::ChatCompletions
                    && matches!(code, 400 | 422)
                    && ((!tools.is_empty()
                        && tools != "[]"
                        && has_kw("parallel_tool_calls")
                        && self.parallel_tool_calls.swap(false, Ordering::Relaxed))
                        || (self.send_stream_options
                            && has_kw("stream_options")
                            && !self.drop_stream_options.swap(true, Ordering::Relaxed)));
                if retry_chat {
                    let body = ser_chat(self, msgs, limit, tools, clean)?;
                    base_req = shared_http().post(url.clone()).body(body);
                    attempt -= 1;
                    continue;
                }
                if matches!(code, 400 | 422)
                    && (thought_requires_text(&message)
                        || err_v.as_ref().is_some_and(|b| {
                            b["error"]["metadata"]["raw"]
                                .as_str()
                                .is_some_and(thought_requires_text)
                        }))
                {
                    let origin = self.origin_arc();
                    if msgs.iter().any(|m| {
                        m.reasoning_origin.as_deref() == Some(origin.as_ref())
                            && blank_on_wire(m, false)
                            && !blank_on_wire(m, true)
                    }) {
                        on_delta(StreamDelta::ThoughtRepresentationRefused);
                    }
                }
                let mut err = format!("backend returned {status}: {message}");
                if let Some(sent) = self.temperature.filter(|_| low_msg.contains("temperature")) {
                    err.push_str(&format!(" (settings.json sets temperature {sent}; older versions wrote 0.2 there on every save, so if you did not choose it, delete the key and the server's default applies)"));
                }
                if matches!(code, 400 | 422)
                    && self.reasoning_effort.is_some()
                    && (low_msg.contains("reasoning_effort") || low_msg.contains("reasoning"))
                {
                    err.push_str(
                        " (use /effort default or --effort default to omit reasoning_effort)",
                    );
                }
                if let Some(h) = self.key_hint.as_deref().filter(|_| code == 401) {
                    err.push_str(h);
                }
                let exhausted = quota_exhausted(&text)
                    || (self.wire_api == WireApi::Responses
                        && err_v.as_ref().is_some_and(|v| {
                            v["error"]["code"] == "subscription_sharing_usage_limit_exceeded"
                        }));
                let f = ServerFailure {
                    message: err,
                    retryable: is_retryable_status(code) && !exhausted,
                    limited: code == 429 && !exhausted,
                    gateway: is_gateway_status(code),
                };
                (CompletionResult::default(), Some(Unfinished::Failed(f)))
            } else {
                match self.wire_api {
                    WireApi::Anthropic => Box::pin(anthropic::read(resp, cancel, idle, prefix.as_ref(), on_delta, &mut streamed)).await,
                    WireApi::Responses => Box::pin(responses::read(resp, cancel, idle, on_delta, &mut streamed)).await,
                    WireApi::ChatCompletions => read_chat(resp, cancel, idle, on_delta).await,
                }
            };
            if let Some(Unfinished::Failed(f)) = &unfinished {
                budget = f.budget(budget);
            }
            let partial = streamed || reply.has_partial();
            let ok = attempt < budget && (!partial || cuts < CUT_RETRIES);
            let last = if partial {
                budget.min(attempt + CUT_RETRIES - cuts)
            } else {
                budget
            };
            let again = " and is asked for again from its start";
            let (reason, wait) = match unfinished {
                Some(Unfinished::Interrupted(r)) if ok => (
                    if partial {
                        format!("the reply was cut short ({r}){again}")
                    } else {
                        r
                    },
                    backoff(attempt, None),
                ),
                Some(Unfinished::Silent(r)) if ok && (!partial || reply.content.is_empty()) => {
                    (r, backoff(attempt, None))
                }
                Some(Unfinished::Failed(f)) if f.retryable && ok && beyond_cap.is_none() => (
                    if partial {
                        format!("the reply failed partway ({}){again}", f.message)
                    } else {
                        f.message
                    },
                    backoff(attempt, asked),
                ),
                Some(Unfinished::Failed(mut f)) => {
                    if let Some(s) = beyond_cap {
                        f.message.push_str(&format!(" (the server asks for a retry after {s}s)"));
                    }
                    return Err(f.message);
                }
                _ => return Ok(reply.normalize_empty_tool_arguments(limit)),
            };
            cuts += u32::from(partial);
            if let Some(usage) = reply.usage {
                on_delta(StreamDelta::Usage(usage));
            }
            retry!(last, &reason, wait);
        }
    }
}
pub(super) enum Unfinished {
    Interrupted(String),
    Silent(String),
    Failed(ServerFailure),
}
#[derive(Default)]
pub(super) struct ServerFailure {
    pub(super) message: String,
    pub(super) retryable: bool,
    pub(super) limited: bool,
    pub(super) gateway: bool,
}
impl ServerFailure {
    fn budget(&self, b: u32) -> u32 {
        b.max(u32::from(self.limited) * RATE_LIMIT_ATTEMPTS)
            .max(u32::from(self.gateway) * GATEWAY_ATTEMPTS)
    }
}
pub(super) fn fatal(msg: impl Into<String>) -> Option<Unfinished> {
    Some(Unfinished::Failed(ServerFailure {
        message: msg.into(),
        ..Default::default()
    }))
}
pub(super) fn append_request_id(msg: &mut String, id: Option<&str>) {
    if let Some(id) = id {
        msg.push_str(&format!(" (request ID: {})", truncate(id, 120)));
    }
}
pub(super) type ToolCache<T> = OnceLock<Mutex<Vec<(String, Arc<T>)>>>;
pub(super) fn cached_tools<T>(c: &ToolCache<T>, t: &str, f: impl FnOnce(&str) -> Result<T, String>) -> Result<Arc<T>, String> {
    let mut g = crate::lock(c.get_or_init(Default::default));
    if let Some((_, v)) = g.iter().find(|(k, _)| k == t) {
        return Ok(Arc::clone(v));
    }
    let v = Arc::new(f(t)?);
    if g.len() >= 8 {
        g.remove(0);
    }
    g.push((t.to_owned(), Arc::clone(&v)));
    Ok(v)
}
pub(crate) fn make_tool_call(id: String, name: String, arguments: String, extra_content: Option<Box<RawValue>>) -> ToolCall {
    ToolCall { id, kind: "function".into(), function: ToolCallFunction { name, arguments }, extra_content }
}
pub(crate) fn try_ready_tool_call(id: &str, name: &str, arguments: &str) -> Option<ToolCall> {
    let t = arguments.trim();
    if id.is_empty() || name.is_empty() || !t.starts_with('{') || !t.ends_with('}') {
        return None;
    }
    serde_json::from_str::<serde::de::IgnoredAny>(t).ok()?;
    Some(make_tool_call(id.into(), name.into(), arguments.into(), None))
}
pub(super) fn emit_ready_tool_once(r: &mut HashSet<String>, id: &str, n: &str, a: &str, on: &mut dyn FnMut(StreamDelta)) {
    if r.len() < MAX_TOOL_CALLS && !r.contains(id) {
        if let Some(tc) = try_ready_tool_call(id, n, a) {
            r.insert(id.into());
            on(StreamDelta::ToolCallReady(tc));
        }
    }
}
pub(super) fn push_content(dst: &mut String, t: Cow<'_, str>, on: &mut dyn FnMut(StreamDelta)) {
    if dst.is_empty() {
        dst.reserve(1024);
    }
    dst.push_str(&t);
    on(StreamDelta::Content(t.into_owned()));
}
pub(super) fn is_json(resp: &reqwest::Response) -> bool {
    header_str(resp, "content-type").is_some_and(|ct| ct.contains("application/json"))
}
pub(super) async fn read_json(r: reqwest::Response, c: &CancelToken, i: Duration, bad: &str) -> Result<Option<(Vec<u8>, Value)>, String> {
    let Some(b) = read_body(r, c, i).await? else { return Ok(None) };
    let v = serde_json::from_slice(&b).map_err(|e| format!("{bad}: {e}"))?;
    Ok(Some((b, v)))
}
enum Chunk<B, E> {
    Data(B),
    Eof,
    OverLimit,
    Timeout,
    Cancelled,
    Err(E),
}
async fn next_chunk<S: futures_util::Stream<Item = Result<B, E>> + Unpin, B: AsRef<[u8]>, E>(
    stream: &mut S, cancel: &CancelToken, wait: Duration, got: &mut usize,
) -> Chunk<B, E> {
    if cancel.is_cancelled() {
        return Chunk::Cancelled;
    }
    let item = match futures_util::FutureExt::now_or_never(stream.next()) {
        Some(c) => c,
        None => tokio::select! {
            r = tokio::time::timeout(wait, stream.next()) => match r { Ok(c) => c, Err(_) => return Chunk::Timeout },
            _ = cancel.cancelled() => return Chunk::Cancelled,
        },
    };
    match item {
        None => Chunk::Eof,
        Some(Err(e)) => Chunk::Err(e),
        Some(Ok(c)) if c.as_ref().len() > MAX_RESPONSE_BYTES - *got => Chunk::OverLimit,
        Some(Ok(c)) => {
            *got += c.as_ref().len();
            Chunk::Data(c)
        }
    }
}
#[derive(Default)]
pub(super) struct SseCtrl {
    deadline: Option<tokio::time::Instant>,
    saw_term: bool,
    drain: bool,
}
impl SseCtrl {
    fn set_deadline(&mut self, idle: Duration, grace: Duration) {
        let t = tokio::time::Instant::now() + idle.min(grace);
        self.deadline = Some(self.deadline.map_or(t, |d| d.min(t)));
    }
}
pub(super) enum SseAction {
    Continue,
    Done(Option<Unfinished>),
    Finish(CompletionResult),
}
pub(super) type SseIn<'a> = (reqwest::Response, &'a CancelToken, Duration);
pub(super) type SseCb<'a> = &'a mut (dyn FnMut(&[u8], &mut CompletionResult, &mut SseCtrl) -> SseAction + Send);
pub(super) async fn drive_sse((resp, cancelled, idle): SseIn<'_>, eof_msg: &str, multiline: bool, on_event: SseCb<'_>) -> (CompletionResult, Option<Unfinished>) {
    let close = conn_closes(&resp);
    let mut reply = CompletionResult {
        finish_reason: if multiline { TRUNCATED } else { "stop" }.into(),
        ..Default::default()
    };
    let (mut stream, mut evs, mut got) = (resp.bytes_stream(), SseEvents::default(), 0usize);
    let (mut ctl, mut unf) = (SseCtrl::default(), None);
    'outer: loop {
        let Some(wait) = ctl.deadline.map_or(Some(idle), |d| {
            d.checked_duration_since(tokio::time::Instant::now())
                .filter(|w| !w.is_zero())
        }) else {
            ctl.drain = ctl.saw_term;
            break;
        };
        match next_chunk(&mut stream, cancelled, wait, &mut got).await {
            Chunk::Cancelled => {
                reply.finish_reason = "cancelled".into();
                break;
            }
            Chunk::Timeout if ctl.saw_term => {
                ctl.drain = true;
                break;
            }
            Chunk::Timeout => {
                unf = Some(Unfinished::Silent(silence(idle)));
                break;
            }
            Chunk::OverLimit => {
                ctl.saw_term = false;
                break;
            }
            Chunk::Err(_) if ctl.saw_term => break,
            Chunk::Err(e) => {
                unf = Some(Unfinished::Interrupted(if multiline {
                    eof_msg.into()
                } else {
                    describe_transport(e)
                }));
                break;
            }
            Chunk::Eof => {
                // CE-9B / BUG-SSE-1: flush any complete trailing line or buffered multiline event at EOF.
                if let Some(d) = evs.take_eof(multiline) {
                    match on_event(d, &mut reply, &mut ctl) {
                        SseAction::Continue => {}
                        SseAction::Done(u) => {
                            unf = u;
                            break;
                        }
                        SseAction::Finish(done) => return (done, None),
                    }
                }
                if !ctl.saw_term && unf.is_none() {
                    unf = Some(Unfinished::Interrupted(eof_msg.into()));
                }
                break;
            }
            Chunk::Data(c) => evs.push(&c),
        }
        while let Some(data) = evs.next(multiline) {
            let act = on_event(data, &mut reply, &mut ctl);
            if cancelled.is_cancelled() {
                reply.finish_reason = "cancelled".into();
                return (reply, None);
            }
            match act {
                SseAction::Continue => {}
                SseAction::Done(u) => {
                    unf = u;
                    break 'outer;
                }
                SseAction::Finish(done) => {
                    if !close {
                        drain(stream);
                    }
                    return (done, None);
                }
            }
        }
    }
    if ctl.drain && !close {
        drain(stream);
    }
    if !ctl.saw_term && reply.finish_reason != "cancelled" {
        reply.finish_reason = TRUNCATED.into();
    }
    (reply, unf)
}
fn server_failure(error: &Value, raw: &str) -> ServerFailure {
    let code = &error["code"];
    let status = code
        .as_u64()
        .or_else(|| code.as_str()?.parse().ok())
        .and_then(|s| u16::try_from(s).ok());
    let has_k = |w: &str| {
        [code, &error["type"]]
            .into_iter()
            .filter_map(Value::as_str)
            .any(|k| k.contains(w))
    };
    let quota = has_k("quota");
    let message = error["message"]
        .as_str()
        .or(error.as_str())
        .map_or_else(|| describe_backend(raw), |m| truncate(m, 600));
    let low = message.to_ascii_lowercase();
    let msg_rl = status.is_none()
        && !quota
        && !low.contains("insufficient_quota")
        && (low.contains("rate limit reached") || low.contains("too many requests"));
    let retryable = !quota
        && status.map_or_else(
            || msg_rl || "rate_limit overloaded server_error".split(' ').any(has_k),
            is_retryable_status,
        );
    let limited = retryable && (status == Some(429) || msg_rl || has_k("rate_limit"));
    let gateway = retryable && status.is_some_and(is_gateway_status);
    let tag = match code {
        Value::Null => String::new(),
        Value::String(c) => format!(" ({c})"),
        c => format!(" ({c})"),
    };
    ServerFailure {
        message: format!("backend reported an error{tag}: {message}"),
        retryable,
        limited,
        gateway,
    }
}
#[inline]
pub(super) fn fast_str<const ESC: bool>(b: &[u8]) -> Option<(&str, &[u8])> {
    let mut i = 0;
    while let Some(rel) = memchr::memchr2(b'"', b'\\', &b[i..]) {
        let pos = i + rel;
        if b[i..pos].iter().any(|&c| c < 0x20) {
            return None;
        }
        if b[pos] == b'"' {
            return Some((std::str::from_utf8(&b[..pos]).ok()?, &b[pos + 1..]));
        }
        if !ESC
            || !matches!(
                b.get(pos + 1),
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't')
            )
        {
            return None;
        }
        i = pos + 2;
    }
    None
}
pub(super) fn raw_str<'a>(raw: Option<&'a RawValue>) -> Option<Cow<'a, str>> {
    let raw = raw?.get();
    let b = raw.as_bytes().strip_prefix(b"\"")?;
    if let Some((s, b"")) = fast_str::<false>(b) {
        return Some(Cow::Borrowed(s));
    }
    serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
}
#[inline]
pub(super) fn fast_u64(b: &[u8]) -> Option<(u64, &[u8])> {
    match *b.first()? {
        b'0' => (!b.get(1).is_some_and(u8::is_ascii_digit)).then_some((0, &b[1..])),
        b'1'..=b'9' => {
            let n = b
                .iter()
                .position(|c| !c.is_ascii_digit())
                .unwrap_or(b.len());
            (n <= 18).then(|| {
                (
                    b[..n]
                        .iter()
                        .fold(0u64, |v, &d| v * 10 + u64::from(d - b'0')),
                    &b[n..],
                )
            })
        }
        _ => None,
    }
}
#[inline]
fn fast_json_str_into<'a>(
    b: &'a [u8],
    scratch: &mut [u8; 2048],
) -> Option<(Result<&'a str, usize>, &'a [u8])> {
    if let Some((s, rest)) = fast_str::<false>(b) {
        return Some((Ok(s), rest));
    }
    let (mut i, mut len) = (0usize, 0usize);
    while let Some(rel) = memchr::memchr2(b'"', b'\\', &b[i..]) {
        let (pos, seg) = (i + rel, &b[i..i + rel]);
        if seg.iter().any(|&c| c < 0x20) || len + seg.len() > scratch.len() {
            return None;
        }
        scratch[len..len + seg.len()].copy_from_slice(seg);
        len += seg.len();
        if b[pos] == b'"' {
            std::str::from_utf8(&scratch[..len]).ok()?;
            return Some((Err(len), &b[pos + 1..]));
        }
        let esc = match *b.get(pos + 1)? {
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'"' => b'"',
            b'\\' => b'\\',
            b'/' => b'/',
            _ => return None,
        };
        if len >= scratch.len() {
            return None;
        }
        (scratch[len], len, i) = (esc, len + 1, pos + 2);
    }
    None
}
#[inline]
fn mark_bit(seen: &mut u8, bit: u8) -> Option<()> {
    (*seen & bit == 0).then(|| *seen |= bit)
}
#[inline]
fn fast_key<'a>(s: &'a [u8], keys: &[&str], seen: &mut u8) -> Option<(usize, &'a [u8])> {
    let (k, r) = fast_str::<false>(s.strip_prefix(b"\"")?)?;
    let i = keys.iter().position(|&x| x == k)?;
    mark_bit(seen, 1 << i)?;
    Some((i, r.strip_prefix(b":")?))
}
#[derive(Debug, PartialEq, Eq)]
enum FastChatDelta<'a> {
    Content(&'a str),
    Reasoning(bool, &'a str),
    ToolArgs { index: u64, args: &'a str },
}
#[inline]
fn fast_chat_delta<'a>(data: &'a [u8], scratch: &'a mut [u8; 2048]) -> Option<FastChatDelta<'a>> {
    const TOP: [&str; 7] = [
        "id", "object", "created", "model", "system_fingerprint", "service_tier", "provider",
    ];
    const DELTA: [&str; 5] = ["role", "content", "reasoning_content", "reasoning", "tool_calls"];
    const TC: [&str; 4] = ["index", "id", "type", "function"];
    let (mut s, mut top_seen, mut choice_seen) = (data.strip_prefix(b"{")?, 0u8, 0u8);
    while !s.starts_with(b"\"choices\":[{") {
        let (_, r) = fast_key(s, &TOP, &mut top_seen)?;
        s = if let Some(v) = r.strip_prefix(b"\"") {
            fast_str::<false>(v)?.1
        } else if let Some(v) = r.strip_prefix(b"null") {
            v
        } else {
            fast_u64(r)?.1
        }
        .strip_prefix(b",")?;
    }
    s = s.strip_prefix(b"\"choices\":[{")?;
    if let Some(r) = s.strip_prefix(b"\"index\":") {
        choice_seen = 1;
        s = fast_u64(r)?.1.strip_prefix(b",")?;
    }
    s = s.strip_prefix(b"\"delta\":{")?;
    let (mut out, mut delta_seen, mut first) =
        (None::<(usize, u64, Result<&'a str, usize>)>, 0u8, true);
    while !s.starts_with(b"}") {
        if !std::mem::take(&mut first) {
            s = s.strip_prefix(b",")?;
        }
        let (tag, r) = fast_key(s, &DELTA, &mut delta_seen)?;
        match tag {
            0 => s = fast_str::<false>(r.strip_prefix(b"\"")?)?.1,
            1..=3 => {
                if let Some(rest) = r.strip_prefix(b"null") {
                    s = rest;
                } else if tag == 1 && r.starts_with(b"\"\"") {
                    s = &r[2..];
                } else if out.is_some() {
                    return None;
                } else {
                    let (t, rest) = fast_json_str_into(r.strip_prefix(b"\"")?, scratch)?;
                    (out, s) = (Some((tag, 0, t)), rest);
                }
            }
            _ => {
                if let Some(rest) = r.strip_prefix(b"null") {
                    s = rest;
                    continue;
                }
                if out.is_some() {
                    return None;
                }
                let (mut tc, mut idx, mut args, mut tc_first, mut tc_seen) =
                    (r.strip_prefix(b"[{")?, None, None, true, 0u8);
                while !tc.starts_with(b"}") {
                    if !std::mem::take(&mut tc_first) {
                        tc = tc.strip_prefix(b",")?;
                    }
                    let (t, tr) = fast_key(tc, &TC, &mut tc_seen)?;
                    match t {
                        0 => {
                            let (n, rest) = fast_u64(tr)?;
                            (idx, tc) = (Some(n), rest);
                        }
                        1 => tc = tr.strip_prefix(b"null")?,
                        2 => {
                            tc = tr
                                .strip_prefix(b"\"function\"")
                                .or_else(|| tr.strip_prefix(b"null"))?
                        }
                        _ => {
                            let (a, r) = fast_json_str_into(
                                tr.strip_prefix(b"{\"arguments\":\"")?,
                                scratch,
                            )?;
                            (args, tc) = (Some(a), r.strip_prefix(b"}")?);
                        }
                    }
                }
                (out, s) = (Some((4, idx?, args?)), tc.strip_prefix(b"}]")?);
            }
        }
    }
    let mut tail = s.strip_prefix(b"}")?;
    while let Some(r) = tail.strip_prefix(b",") {
        let (bit, rest) = if let Some(x) = r.strip_prefix(b"\"logprobs\":null") {
            (2, x)
        } else if let Some(x) = r.strip_prefix(b"\"finish_reason\":null") {
            (4, x)
        } else {
            (1, fast_u64(r.strip_prefix(b"\"index\":")?)?.1)
        };
        mark_bit(&mut choice_seen, bit)?;
        tail = rest;
    }
    if !matches!(tail.strip_prefix(b"}]")?, b"}" | b",\"usage\":null}") {
        return None;
    }
    let Some((tag, index, val)) = out else {
        return Some(FastChatDelta::Content(""));
    };
    let text = match val {
        Ok(v) => v,
        Err(n) => std::str::from_utf8(&scratch[..n]).ok()?,
    };
    Some(match tag {
        1 => FastChatDelta::Content(text),
        2 | 3 => FastChatDelta::Reasoning(tag == 2, text),
        _ => FastChatDelta::ToolArgs { index, args: text },
    })
}
fn maybe_emit_ready_tool(c: &mut PartialToolCall, on_delta: &mut dyn FnMut(StreamDelta)) {
    if !c.ready_emitted && c.arguments.as_bytes().trim_ascii_end().ends_with(b"}") {
        if let Some(tc) = try_ready_tool_call(&c.id, &c.name, &c.arguments) {
            c.ready_emitted = true;
            on_delta(StreamDelta::ToolCallReady(tc));
        }
    }
}
async fn read_chat(
    resp: reqwest::Response,
    cancelled: &CancelToken,
    idle: Duration,
    on_delta: &mut (dyn FnMut(StreamDelta) + Send),
) -> (CompletionResult, Option<Unfinished>) {
    if is_json(&resp) {
        let (body, v) = match read_json(resp, cancelled, idle, "bad JSON response").await {
            Ok(Some(x)) => x,
            Ok(None) => return (cancelled_response(), None),
            Err(e) => return (CompletionResult::default(), fatal(e)),
        };
        let choice = &v["choices"][0];
        let error = [&v["error"], &choice["error"]]
            .into_iter()
            .find(|e| !e.is_null());
        if error.is_some() || choice["finish_reason"] == "error" {
            let f = server_failure(
                error.unwrap_or(&Value::Null),
                &String::from_utf8_lossy(&body),
            );
            return (CompletionResult::default(), Some(Unfinished::Failed(f)));
        }
        return match parse_complete_response(&v, on_delta) {
            Ok(r) => (r, None),
            Err(e) => (CompletionResult::default(), fatal(e)),
        };
    }
    let (mut refusal, mut details, mut open) = (String::new(), Vec::new(), OpenDetails::new());
    let (mut partials, mut complete_msg) = (Vec::<PartialToolCall>::new(), false);
    let (mut res, unf) = {
        let mut on_ev = |data: &[u8], reply: &mut CompletionResult, ctl: &mut SseCtrl| {
        if data == b"[DONE]" {
            (ctl.saw_term, ctl.drain) = (true, true);
            return SseAction::Done(None);
        }
        let mut scratch = [0u8; 2048];
        match fast_chat_delta(data, &mut scratch) {
            Some(FastChatDelta::Content(t)) => {
                if !t.is_empty() {
                    push_content(&mut reply.content, Cow::Borrowed(t), on_delta);
                }
                return SseAction::Continue;
            }
            Some(FastChatDelta::Reasoning(is_rc, t)) => {
                let slot = if is_rc { &mut reply.reasoning_content } else { &mut reply.reasoning };
                slot.get_or_insert_default().push_str(t);
                if !t.is_empty() {
                    on_delta(StreamDelta::Reasoning(t.into()));
                }
                return SseAction::Continue;
            }
            Some(FastChatDelta::ToolArgs { index, args }) => {
                if let Some(at) = partials.iter().rposition(|c| c.index.unwrap_or(0) == index) {
                    partials[at].arguments.push_str(args);
                    maybe_emit_ready_tool(&mut partials[at], on_delta);
                    return SseAction::Continue;
                }
            }
            None => {}
        }
        let parsed = match serde_json::from_slice::<StreamChunk>(data) {
            Ok(c) => c,
            Err(_) if ctl.saw_term => return SseAction::Done(None),
            Err(e) => {
                return SseAction::Done(Some(Unfinished::Interrupted(format!(
                    "the stream carried a line this client cannot read: {e}"
                ))))
            }
        };
        let has_usage = parsed.usage.as_ref().is_some_and(Value::is_object);
        if let Some(u) = parsed.usage.as_ref().and_then(parse_usage) {
            reply.usage = Some(u);
            if ctl.saw_term {
                ctl.set_deadline(idle, FINISHED_USAGE_GRACE);
            }
        }
        let mut choice = parsed.choices.and_then(|c| c.into_iter().next());
        let error = parsed.error.or_else(|| choice.as_mut()?.error.take());
        if error.is_some()
            || choice
                .as_ref()
                .is_some_and(|c| c.finish_reason.as_deref() == Some("error"))
        {
            return SseAction::Done(Some(error.map_or_else(
                || {
                    Unfinished::Interrupted(
                        "the server ended the stream with finish_reason error and no error".into(),
                    )
                },
                |e| Unfinished::Failed(server_failure(&e, &String::from_utf8_lossy(data))),
            )));
        }
        let Some(choice) = choice else {
            if ctl.saw_term && has_usage {
                ctl.drain = true;
                return SseAction::Done(None);
            }
            return SseAction::Continue;
        };
        if choice.delta.is_none()
            && choice.message.is_some()
            && reply.content.is_empty()
            && partials.is_empty()
        {
            return match serde_json::from_slice::<Value>(data)
                .map_err(|e| format!("bad JSON response: {e}"))
                .and_then(|v| parse_complete_response(&v, on_delta))
            {
                Ok(done) => {
                    complete_msg = true;
                    SseAction::Finish(done)
                }
                Err(msg) => SseAction::Done(fatal(msg)),
            };
        }
        if let Some(reason) = choice.finish_reason {
            (ctl.saw_term, reply.finish_reason) = (true, reason);
            let grace = if has_usage {
                FINISHED_USAGE_GRACE
            } else {
                FINISHED_GRACE
            };
            ctl.set_deadline(idle, grace);
        }
        let d = choice.delta.unwrap_or_default();
        if let Some(t) = d.content.filter(|t| !t.is_empty()) {
            push_content(&mut reply.content, t, on_delta);
        }
        refusal.push_str(d.refusal.as_deref().unwrap_or_default());
        if let Some(t) = &d.reasoning_content {
            reply.reasoning_content.get_or_insert_default().push_str(t);
        }
        if let Some(t) = &d.reasoning {
            reply.reasoning.get_or_insert_default().push_str(t);
        }
        if let Some(t) = d
            .reasoning_content
            .or(d.reasoning)
            .filter(|t| !t.is_empty())
        {
            on_delta(StreamDelta::Reasoning(t.into_owned()));
        }
        if let Some(Value::Array(parts)) = d.reasoning_details {
            for p in parts {
                merge_reasoning_detail(&mut details, &mut open, p);
            }
        }
        for tc in d.tool_calls.into_iter().flatten() {
            let (name, args) = tc.function.map_or((None, None), |f| (f.name, f.arguments));
            let (id, name) = (
                tc.id.filter(|s| !s.is_empty()),
                name.filter(|s| !s.is_empty()),
            );
            let Some(at) = tool_slot(
                &mut partials,
                tc.index,
                id.as_deref(),
                name.as_deref(),
                args.as_ref(),
            ) else {
                ctl.saw_term = false;
                return SseAction::Done(None);
            };
            let c = &mut partials[at];
            if let Some(id) = id.filter(|_| c.id.is_empty()) {
                c.id = id;
            }
            if let Some(n) = name {
                if n == c.name {
                    c.name_repeats += 1;
                } else {
                    c.name
                        .push_str(&c.name.repeat(std::mem::take(&mut c.name_repeats)));
                    c.name.push_str(&n);
                }
            }
            match args {
                Some(Value::String(a)) => c.arguments.push_str(&a),
                Some(a) => c.arguments = a.to_string(),
                None => {}
            }
            if let Some(extra) = tc.extra_content {
                c.extra_content = Some(extra);
            }
            maybe_emit_ready_tool(c, on_delta);
        }
        SseAction::Continue
        };
        drive_sse((resp, cancelled, idle), "the stream ended before the reply finished", false, &mut on_ev).await
    };
    if complete_msg {
        return (res, None);
    }
    res.reasoning_details = (!details.is_empty())
        .then(|| serde_json::value::to_raw_value(&details).ok())
        .flatten();
    let (res, err) = finish_chat(res, refusal, partials, on_delta);
    (res, unf.or(err))
}
fn finish_chat(mut r: CompletionResult, refusal: String, mut partials: Vec<PartialToolCall>, on_delta: &mut dyn FnMut(StreamDelta)) -> (CompletionResult, Option<Unfinished>) {
    partials.retain(|p| !p.name.is_empty());
    let mut taken: HashSet<String> = partials.iter().map(|p| p.id.clone()).collect();
    let mut seen = HashSet::with_capacity(partials.len());
    r.tool_calls = partials
        .into_iter()
        .enumerate()
        .map(|(i, p)| {
            let id = if !p.id.is_empty() && seen.insert(p.id.clone()) {
                p.id
            } else {
                let (pre, st) = if p.id.is_empty() {
                    ("call", i)
                } else {
                    (p.id.as_str(), 1)
                };
                (st..)
                    .map(|k| format!("{pre}_{k}"))
                    .find(|c| taken.insert(c.clone()))
                    .unwrap()
            };
            make_tool_call(id, p.name, p.arguments, p.extra_content)
        })
        .collect();
    if !r.tool_calls.is_empty() && r.finish_reason == "stop" {
        r.finish_reason = "tool_calls".into();
    }
    let err = (r.tool_calls.is_empty() && r.content.is_empty() && r.finish_reason == "tool_calls")
        .then(|| {
            fatal("backend ended the reply with finish_reason tool_calls but sent no tool call")
        })
        .flatten();
    let ne = |k: &Option<String>| k.as_deref().is_some_and(|t| !t.is_empty());
    if ne(&r.reasoning_content) || (r.reasoning_content.is_some() && !ne(&r.reasoning)) {
        r.reasoning = None;
    } else {
        r.reasoning_content = None;
    }
    if r.content.is_empty() && !refusal.is_empty() {
        if r.tool_calls.is_empty() && r.finish_reason == "stop" {
            r.finish_reason = "refusal".into();
        }
        on_delta(StreamDelta::Content(refusal.clone()));
        r.content = refusal;
    }
    (r, err)
}
type OpenDetails = HashMap<(u64, &'static str), usize>;
fn merge_reasoning_detail(details: &mut Vec<Value>, open: &mut OpenDetails, part: Value) {
    if !part.is_object() {
        return;
    }
    let tk = match part["type"].as_str() {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => {
            details.push(part);
            return;
        }
    };
    let unset = |v: &Value| v.is_null() || v.as_str() == Some("");
    let eq = |a: &Value, b: &Value| unset(a) || unset(b) || a == b;
    let compat = |e: &Value, idxless: bool| {
        e["type"] == part["type"]
            && eq(&e["id"], &part["id"])
            && eq(&e["signature"], &part["signature"])
            && !(idxless
                && !unset(&e["signature"])
                && unset(&part["signature"])
                && part[tk].as_str().is_some_and(|s| !s.is_empty()))
    };
    let cont = if part["index"].is_null() {
        details
            .last_mut()
            .filter(|e| e["index"].is_null() && compat(e, true))
    } else {
        part["index"]
            .as_u64()
            .and_then(|idx| open.get(&(idx, tk)).and_then(|&at| details.get_mut(at)))
            .filter(|e| compat(e, false))
    };
    let Some(Value::Object(entry)) = cont else {
        if let Some(idx) = part["index"].as_u64() {
            open.insert((idx, tk), details.len());
        }
        details.push(part);
        return;
    };
    let Value::Object(part) = part else { return };
    for (k, v) in part {
        match entry.get_mut(&k) {
            Some(Value::String(h)) if k == tk => {
                if let Value::String(m) = v {
                    h.push_str(&m);
                }
            }
            Some(h) if !unset(h) => {}
            _ => {
                entry.insert(k, v);
            }
        }
    }
}
fn cancelled_response() -> CompletionResult {
    CompletionResult {
        finish_reason: "cancelled".into(),
        ..Default::default()
    }
}
async fn read_body(
    resp: reqwest::Response,
    cancel: &CancelToken,
    idle: Duration,
) -> Result<Option<Vec<u8>>, String> {
    let (mut body, mut stream, mut got) = (Vec::new(), resp.bytes_stream(), 0usize);
    loop {
        match next_chunk(&mut stream, cancel, idle, &mut got).await {
            Chunk::Data(c) => body.extend_from_slice(&c),
            Chunk::Eof => return Ok(Some(body)),
            Chunk::Cancelled => return Ok(None),
            Chunk::Timeout => return Err(format!("response body failed: {}", silence(idle))),
            Chunk::Err(e) => return Err(format!("response body failed: {}", describe_transport(e))),
            Chunk::OverLimit => {
                return Err(format!("response exceeded {MAX_RESPONSE_BYTES} bytes"))
            }
        }
    }
}
pub(crate) fn strip_leading_think(content: &str) -> Option<String> {
    let (mut rest, mut stripped) = (content.trim_start(), false);
    while let Some((open, close)) = [("<think>", "</think>"), ("<thinking>", "</thinking>")]
        .into_iter()
        .find(|(o, _)| rest.starts_with(o))
    {
        stripped = true;
        let body = &rest[open.len()..];
        rest = body
            .find(close)
            .map_or("", |i| body[i + close.len()..].trim_start());
    }
    stripped.then(|| rest.to_string())
}
pub(super) fn header_str<'a>(resp: &'a reqwest::Response, name: &str) -> Option<&'a str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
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
    fn push(&mut self, bytes: &[u8]) {
        if self.cursor == self.buffer.len() {
            self.buffer.clear();
            self.scanned = 0;
        } else if self.cursor > 0 {
            self.buffer.drain(..self.cursor);
            self.scanned = self.scanned.saturating_sub(self.cursor);
        }
        self.cursor = 0;
        self.buffer.extend_from_slice(bytes);
    }
    fn take_eof(&mut self, multiline: bool) -> Option<&[u8]> {
        if std::mem::take(&mut self.clear_data) {
            self.data.clear();
        }
        let ok = |d: &[u8]| d == b"[DONE]" || serde_json::from_slice::<serde::de::IgnoredAny>(d).is_ok();
        let tail = data_line(self.buffer[self.cursor..].trim_ascii());
        if !multiline {
            return tail.filter(|d| ok(d));
        }
        if let Some((a, b)) = self.single.take() {
            self.data.extend_from_slice(&self.buffer[a..b]);
        }
        if let Some(d) = tail {
            if self.data.is_empty() {
                return ok(d).then_some(d);
            }
            self.data.push(b'\n');
            self.data.extend_from_slice(d);
        }
        (!self.data.is_empty() && ok(&self.data)).then_some(&self.data)
    }
    fn next(&mut self, multiline: bool) -> Option<&[u8]> {
        if std::mem::take(&mut self.clear_data) {
            self.data.clear();
        }
        while let Some(rel) = memchr::memchr(b'\n', &self.buffer[self.scanned..]) {
            let (start, pos) = (self.cursor, self.scanned + rel);
            (self.cursor, self.scanned) = (pos + 1, pos + 1);
            let line = self.buffer[start..pos].trim_ascii();
            if let Some(bytes) = data_line(line) {
                let lo = bytes.as_ptr() as usize - self.buffer.as_ptr() as usize;
                let hi = lo + bytes.len();
                if !multiline || (self.data.is_empty() && self.single.is_none()) {
                    let nl = self.buffer.get(pos + 1) == Some(&b'\n');
                    if !multiline || nl {
                        self.cursor = pos + 1 + usize::from(nl);
                        self.scanned = self.cursor;
                        return Some(&self.buffer[lo..hi]);
                    }
                    self.single = Some((lo, hi));
                } else {
                    if let Some((a, b)) = self.single.take() {
                        self.data.extend_from_slice(&self.buffer[a..b]);
                    }
                    self.data.push(b'\n');
                    self.data.extend_from_slice(&self.buffer[lo..hi]);
                }
            } else if multiline && line.is_empty() {
                if let Some((a, b)) = self.single.take() {
                    return Some(&self.buffer[a..b]);
                }
                if !self.data.is_empty() {
                    self.clear_data = true;
                    return Some(&self.data);
                }
            }
        }
        self.scanned = self.buffer.len();
        if let Some((a, b)) = self.single.take() {
            self.data.extend_from_slice(&self.buffer[a..b]);
        }
        None
    }
    #[cfg(test)]
    pub(super) fn next_event(&mut self) -> Option<&[u8]> {
        self.next(true)
    }
}
fn parse_complete_response(
    v: &Value,
    on_delta: &mut dyn FnMut(StreamDelta),
) -> Result<CompletionResult, String> {
    let choice = v["choices"]
        .get(0)
        .ok_or_else(|| format!("response had no choices: {}", truncate(&v.to_string(), 400)))?;
    let msg = &choice["message"];
    let content = msg["content"].as_str().unwrap_or("").to_string();
    if !content.is_empty() {
        on_delta(StreamDelta::Content(content.clone()));
    }
    let calls = msg["tool_calls"].as_array().map_or(&[][..], Vec::as_slice);
    if calls.len() > MAX_TOOL_CALLS {
        return Err(format!("response exceeded {MAX_TOOL_CALLS} tool calls"));
    }
    let partials = calls
        .iter()
        .map(|tc| PartialToolCall {
            id: tc["id"].as_str().unwrap_or("").into(),
            name: tc["function"]["name"].as_str().unwrap_or("").into(),
            arguments: match &tc["function"]["arguments"] {
                Value::String(a) => a.clone(),
                Value::Null => String::new(),
                a => a.to_string(),
            },
            extra_content: (!tc["extra_content"].is_null())
                .then(|| serde_json::value::to_raw_value(&tc["extra_content"]).ok())
                .flatten(),
            ..Default::default()
        })
        .collect();
    let objs: Vec<_> = msg["reasoning_details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
        .collect();
    let base = CompletionResult {
        content,
        reasoning_content: msg["reasoning_content"].as_str().map(str::to_string),
        reasoning: msg["reasoning"].as_str().map(str::to_string),
        reasoning_details: (!objs.is_empty())
            .then(|| serde_json::value::to_raw_value(&objs).ok())
            .flatten(),
        finish_reason: choice["finish_reason"].as_str().unwrap_or("stop").into(),
        usage: parse_usage(&v["usage"]),
        ..Default::default()
    };
    let (result, err) = finish_chat(base, msg["refusal"].as_str().unwrap_or_default().into(), partials, on_delta);
    if let Some(Unfinished::Failed(f)) = err {
        return Err(f.message);
    }
    Ok(result)
}
fn tool_slot(
    partials: &mut Vec<PartialToolCall>,
    index: Option<u64>,
    id: Option<&str>,
    name: Option<&str>,
    args: Option<&Value>,
) -> Option<usize> {
    if index.is_some_and(|i| i >= MAX_TOOL_CALLS as u64) {
        return None;
    }
    let latest = match index {
        Some(i) => partials.iter().rposition(|c| c.index.unwrap_or(0) == i),
        None => id
            .and_then(|id| partials.iter().rposition(|c| c.id == id))
            .or(partials.len().checked_sub(1)),
    };
    let ok = |a: &str| serde_json::from_str::<serde::de::IgnoredAny>(a).is_ok();
    let starts = |c: &PartialToolCall| {
        if name.is_none() || c.name.is_empty() {
            return false;
        }
        match id {
            Some(id) if !c.id.is_empty() => id != c.id,
            _ if index.is_some() => false,
            _ => {
                ok(&c.arguments)
                    && match args {
                        Some(Value::String(a)) => a.trim_start().starts_with('{') && ok(a),
                        Some(a) => a.is_object(),
                        None => false,
                    }
            }
        }
    };
    if let Some(at) = latest.filter(|&at| !starts(&partials[at])) {
        return Some(at);
    }
    if partials.len() >= MAX_TOOL_CALLS {
        return None;
    }
    partials.push(PartialToolCall {
        index,
        ..Default::default()
    });
    Some(partials.len() - 1)
}
fn sanitized_url(u: &reqwest::Url) -> String {
    let scheme = u.scheme();
    match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{scheme}://{h}:{p}"),
        (Some(h), None) => format!("{scheme}://{h}"),
        _ => format!("{scheme}://"),
    }
}
fn describe_transport(e: reqwest::Error) -> String {
    use std::error::Error;
    let raw_url = e.url().map(|u| (u.as_str().to_owned(), sanitized_url(u)));
    let e = e.without_url();
    let mut out = e.to_string();
    if let Some((_, ref clean)) = raw_url {
        out.push_str(" (");
        out.push_str(clean);
        out.push(')');
    }
    let mut src = e.source();
    while let Some(c) = src {
        let mut t = c.to_string();
        if let Some((ref raw, ref clean)) = raw_url {
            if t.contains(raw.as_str()) {
                t = t.replace(raw.as_str(), clean);
            }
        }
        if !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        src = c.source();
    }
    truncate(&out, 600)
}
fn never_connected(e: &reqwest::Error) -> Option<(String, &'static str)> {
    use std::error::Error;
    let proxied = !cfg!(test)
        && e.url().is_some_and(|u| {
            u.as_str().parse().map_or(true, |u| {
                hyper_util::client::proxy::matcher::Matcher::from_system()
                    .intercept(&u)
                    .is_some()
            })
        });
    if !e.is_connect() || proxied {
        return None;
    }
    let chain = || std::iter::successors(e.source(), |&c| c.source());
    let io_kind = |k| {
        chain().any(|c| {
            std::iter::successors(c.downcast_ref::<std::io::Error>(), |io| {
                io.get_ref()?.downcast_ref()
            })
            .any(|io| io.kind() == k)
        })
    };
    let inner = || {
        let raw = chain()
            .last()
            .map_or_else(|| "connection error".into(), ToString::to_string);
        let clean = match e.url() {
            Some(u) if raw.contains(u.as_str()) => raw.replace(u.as_str(), &sanitized_url(u)),
            _ => raw,
        };
        truncate(&clean, 600)
    };
    let (cause, repair) = if e.is_timeout() {
        ("timed out".into(), "nothing answered; check that the host is up and that base_url names it (openmax --spec settings)")
    } else if io_kind(std::io::ErrorKind::ConnectionRefused) {
        ("connection refused".into(), "nothing is listening there; start the server or fix base_url (openmax --spec settings)")
    } else if chain().any(|c| c.to_string() == "dns error") {
        let w = inner();
        (
            format!(
                "DNS lookup failed: {}",
                w.strip_prefix("failed to lookup address information: ")
                    .unwrap_or(&w)
            ),
            "fix the host in base_url or check the network (openmax --spec settings)",
        )
    } else if io_kind(std::io::ErrorKind::InvalidData) {
        (format!("TLS handshake failed: {}", inner()), "")
    } else {
        (inner(), "")
    };
    let server = e
        .url()
        .and_then(|u| Some(format!("{}:{}", u.host_str()?, u.port_or_known_default()?)))
        .unwrap_or_else(|| "base_url".into());
    Some((format!("cannot connect to {server} ({cause})"), repair))
}
fn describe_backend(body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let err = &parsed["error"];
    truncate(
        err["message"]
            .as_str()
            .or_else(|| err.as_str())
            .unwrap_or(body),
        600,
    )
}
fn thought_requires_text(m: &str) -> bool {
    crate::shell::has_sub(
        &m.to_ascii_lowercase(),
        "content items of type 'thinking' must be followed by content items of type 'text'|assistant messages require `content`, `tool_calls`|must have either content or tool_calls",
    )
}
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", crate::util::truncate_bytes(s, max))
    }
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
fn is_retryable_status(c: u16) -> bool {
    matches!(c, 408 | 429 | 500 | 502..=504 | 520 | 522 | 524 | 529)
}
fn is_gateway_status(c: u16) -> bool {
    matches!(c, 502..=504 | 522 | 524)
}
fn quota_exhausted(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| {
        v["error"]["code"] == "insufficient_quota" || v["error"]["type"] == "insufficient_quota"
    })
}
fn backoff(attempt: u32, asked: Option<u64>) -> Duration {
    let set = cfg!(all(debug_assertions, not(test)))
        .then(|| {
            std::env::var("OPENMAX_TEST_BACKOFF_UNIT_MS")
                .ok()?
                .parse()
                .ok()
        })
        .flatten();
    let unit = set.map_or(BACKOFF_UNIT, Duration::from_millis);
    let floor = unit
        .saturating_mul(1u32 << attempt.saturating_sub(1).min(8))
        .min(unit * BACKOFF_CAP);
    let asked = unit.saturating_mul(asked.unwrap_or(0).min(RETRY_AFTER_CAP_SECS) as u32);
    let draw =
        std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), attempt);
    floor.max(asked) + floor.mul_f64(draw as f64 / u64::MAX as f64 / 4.0)
}
fn silence(idle: Duration) -> String {
    format!("the endpoint sent nothing for {}s", idle.as_secs_f64())
}
fn plain_http_refusal_url(url: &reqwest::Url) -> Option<String> {
    let host = (url.scheme() == "http").then(|| url.host_str()).flatten()?;
    (!providers::is_loopback_host(host, true)).then(|| {
        format!("refusing to send credentials over plain http to {host}, where anyone on the network path can read them: use an https base_url, or a loopback address (127.0.0.1, ::1, or localhost) for a server on this machine. A server that needs no key works over http once none is configured for it (api_key, api_key_env, OPENMAX_API_KEY, a credential header such as Authorization or X-API-Key, or user:password in the base_url)")
    })
}
#[cfg(test)]
fn plain_http_refusal(base_url: &str) -> Option<String> {
    plain_http_refusal_url(&reqwest::Url::parse(base_url.trim()).ok()?)
}
pub fn is_credential_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    "auth key token secret password credential cookie"
        .split(' ')
        .any(|w| n.contains(w))
}
fn same_server_redirect(attempt: reqwest::redirect::Attempt) -> reqwest::redirect::Action {
    fn srv(u: &reqwest::Url) -> (&str, Option<&str>, Option<u16>) {
        (u.scheme(), u.host_str(), u.port_or_known_default())
    }
    if attempt.previous().len() > 10 {
        attempt.error("too many redirects")
    } else if attempt.previous().first().map(srv) == Some(srv(attempt.url())) {
        attempt.follow()
    } else {
        let to = attempt.url().origin().ascii_serialization();
        attempt.error(format!("refusing to follow a redirect to {to}, a server other than the one base_url names: a request and its credentials go only to that server, by scheme, host, and port. If {to} is the endpoint, point base_url at it"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn set_wire_api(c: &mut ChatClient, w: WireApi) {
        c.wire_api = w;
    }
    pub(crate) fn set_prefer_reasoning_details(c: &mut ChatClient, v: bool) {
        c.prefer_reasoning_details = v;
    }
    pub(crate) fn set_idle_timeout(c: &mut ChatClient, d: Duration) {
        c.idle_timeout = d;
    }
    pub(crate) fn request_headers_for_test(
        c: &ChatClient,
        key: Option<&str>,
        beta: Option<&str>,
    ) -> Vec<(String, String)> {
        c.request_headers(key, beta)
    }
    pub(crate) fn cache_marks_for_test(c: &ChatClient) -> bool {
        c.cache_marks()
    }
    pub(crate) fn sends_credential_for_test(c: &ChatClient) -> bool {
        c.sends_credential()
    }
    pub(crate) fn plain_http_refusal_for_test(base_url: &str) -> Option<String> {
        plain_http_refusal(base_url)
    }
    pub(crate) fn serialize_chat_for_test(
        c: &ChatClient,
        msgs: &[ChatMessage],
        limit: usize,
        tools: &str,
    ) -> Result<Vec<u8>, String> {
        serialize_chat_request_body(c, msgs, limit, tools)
    }
    use super::ser_chat as serialize_chat_request_body_clean;
    pub(crate) fn parse_usage_for_test(v: &Value) -> Option<Usage> {
        parse_usage(v)
    }
    pub(crate) fn parse_complete_for_test(
        v: &Value,
    ) -> Result<(CompletionResult, Vec<String>), String> {
        let mut texts = Vec::new();
        let r = parse_complete_response(v, &mut |d| {
            if let StreamDelta::Content(s) = d {
                texts.push(s);
            }
        })?;
        Ok((r, texts))
    }
    pub(crate) fn merge_reasoning_details_for_test(parts: Vec<Value>) -> Vec<Value> {
        let (mut details, mut open) = (Vec::new(), OpenDetails::new());
        for p in parts {
            merge_reasoning_detail(&mut details, &mut open, p);
        }
        details
    }
    pub(crate) fn wire_prefix_roundtrip(
        origin: &str,
        flags: u8,
        init: &[ChatMessage],
        mutated: &[ChatMessage],
    ) -> (usize, bool, usize) {
        let mut wp = WirePrefix::default();
        let s0 = wp.prepare(origin, flags, init, &[]);
        wp.fps = init.iter().map(ChatMessage::wire_fp).collect();
        let hit = prefix_hit(&wp.fps, mutated);
        let s1 = wp.prepare(origin, flags, mutated, &[]);
        (s0, hit, s1)
    }
    pub(crate) fn is_retryable_status_for_test(c: u16) -> bool {
        is_retryable_status(c)
    }
    pub(crate) fn is_gateway_status_for_test(c: u16) -> bool {
        is_gateway_status(c)
    }
    pub(crate) fn cut_retries_for_test() -> u32 {
        CUT_RETRIES
    }
    pub(crate) fn max_attempts_for_test() -> u32 {
        MAX_ATTEMPTS
    }

    const FINISHED: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"all of it\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    const SILENT_FOR: std::time::Duration = std::time::Duration::from_millis(250);

    fn finished_response() -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{FINISHED}")
    }

    fn spawn_sse_once(sse: &str) -> String {
        serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"), None, None)
    }

    pub(crate) fn spawn_recording_once(
        response: String,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (serve_once(response, None, Some(tx)), rx)
    }

    fn read_http_req(stream: &mut std::net::TcpStream) -> Option<String> {
        use std::io::Read as _;
        let (mut buf, mut byte) = (Vec::new(), [0u8; 1]);
        while !buf.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).ok()? != 1 {
                return None;
            }
            buf.push(byte[0]);
        }
        let headers = String::from_utf8_lossy(&buf).into_owned();
        let len: usize = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())?
            })
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 && stream.read_exact(&mut body).is_err() {
            return None;
        }
        Some(format!("{headers}{}", String::from_utf8_lossy(&body)))
    }

    fn serve_once(
        response: String,
        hold: Option<std::sync::mpsc::Receiver<()>>,
        head: Option<std::sync::mpsc::Sender<String>>,
    ) -> String {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let Some(req) = read_http_req(&mut stream) else {
                return;
            };
            if let Some(tx) = head {
                let _ = tx.send(req);
            }
            let _ = stream.write_all(response.as_bytes());
            if let Some(h) = hold {
                let _ = h.recv();
            }
        });
        format!("http://{addr}/v1")
    }

    pub(crate) fn spawn_sse_sequence(
        bodies: Vec<String>,
    ) -> (String, Arc<std::sync::Mutex<usize>>) {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = Arc::new(std::sync::Mutex::new(0usize));
        let count = served.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for sse in bodies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                if read_http_req(&mut stream).is_none() {
                    return;
                }
                *count.lock().unwrap() += 1;
                if sse.is_empty() {
                    continue;
                }
                if sse == "SILENT" {
                    held.push(stream);
                    continue;
                }
                if let Some(p) = sse.strip_prefix("STALL:") {
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{p}\r\n", p.len()).as_bytes());
                    held.push(stream);
                    continue;
                }
                if let Some(p) = sse.strip_prefix("KEEPALIVE:") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n");
                    for _ in 0..12 {
                        std::thread::sleep(SILENT_FOR / 5);
                        let _ = stream.write_all(b": keepalive\n\n");
                    }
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
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"id":"g","object":"chat.completion.chunk","error":{"code":code,"message":message},"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]})
        )
    }

    async fn stream_once(sse: &str) -> CompletionResult {
        let c = ChatClient::new(spawn_sse_once(sse), None, "m".into(), None, 64);
        c.stream_chat(
            &[ChatMessage::user("hi")],
            64,
            "[]",
            Arc::new(crate::state::CancelToken::default()),
            |_| {},
        )
        .await
        .unwrap()
    }

    async fn try_seq(
        bodies: Vec<String>,
        idle: std::time::Duration,
    ) -> (Result<CompletionResult, String>, Vec<String>, usize) {
        let (url, served) = spawn_sse_sequence(bodies);
        let mut deltas = Vec::new();
        let mut c = ChatClient::new(url, None, "m".into(), None, 64);
        c.idle_timeout = idle;
        let res = c
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |d| {
                    deltas.push(match d {
                        StreamDelta::Content(t) => format!("c:{t}"),
                        StreamDelta::Reasoning(t) => format!("r:{t}"),
                        StreamDelta::Retry {
                            attempt,
                            max_attempts,
                            reason,
                        } => format!("retry:{attempt}/{max_attempts}:{reason}"),
                        StreamDelta::Usage(u) => format!("u:{}", u.completion_tokens),
                        StreamDelta::ThoughtRepresentationRefused => "refused".into(),
                        StreamDelta::ToolCallReady(c) => format!("tc:{}", c.id),
                    });
                },
            )
            .await;
        let n = *served.lock().unwrap();
        (res, deltas, n)
    }

    fn bash_call() -> ToolCall {
        ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: ToolCallFunction {
                name: "bash".into(),
                arguments: "{}".into(),
            },
            extra_content: None,
        }
    }

    fn wire(messages: &[ChatMessage], origin: &str) -> String {
        serde_json::to_string(&WireMessages(messages, origin, false, false, false, false)).unwrap()
    }

    fn req_body(c: &ChatClient, messages: &[ChatMessage]) -> String {
        String::from_utf8(serialize_chat_request_body(c, messages, c.reply_reserve, "").unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn credential_host_isolation_plain_http_and_redirects() {
        let dir = std::env::temp_dir().join(format!("omx-keys-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_cat = |url: &str| {
            std::fs::write(crate::providers::providers_path(&dir), json!({"providers":{"local":{"base_url":url,"models":[{"id":"m","context_tokens":8192}]}}}).to_string()).unwrap()
        };
        let mut settings = crate::config::Settings {
            provider: Some("local".into()),
            model: "m".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: Some("sk-settings".into()),
            ..Default::default()
        };
        let refusal = r#"{"error":{"message":"missing credentials"}}"#;
        let (url, heads) = spawn_recording_once(format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}", refusal.len()));
        write_cat(&url);
        let ep = crate::providers::resolve(&settings, &dir).unwrap();
        let err = ChatClient::from_endpoint(&ep)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .err()
            .unwrap();
        let h = heads
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase();
        assert!(!h.contains("sk-settings") && !h.contains("authorization") && err.contains("401"));
        let (url2, heads2) = spawn_recording_once(finished_response());
        write_cat(&url2);
        settings.base_url = url2.trim_end_matches("/v1").into();
        let ep2 = crate::providers::resolve(&settings, &dir).unwrap();
        assert_eq!(
            ChatClient::from_endpoint(&ep2)
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    64,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |_| {}
                )
                .await
                .unwrap()
                .content,
            "all of it"
        );
        assert!(heads2
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-settings"));
        let _ = std::fs::remove_dir_all(dir);

        for (u, key, hdrs) in [
            (
                "http://models.example.invalid/v1",
                Some("sk-test".into()),
                vec![],
            ),
            (
                "http://models.example.invalid/v1",
                None,
                vec![("X-API-Key".into(), "sk-test".into())],
            ),
            ("http://user:secret@models.example.invalid/v1", None, vec![]),
        ] {
            let mut c = ChatClient::new(u.into(), key, "m".into(), None, 64);
            c.headers = hdrs;
            let err = c
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    64,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |_| {},
                )
                .await
                .err()
                .unwrap();
            assert!(err.starts_with("refusing to send") && !err.contains("secret"));
        }
        for ok in [
            "https://api.example.com/v1",
            "http://127.0.0.1:11434/v1",
            "http://localhost:1234/v1",
            "http://[::1]:8080/v1",
            "http://[::ffff:127.0.0.1]/v1",
        ] {
            assert!(plain_http_refusal(ok).is_none(), "{ok}");
        }
        for bad in [
            "http://api.example.com/v1",
            "http://192.168.1.5:8000/v1",
            "http://localhost.example.com/v1",
        ] {
            assert!(plain_http_refusal(bad).is_some(), "{bad}");
        }
        for (name, cred) in [
            ("Authorization", true),
            ("X-API-Key", true),
            ("Cookie", true),
            ("X-Client-Secret", true),
            ("X-Route", false),
            ("HTTP-Referer", false),
        ] {
            let mut c = ChatClient::new(
                "http://models.example.invalid/v1".into(),
                None,
                "m".into(),
                None,
                64,
            );
            c.headers = vec![(name.into(), "v".into())];
            assert_eq!(c.sends_credential(), cred, "{name}");
        }

        let (elsewhere, e_heads) = spawn_recording_once(finished_response());
        let elsewhere = elsewhere.trim_end_matches("/v1").to_string();
        let moved = |loc: &str| {
            status_response(
                "307 Temporary Redirect",
                &format!("Location: {loc}\r\n"),
                "",
            )
        };
        let (url, served) =
            spawn_sse_sequence(vec![moved(&format!("{elsewhere}/v1/chat/completions"))]);
        let mut c = ChatClient::new(url, None, "m".into(), None, 64);
        c.headers = vec![("X-API-Key".into(), "sk-test".into())];
        let err = c
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .err()
            .unwrap();
        assert!(
            err.contains("redirect")
                && !err.contains("sk-test")
                && e_heads.try_recv().is_err()
                && *served.lock().unwrap() == 1
        );
        let (url, served) =
            spawn_sse_sequence(vec![moved("/v2/chat/completions"), FINISHED.into()]);
        assert_eq!(
            ChatClient::new(url, None, "m".into(), None, 64)
                .stream_chat(
                    &[ChatMessage::user("hi")],
                    64,
                    "[]",
                    Arc::new(crate::state::CancelToken::default()),
                    |_| {}
                )
                .await
                .unwrap()
                .content,
            "all of it"
        );
        assert_eq!(*served.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn streamed_tool_calls_indexless_interleaved_reused_and_bounds() {
        assert_eq!(
            stream_once(&format!(
                "{}\ndata: [DONE]\n\n",
                "x".repeat(17 * 1024 * 1024)
            ))
            .await
            .finish_reason,
            TRUNCATED
        );
        assert_eq!(stream_once("data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":128,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n").await.finish_reason, TRUNCATED);

        let stream_calls = |lines: Vec<Value>| async move {
            let mut body: String = lines.into_iter().map(|c| format!("data: {}\n\n", json!({"choices":[{"index":0,"delta":{"tool_calls":c},"finish_reason":null}]}))).collect();
            body.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
            stream_once(&body).await
        };
        let flat = |r: CompletionResult| {
            r.tool_calls
                .into_iter()
                .map(|c| (c.id, c.function.name, c.function.arguments))
                .collect::<Vec<_>>()
        };
        let (a, b) = (r#"{"path":"a.txt"}"#, r#"{"path":"b.txt"}"#);
        let sig = json!({"google":{"thought_signature":"sigA=="}});
        let r1 = stream_calls(vec![json!([{"id":"f1","type":"function","function":{"name":"read_file","arguments":a},"extra_content":sig},{"id":"f2","type":"function","function":{"name":"read_file","arguments":b}}])]).await;
        assert_eq!(
            r1.tool_calls[0].extra_content.as_deref().map(RawValue::get),
            Some(sig.to_string().as_str())
        );
        assert_eq!(
            flat(r1),
            vec![
                ("f1".into(), "read_file".into(), a.into()),
                ("f2".into(), "read_file".into(), b.into())
            ]
        );

        assert_eq!(flat(stream_calls(vec![
            json!([{"id":"a","function":{"name":"read_file","arguments":"{\"path\":"}},{"id":"b","function":{"name":"grep","arguments":"{\"pattern\":"}}]),
            json!([{"id":"a","function":{"name":"read_file","arguments":"\"a.txt\"}"}},{"id":"b","function":{"arguments":"\"x\"}"}}]),
        ]).await), vec![("a".into(), "read_file".into(), a.into()), ("b".into(), "grep".into(), r#"{"pattern":"x"}"#.into())]);

        assert_eq!(
            flat(
                stream_calls(vec![
                    json!([{"index":0,"id":"c1","function":{"name":"list_dir","arguments":""}}]),
                    json!([{"index":0,"id":"c2","function":{"name":"grep","arguments":""}}]),
                    json!([{"index":0,"function":{"arguments":"{\"p\":1}"}}]),
                ])
                .await
            ),
            vec![
                ("c1".into(), "list_dir".into(), "{}".into()),
                ("c2".into(), "grep".into(), r#"{"p":1}"#.into())
            ]
        );

        assert_eq!(
            flat(
                stream_calls(vec![
                    json!([{"index":0,"id":"c1","function":{"name":"re","arguments":""}}]),
                    json!([{"index":0,"function":{"name":"re"}}]),
                    json!([{"index":0,"function":{"name":"nder","arguments":{}}}]),
                    json!([{"index":0,"function":{"name":"rerender"}}]),
                ])
                .await
            ),
            vec![("c1".into(), "rerender".into(), "{}".into())]
        );

        let whole =
            |i: usize| json!([{"id":format!("c{i}"),"function":{"name":"bash","arguments":"{}"}}]);
        assert_eq!(
            stream_calls((0..MAX_TOOL_CALLS).map(whole).collect())
                .await
                .tool_calls
                .len(),
            MAX_TOOL_CALLS
        );
        assert_eq!(
            stream_calls((0..=MAX_TOOL_CALLS).map(whole).collect())
                .await
                .finish_reason,
            TRUNCATED
        );
    }

    #[tokio::test]
    async fn sse_framing_truncation_cancel_transport_and_one_shot_json() {
        assert_eq!(
            strip_leading_think("<think>a</think>\nok").as_deref(),
            Some("ok")
        );
        assert_eq!(strip_leading_think("<think>open").as_deref(), Some(""));
        assert_eq!(strip_leading_think("hi <think>x</think>"), None);
        let mut scratch = [0u8; 2048];
        assert_eq!(
            fast_chat_delta(
                r#"{"choices":[{"delta":{"content":"hi 🦀"}}]}"#.as_bytes(),
                &mut scratch
            ),
            Some(FastChatDelta::Content("hi 🦀"))
        );
        assert_eq!(fast_chat_delta(br#"{"id":"c1","object":"chat.completion.chunk","created":1700,"model":"m","choices":[{"index":0,"delta":{"content":"ok"},"logprobs":null,"finish_reason":null}],"usage":null}"#, &mut scratch), Some(FastChatDelta::Content("ok")));
        assert_eq!(
            fast_chat_delta(
                br#"{"choices":[{"delta":{"content":"a\nb\t\"c\"\\d\/e"}}]}"#,
                &mut scratch
            ),
            Some(FastChatDelta::Content("a\nb\t\"c\"\\d/e"))
        );
        assert_eq!(
            fast_chat_delta(
                br#"{"choices":[{"delta":{"reasoning_content":"step 1\nstep 2"}}]}"#,
                &mut scratch
            ),
            Some(FastChatDelta::Reasoning(true, "step 1\nstep 2"))
        );
        assert_eq!(
            fast_chat_delta(
                br#"{"choices":[{"delta":{"reasoning":"plan"}}]}"#,
                &mut scratch
            ),
            Some(FastChatDelta::Reasoning(false, "plan"))
        );
        assert_eq!(
            fast_chat_delta(br#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#, &mut scratch),
            Some(FastChatDelta::ToolArgs { index: 0, args: r#"{"path":"a.rs"}"# }),
        );
        for rej in [
            br#"{"choices":[{"delta":{"content":"\u0041"}}]}"#.as_slice(),
            br#"{"choices":[{"delta":{"content":"a","reasoning":"b"}}]}"#,
            br#"{"choices":[{"delta":{"content":"a"},"finish_reason":"stop"}]}"#,
            br#"{"choices":[{"delta":{"content":"a"}}],"usage":{"prompt_tokens":1}}"#,
            br#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#,
            br#"{"choices":[{"delta":{"content":"a"}}]}x"#,
            br#"{"choices":[{"delta":{"content":"a"},"finish_reason":null,"finish_reason":null}]}"#,
            b"{\"choices\":[{\"delta\":{\"content\":\"\x01\"}}]}",
        ] {
            assert_eq!(
                fast_chat_delta(rej, &mut scratch),
                None,
                "{}",
                String::from_utf8_lossy(rej)
            );
        }
        assert_eq!(
            serde_json::from_slice::<StreamChunk>(
                br#"{"choices":[{"delta":{"content":"a"}},{"delta":{"content":"b"}}]}"#
            )
            .unwrap()
            .choices
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .delta
            .unwrap()
            .content
            .as_deref(),
            Some("a")
        );

        let cut_body = "data: {\"choices\":[{\"delta\":{\"content\":\"half\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n";
        let (cut, _, served) = try_seq(
            vec![cut_body.into(); 1 + CUT_RETRIES as usize],
            IDLE_TIMEOUT,
        )
        .await;
        let cut = cut.unwrap();
        assert_eq!(
            (
                cut.finish_reason.as_str(),
                cut.content.as_str(),
                cut.tool_calls.len(),
                served
            ),
            (TRUNCATED, "half", 1, 1 + CUT_RETRIES as usize)
        );

        let empty_tc = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
        let (res, _, _) = try_seq(vec![empty_tc.into(); 3], IDLE_TIMEOUT).await;
        assert!(res.is_err());

        let (res, _, served) = try_seq(vec!["CHUNKED:data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n".into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("ok", 1));

        let (res, _, served) = try_seq(
            vec!["data: not-json\n\n".into(), FINISHED.into()],
            IDLE_TIMEOUT,
        )
        .await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let (res, _, _) = try_seq(vec!["JSON:{\"choices\":[{\"message\":{\"content\":\"ans\",\"reasoning_content\":\"th\"},\"finish_reason\":\"stop\"}]}".into()], IDLE_TIMEOUT).await;
        let done = res.unwrap();
        assert_eq!(
            (done.content.as_str(), done.reasoning_content.as_deref()),
            ("ans", Some("th"))
        );

        for status in ["200 OK", "400 Bad Request"] {
            let (tx, rx) = std::sync::mpsc::channel();
            let url = serve_once(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 10000\r\n\r\n{{"), Some(rx), None);
            let cancel = Arc::new(crate::state::CancelToken::default());
            let c2 = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                c2.cancel();
            });
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                ChatClient::new(url, None, "m".into(), None, 64).stream_chat(
                    &[ChatMessage::user("hi")],
                    64,
                    "[]",
                    cancel,
                    |_| {},
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let _ = tx.send(());
            assert_eq!(out.finish_reason, "cancelled");
        }
    }

    #[tokio::test]
    async fn retry_budgets_rate_limits_quota_gateway_and_cut_retries() {
        for c in [408, 429, 500, 502, 503, 504, 520, 522, 524, 529] {
            assert!(is_retryable_status(c), "{c}");
        }
        for c in [400, 401, 403, 404, 413, 422, 501] {
            assert!(!is_retryable_status(c), "{c}");
        }
        for c in [502, 503, 504, 522, 524] {
            assert!(is_gateway_status(c), "{c}");
        }
        assert!(
            backoff(1, Some(40)) >= BACKOFF_UNIT * 40 && backoff(4, Some(3)) >= BACKOFF_UNIT * 8
        );
        assert!(
            quota_exhausted(r#"{"error":{"type":"insufficient_quota","code":null}}"#)
                && !quota_exhausted(r#"{"error":{"code":"rate_limit_exceeded"}}"#)
        );

        let gw_502 = status_response(
            "502 Bad Gateway",
            "",
            r#"{"error":{"message":"restarting"}}"#,
        );
        let (res, deltas, served) =
            try_seq(vec![gw_502.clone(), FINISHED.into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));
        assert!(deltas[0].contains(&format!("retry:2/{GATEWAY_ATTEMPTS}:")));

        let (url, served) = spawn_sse_sequence(vec![gw_502; 2]);
        let cancel = Arc::new(crate::state::CancelToken::default());
        let c2 = cancel.clone();
        let res = ChatClient::new(url, None, "m".into(), None, 64)
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", cancel, move |d| {
                if matches!(d, StreamDelta::Retry { .. }) {
                    c2.cancel();
                }
            })
            .await
            .unwrap();
        assert_eq!(
            (res.finish_reason.as_str(), *served.lock().unwrap()),
            ("cancelled", 1)
        );

        let quota = status_response(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"out","code":"insufficient_quota"}}"#,
        );
        let (res, deltas, served) = try_seq(vec![quota, FINISHED.into()], IDLE_TIMEOUT).await;
        assert!(res.is_err() && served == 1 && deltas.is_empty());

        let huge_ra = status_response(
            "429 Too Many Requests",
            "Retry-After: 99999\r\n",
            r#"{"error":{"message":"slow"}}"#,
        );
        let (res, _, served) = try_seq(vec![huge_ra, FINISHED.into()], IDLE_TIMEOUT).await;
        assert!(res.is_err() && served == 1);

        let wrapped_429 = gateway_error_chunk(json!(429), "Rate limit reached");
        let (res, deltas, served) = try_seq(
            vec![wrapped_429; 10]
                .into_iter()
                .chain([FINISHED.into()])
                .collect(),
            IDLE_TIMEOUT,
        )
        .await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 11));
        assert!(deltas[0].contains(&format!("retry:2/{RATE_LIMIT_ATTEMPTS}:")));

        let bare_err =
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\ndata: [DONE]\n\n";
        let (res, _, served) = try_seq(vec![bare_err.into(), FINISHED.into()], IDLE_TIMEOUT).await;
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let r_cut = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n";
        let (res, _, served) = try_seq(vec![r_cut.into(); 5], IDLE_TIMEOUT).await;
        assert_eq!(
            (res.unwrap().finish_reason.as_str(), served),
            (TRUNCATED, 1 + CUT_RETRIES as usize)
        );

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
        let out = ant
            .stream_chat(
                &[ChatMessage::user("go")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            (out.finish_reason.as_str(), *served.lock().unwrap()),
            (TRUNCATED, 1 + CUT_RETRIES as usize)
        );

        let after_text = "CHUNKED:data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"old\",\"content\":\"half\"},\"finish_reason\":null}]}\n\n";
        let (res, _, served) =
            try_seq(vec![after_text.into(), FINISHED.into()], IDLE_TIMEOUT).await;
        let done = res.unwrap();
        assert_eq!(
            (
                done.content.as_str(),
                done.reasoning_content.as_deref(),
                served
            ),
            ("all of it", None, 2)
        );
    }

    #[tokio::test]
    async fn idle_timeout_keepalive_and_http_connection_reuse() {
        let (res, _, served) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            try_seq(vec!["SILENT".into(), FINISHED.into()], SILENT_FOR),
        )
        .await
        .unwrap();
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 2));

        let (res, _, served) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            try_seq(vec![format!("KEEPALIVE:{FINISHED}")], SILENT_FOR),
        )
        .await
        .unwrap();
        assert_eq!((res.unwrap().content.as_str(), served), ("all of it", 1));

        let stall_done = "STALL:data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n";
        let (res, _, served) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            try_seq(vec![stall_done.into()], std::time::Duration::from_secs(30)),
        )
        .await
        .unwrap();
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
        let mut legacy = ChatClient::new(
            "https://example.invalid/v1".into(),
            Some("fixture-key".into()),
            "fixture-model".into(),
            None,
            64,
        );
        legacy.headers = vec![("X-Route".into(), "fixture".into())];
        assert_eq!(legacy.origin(), "c50bd9d1e91d9ebb");

        let detail = |p: &str| {
            format!("data: {{\"choices\":[{{\"delta\":{{\"reasoning_details\":{p}}},\"finish_reason\":null}}]}}\n\n")
        };
        let sse = [
            detail(r#"[{"type":"reasoning.summary","summary":"plan ","index":0},{"type":"reasoning.text","text":"think ","signature":null,"id":"t1","index":1}]"#),
            detail(r#"[{"type":"reasoning.summary","summary":"done","index":0},{"type":"reasoning.text","text":"more","signature":"sig1","index":1},{"type":"reasoning.encrypted","data":"A","id":"e1","index":2},{"type":"reasoning.encrypted","data":"B","id":"e2","index":2}]"#),
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\",\"reasoning_details\":{\"odd\":true}},\"finish_reason\":\"stop\"}]}\n\n".into(),
        ].concat();
        let res = stream_once(&sse).await;
        let details: Value =
            serde_json::from_str(res.reasoning_details.as_deref().unwrap().get()).unwrap();
        assert_eq!(details.as_array().unwrap().len(), 4);
        assert_eq!(
            (
                details[0]["summary"].as_str(),
                details[1]["text"].as_str(),
                details[1]["signature"].as_str()
            ),
            (Some("plan done"), Some("think more"), Some("sig1"))
        );

        let (mut big, mut open) = (Vec::new(), OpenDetails::new());
        for i in 0..5_000u64 {
            merge_reasoning_detail(
                &mut big,
                &mut open,
                json!({"type":"reasoning.text","text":"a","index":i}),
            );
        }
        merge_reasoning_detail(
            &mut big,
            &mut open,
            json!({"type":"reasoning.text","text":"b","index":0}),
        );
        assert_eq!((big.len(), big[0]["text"].as_str()), (5_000, Some("ab")));

        let empty_r = stream_once("data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"\",\"reasoning\":null}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n").await;
        assert_eq!(
            (empty_r.reasoning_content.as_deref(), empty_r.reasoning),
            (Some(""), None)
        );

        let mut c = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        let origin = c.origin();
        let mut reply = ChatMessage::assistant(Some("ok\n\n ".into()), Some(vec![bash_call()]));
        reply.reasoning_content = Some("think".into());
        reply.reasoning_details = Some(
            RawValue::from_string(
                r#"[{"type":"reasoning.text","text":"think","signature":"s"}]"#.into(),
            )
            .unwrap(),
        );
        reply.reasoning_origin = Some(origin.clone());
        reply.tool_calls.as_mut().unwrap()[0].extra_content =
            Some(RawValue::from_string(r#"{"google":{"sig":"x"}}"#.into()).unwrap());
        let plain_wire = wire(std::slice::from_ref(&reply), &origin);
        assert!(
            plain_wire.contains(r#""content":"ok""#)
                && plain_wire.contains("extra_content")
                && !plain_wire.contains("reasoning_origin")
        );
        assert!(
            !wire(std::slice::from_ref(&reply), "other").contains("extra_content")
                && !wire(std::slice::from_ref(&reply), "other").contains("reasoning_content")
        );

        let (p_orig, _) = c.message_estimator(&origin);
        c.prefer_reasoning_details = true;
        let (d_orig, _) = c.message_estimator(&origin);
        assert_ne!(p_orig, d_orig);
        assert!(
            !req_body(&c, std::slice::from_ref(&reply)).contains(r#""reasoning_content":"think""#)
        );

        let mut lone = ChatMessage::assistant(None, None);
        lone.reasoning_content = Some("orphan".into());
        let ms = [
            ChatMessage::system("p"),
            ChatMessage::user("go"),
            lone,
            ChatMessage::user("[cut]"),
        ];
        for w in [
            crate::providers::WireApi::ChatCompletions,
            crate::providers::WireApi::Responses,
            crate::providers::WireApi::Anthropic,
        ] {
            let cl = ChatClient {
                wire_api: w,
                ..ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64)
            };
            let b = match w {
                crate::providers::WireApi::ChatCompletions => {
                    serialize_chat_request_body(&cl, &ms, 64, "[]")
                }
                crate::providers::WireApi::Responses => responses::serialize(&cl, &ms, 64, "[]"),
                crate::providers::WireApi::Anthropic => anthropic::serialize(&cl, &ms, 64, "[]"),
            }
            .unwrap();
            assert!(!String::from_utf8(b).unwrap().contains("orphan"));
        }
    }

    #[test]
    fn images_cache_marks_routes_headers_ergo_and_usage_estimator() {
        let mut shown = ChatMessage::tool("c1", "a.png: image/png");
        shown.images = Some(vec![crate::types::Image {
            mime: "image/png".into(),
            data: "AAAA".into(),
            width: 750,
            height: 1,
            label: None,
        }]);
        let msgs = vec![
            ChatMessage::user("look"),
            ChatMessage::assistant(None, Some(vec![bash_call()])),
            shown.clone(),
            ChatMessage::tool("c2", "plain"),
        ];
        let mut bare = msgs.clone();
        bare[2].images = None;
        let mut c = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        assert_eq!(
            c.message_estimator("o").1(&shown),
            ChatMessage::tool("c1", "a.png: image/png").estimated_tokens()
        );
        c.images = true;
        assert_eq!(
            c.message_estimator("o").1(&shown),
            ChatMessage::tool("c1", "a.png: image/png").estimated_tokens() + 1
        );
        let chat: Value =
            serde_json::from_slice(&serialize_chat_request_body(&c, &msgs, 64, "[]").unwrap())
                .unwrap();
        assert_eq!(
            chat["messages"][4]["content"][2]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        c.wire_api = crate::providers::WireApi::Responses;
        let resp: Value =
            serde_json::from_slice(&responses::serialize(&c, &msgs, 64, "[]").unwrap()).unwrap();
        assert!(resp.to_string().contains("input_image"));
        c.wire_api = crate::providers::WireApi::Anthropic;
        let ant: Value =
            serde_json::from_slice(&anthropic::serialize(&c, &msgs, 64, "[]").unwrap()).unwrap();
        assert!(ant.to_string().contains(r#""media_type":"image/png""#));
        c.images = false;
        assert_eq!(
            anthropic::serialize(&c, &msgs, 64, "[]").unwrap(),
            anthropic::serialize(&c, &bare, 64, "[]").unwrap()
        );

        assert_eq!(
            crate::providers::CACHE_MARKS,
            [
                ("openrouter.ai", "anthropic/"),
                ("openrouter.ai", "google/gemini-")
            ]
        );
        assert!(ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "anthropic/claude-sonnet-5.5".into(),
            None,
            64
        )
        .cache_marks());
        assert!(!ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "openai/gpt-5.6".into(),
            None,
            64
        )
        .cache_marks());
        let marked = serde_json::to_value(WireMessages(
            &[ChatMessage::system("p"), ChatMessage::user("hi")],
            "o",
            true,
            false,
            false,
            false,
        ))
        .unwrap();
        assert_eq!(marked.to_string().matches("cache_control").count(), 2);

        assert_eq!(
            crate::providers::CACHE_ROUTES,
            [
                ("api.x.ai", "grok-", "x-grok-conv-id"),
                ("", "deepseek-ai/deepseek-", "modal-routing-affinity-key")
            ]
        );
        assert_eq!(
            ChatClient::new(
                "http://127.0.0.1/v1".into(),
                None,
                "grok-4.7".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route()
            .map(|(h, _)| h),
            Some("x-grok-conv-id")
        );
        assert_eq!(
            ChatClient::new(
                "http://127.0.0.1/v1".into(),
                None,
                "deepseek-ai/DeepSeek-V4.1-Flash".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route()
            .map(|(h, _)| h),
            Some("modal-routing-affinity-key")
        );
        assert_eq!(
            ChatClient::new(
                "https://api.us-west-2.modal.direct/v1".into(),
                None,
                "deepseek/deepseek-v4.1-flash".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route()
            .map(|(h, _)| h),
            Some("modal-routing-affinity-key")
        );
        assert_eq!(
            ChatClient::new(
                "https://api.deepseek.com/v1".into(),
                None,
                "deepseek-reasoner".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route()
            .map(|(h, _)| h),
            Some("modal-routing-affinity-key")
        );
        assert_eq!(
            ChatClient::new(
                "https://openrouter.ai/api/v1".into(),
                None,
                "deepseek/deepseek-r1".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route(),
            None
        );
        assert_eq!(
            ChatClient::new(
                "http://127.0.0.1/v1".into(),
                None,
                "nvidia/GLM-5.3-Flash-NVFP4".into(),
                None,
                64
            )
            .for_conversation("r")
            .cache_route(),
            None
        );

        let mut ah = ChatClient::new(
            "https://api.anthropic.com/v1".into(),
            Some("sk".into()),
            "claude".into(),
            None,
            64,
        );
        ah.wire_api = crate::providers::WireApi::Anthropic;
        ah.headers = vec![
            ("Anthropic-Beta".into(), "b1, b2".into()),
            ("anthropic-beta".into(), "b1".into()),
            (
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            ),
        ];
        let hdrs = ah.request_headers(Some("sk"), Some(crate::providers::EFFORT_BETA));
        assert_eq!(
            hdrs.iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
                .count(),
            1
        );
        assert_eq!(
            hdrs.iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .count(),
            1
        );

        // L4.1: OpenRouter emits native `reasoning` object (`{"effort": ...}` or `{"enabled": false}` for `none`);
        // non-OpenRouter Chat Completions hosts preserve `reasoning_effort`.
        let mut ergo = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "amazon/ergo-1.0".into(),
            None,
            64,
        );
        ergo.reasoning_effort = Some(ReasoningEffort::None);
        let ergo_none: Value = serde_json::from_slice(
            &serialize_chat_request_body(&ergo, &[ChatMessage::user("hi")], 64, "[]").unwrap(),
        )
        .unwrap();
        assert!(
            ergo_none.get("reasoning_effort").is_none() && ergo_none.get("reasoning").is_none()
        );
        ergo.reasoning_effort = Some(ReasoningEffort::High);
        let ergo_hi: Value = serde_json::from_slice(
            &serialize_chat_request_body(&ergo, &[ChatMessage::user("hi")], 64, "[]").unwrap(),
        )
        .unwrap();
        assert_eq!(ergo_hi["reasoning"], json!({"effort": "high"}));
        assert!(ergo_hi.get("reasoning_effort").is_none());

        let mut or_std = ChatClient::new(
            "https://api.openrouter.ai/api/v1".into(),
            None,
            "anthropic/claude-sonnet-5.5".into(),
            None,
            64,
        );
        or_std.reasoning_effort = Some(ReasoningEffort::None);
        let or_none: Value = serde_json::from_slice(
            &serialize_chat_request_body(&or_std, &[ChatMessage::user("hi")], 64, "[]").unwrap(),
        )
        .unwrap();
        assert_eq!(or_none["reasoning"], json!({"enabled": false}));
        assert!(or_none.get("reasoning_effort").is_none());

        let mut direct = ChatClient::new(
            "https://api.example.com/v1".into(),
            None,
            "deepseek-reasoner".into(),
            None,
            64,
        );
        direct.reasoning_effort = Some(ReasoningEffort::High);
        let direct_hi: Value = serde_json::from_slice(
            &serialize_chat_request_body(&direct, &[ChatMessage::user("hi")], 64, "[]").unwrap(),
        )
        .unwrap();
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
            if evs.cursor == evs.buffer.len() {
                evs.buffer.clear();
                evs.scanned = 0;
            } else if evs.cursor > 0 {
                evs.buffer.drain(..evs.cursor);
                evs.scanned = evs.scanned.saturating_sub(evs.cursor);
            }
            evs.cursor = 0;
            evs.buffer.extend_from_slice(chunk);
            if let Some(e) = evs.next_event() {
                got = Some(e.to_vec());
            }
        }
        assert_eq!(got.unwrap().len(), 200_011);

        let reg = crate::registry::Registry::builtin_only();
        let body = String::from_utf8(
            serialize_chat_request_body(
                &ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64),
                &[ChatMessage::user("hi")],
                64,
                reg.tool_schemas_wire(),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(body.contains(reg.tool_schemas_wire()));
        let orig = ChatMessage::tool("c", "out");
        let arch = ChatMessage {
            archived_tool_output: Some("ref".into()),
            ..orig.clone()
        };
        let cc = ChatClient::new("http://127.0.0.1/v1".into(), None, "m".into(), None, 64);
        assert_eq!(
            serialize_chat_request_body(&cc, &[orig], 64, "[]").unwrap(),
            serialize_chat_request_body(&cc, &[arch], 64, "[]").unwrap()
        );

        for (u, want) in [
            (
                json!({"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":80}}),
                (100, 7, 7, Some(80)),
            ),
            (
                json!({"input_tokens":10.0,"output_tokens":7.0,"cache_creation_input_tokens":3,"cache_read_input_tokens":4.0}),
                (17, 7, 7, Some(4)),
            ),
            (
                json!({"prompt_tokens":2243,"completion_tokens":55,"total_tokens":2333,"completion_tokens_details":{"reasoning_tokens":35}}),
                (2243, 55, 90, None),
            ),
            (
                json!({"prompt_tokens":2243,"completion_tokens":90,"total_tokens":2333,"completion_tokens_details":{"reasoning_tokens":35}}),
                (2243, 90, 90, None),
            ),
        ] {
            let p = parse_usage(&u).unwrap();
            assert_eq!(
                (
                    p.prompt_tokens,
                    p.completion_tokens,
                    p.output_tokens,
                    p.cached_tokens
                ),
                want
            );
        }

        let mut rc = ChatClient::new(
            "https://api.openai.com/v1".into(),
            None,
            "f".into(),
            None,
            64,
        );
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
        let mut r = CompletionResult {
            finish_reason: "stop".into(),
            usage: Some(Usage {
                completion_tokens: 8192,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(r.repeats_a_stop(&mut vec![8192], 131_072));
        r.usage = Some(Usage {
            completion_tokens: 4095,
            ..Default::default()
        });
        assert!(!r.repeats_a_stop(&mut vec![4095], 131_072));
        r.usage = Some(Usage {
            completion_tokens: 2048,
            ..Default::default()
        });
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
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut sock,
                send("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
                    .as_bytes(),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, send("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":99}}\n\n").as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        let client = ChatClient::new(format!("http://{addr}"), None, "m".into(), None, 64);
        let t0 = std::time::Instant::now();
        let res = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(CancelToken::default()),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            (res.content.as_str(), res.usage.unwrap().completion_tokens),
            ("ok", 99)
        );
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "should finish promptly once trailing usage arrives"
        );
        srv.abort();

        // Prefix cache parity for Chat and Responses across incremental appends and mutation.
        let warm = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "anthropic/claude-sonnet-5.5".into(),
            None,
            64,
        );
        let mut msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant(Some("a1".into()), Some(vec![bash_call()])),
            ChatMessage::tool("call_1", "ok"),
        ];
        let b1 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        msgs.push(ChatMessage::user("u2"));
        let b2 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        let cold = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "anthropic/claude-sonnet-5.5".into(),
            None,
            64,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&b2).unwrap(),
            serde_json::from_slice::<Value>(
                &serialize_chat_request_body(&cold, &msgs, 64, "[]").unwrap()
            )
            .unwrap()
        );
        msgs[1].content = Some("edited".into());
        let b3 = serialize_chat_request_body(&warm, &msgs, 64, "[]").unwrap();
        assert_ne!(b1, b3);
        let cold2 = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "anthropic/claude-sonnet-5.5".into(),
            None,
            64,
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&b3).unwrap(),
            serde_json::from_slice::<Value>(
                &serialize_chat_request_body(&cold2, &msgs, 64, "[]").unwrap()
            )
            .unwrap()
        );
    }

    #[test]
    fn wire_prefix_u64_fingerprint_mutation_invalidation_and_200_msg_latency() {
        let img = crate::types::Image {
            mime: "image/png".into(),
            data: "AAAA".repeat(64),
            width: 100,
            height: 100,
            label: Some("shot.png".into()),
        };
        let mut msgs: Vec<ChatMessage> =
            vec![ChatMessage::system("You are a coding agent.\n".repeat(10))];
        for i in 1..200usize {
            let m = if i % 2 == 1 {
                let mut u = ChatMessage::user(format!("turn {i}: {}", "context ".repeat(30)));
                if i == 50 {
                    u.images = Some(vec![img.clone()]);
                }
                u
            } else {
                let mut a = ChatMessage::assistant(
                    Some(format!("reply {i}: {}", "details ".repeat(20))),
                    Some(vec![make_tool_call(
                        format!("call_{i}"),
                        "read_file".into(),
                        format!(r#"{{"path":"f{i}.rs"}}"#),
                        Some(RawValue::from_string(r#"{"sig":"abc"}"#.into()).unwrap()),
                    )]),
                );
                a.reasoning_content = Some(format!("thought {i}"));
                a.reasoning_origin = Some("orig-1".into());
                a.reasoning_details = Some(
                    RawValue::from_string(format!(
                        r#"[{{"type":"reasoning.text","text":"thought {i}"}}]"#
                    ))
                    .unwrap(),
                );
                if i == 50 {
                    a.images = Some(vec![img.clone()]);
                }
                a
            };
            let _ = m.wire_fp();
            msgs.push(m);
        }
        assert_eq!(msgs.len(), 200);
        // Clones share identical deterministic wire_fp; non-wire fields do not alter wire_fp.
        let mut cloned = msgs[50].clone();
        assert_eq!(cloned.wire_fp(), msgs[50].wire_fp());
        cloned.harness_note = !cloned.harness_note;
        cloned.effort = Some("high orig-1".into());
        assert_eq!(cloned.wire_fp(), msgs[50].wire_fp());

        let mut cache = WirePrefix::default();
        assert_eq!(cache.prepare("orig-1", 1, &msgs, &[]), 0);
        cache.fps = msgs.iter().map(ChatMessage::wire_fp).collect();
        // Warm 200-message prefix match latency check.
        let iters = 100u32;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            assert_eq!(cache.prepare("orig-1", 1, &msgs, &[]), 200);
        }
        let per_op = t0.elapsed() / iters;
        println!(
            "BENCH wire_prefix_200_msgs {:.2} us/op",
            per_op.as_secs_f64() * 1e6
        );
        #[cfg(not(debug_assertions))]
        assert!(
            per_op < Duration::from_micros(100),
            "200-msg prefix match took {per_op:?}, expected < 100us"
        );
        #[cfg(debug_assertions)]
        assert!(
            per_op < Duration::from_millis(5),
            "200-msg prefix match took {per_op:?} in debug"
        );

        // Mutating message #50 across content, tool_calls, reasoning_details, or images immediately invalidates at index 50.
        let check_invalidation = |mutated: Vec<ChatMessage>, label: &str| {
            let mut c = WirePrefix {
                key: ("orig-1".into(), 1),
                changes: Vec::new(),
                fps: cache.fps.clone(),
                head: Vec::new(),
                bytes: Vec::new(),
            };
            assert!(
                prefix_hit(&c.fps[..50], &mutated[..50]),
                "{label}: prefix before 50 must still match"
            );
            assert_ne!(
                c.fps[50],
                mutated[50].wire_fp(),
                "{label}: message #50 wire_fp must change immediately"
            );
            assert!(
                !prefix_hit(&c.fps, &mutated),
                "{label}: prefix_hit must reject mutation at #50"
            );
            assert_eq!(
                c.prepare("orig-1", 1, &mutated, &[]),
                0,
                "{label}: prepare must invalidate"
            );
        };
        let mut m_content = msgs.clone();
        m_content[50].content = Some("reply 50: mutated content in place".into());
        check_invalidation(m_content, "content");

        let mut m_tc = msgs.clone();
        m_tc[50].tool_calls.as_mut().unwrap()[0].function.arguments =
            r#"{"path":"edited.rs"}"#.into();
        check_invalidation(m_tc, "tool_calls.arguments");

        let mut m_tc_extra = msgs.clone();
        m_tc_extra[50].tool_calls.as_mut().unwrap()[0].extra_content =
            Some(RawValue::from_string(r#"{"sig":"xyz"}"#.into()).unwrap());
        check_invalidation(m_tc_extra, "tool_calls.extra_content");

        let mut m_rd = msgs.clone();
        m_rd[50].reasoning_details = Some(
            RawValue::from_string(r#"[{"type":"reasoning.text","text":"altered"}]"#.into())
                .unwrap(),
        );
        check_invalidation(m_rd, "reasoning_details");

        let mut m_img = msgs.clone();
        m_img[50].images.as_mut().unwrap()[0].data.push('Z');
        check_invalidation(m_img, "images");

        // C5 regression: in-place same-length, same-pointer mutation at byte 80 inside a 1,024-byte
        // content must immediately change wire_fp() and invalidate WirePrefix::prefix_hit without cloning.
        let mut inplace = msgs.clone();
        inplace[50].content = Some("a".repeat(1_024));
        let orig_fp = inplace[50].wire_fp();
        let mut c = WirePrefix {
            key: ("orig-1".into(), 1),
            changes: Vec::new(),
            fps: inplace.iter().map(ChatMessage::wire_fp).collect(),
            head: Vec::new(),
            bytes: Vec::new(),
        };
        assert_eq!(c.fps[50], orig_fp);
        assert!(prefix_hit(&c.fps, &inplace));
        let (ptr_before, len_before) = {
            let s = inplace[50].content.as_ref().unwrap();
            (s.as_ptr(), s.len())
        };
        assert_eq!(len_before, 1_024);
        inplace[50]
            .content
            .as_mut()
            .unwrap()
            .replace_range(80..81, "X");
        let s_after = inplace[50].content.as_ref().unwrap();
        assert_eq!((s_after.as_ptr(), s_after.len()), (ptr_before, 1_024));
        assert_ne!(
            inplace[50].wire_fp(),
            orig_fp,
            "in-place byte-80 mutation must immediately change wire_fp"
        );
        assert!(prefix_hit(&c.fps[..50], &inplace[..50]));
        assert!(
            !prefix_hit(&c.fps, &inplace),
            "in-place byte-80 mutation must invalidate prefix_hit"
        );
        assert_eq!(c.prepare("orig-1", 1, &inplace, &[]), 0);
    }

    #[tokio::test]
    async fn chat_completions_parallel_tool_calls_and_400_fallback() {
        let tools_json = json!([{"type":"function","function":{"name":"read_file","parameters":{"type":"object","properties":{}}}}]).to_string();
        let msgs = [ChatMessage::user("hi")];
        let c0 = ChatClient::new(
            "https://api.example.com/v1".into(),
            Some("k".into()),
            "m".into(),
            None,
            64,
        );
        let with_tools: Value = serde_json::from_slice(
            &serialize_chat_request_body(&c0, &msgs, 64, &tools_json).unwrap(),
        )
        .unwrap();
        assert_eq!(with_tools["parallel_tool_calls"], json!(true));
        let no_tools: Value =
            serde_json::from_slice(&serialize_chat_request_body(&c0, &msgs, 64, "[]").unwrap())
                .unwrap();
        assert!(no_tools.get("parallel_tool_calls").is_none());

        async fn run_fallback(
            status_line: &str,
            err_body: &str,
            tools_wire: &str,
        ) -> (ChatClient, Result<CompletionResult, String>, Vec<Value>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
            let rec = seen.clone();
            let err_resp = format!("HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}", err_body.len());
            let expect_retry = !tools_wire.is_empty() && tools_wire != "[]";
            let replies = if expect_retry {
                vec![err_resp, finished_response(), finished_response()]
            } else {
                vec![err_resp]
            };
            let srv = tokio::spawn(async move {
                for resp in replies {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = tokio::io::AsyncReadExt::read(&mut sock, &mut buf)
                            .await
                            .unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let cl: usize = String::from_utf8_lossy(&raw[..end])
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())?
                                })
                                .unwrap_or(0);
                            if raw.len() >= end + 4 + cl {
                                rec.lock().unwrap().push(
                                    serde_json::from_slice(&raw[end + 4..end + 4 + cl]).unwrap(),
                                );
                                break;
                            }
                        }
                    }
                    let _ = tokio::io::AsyncWriteExt::write_all(&mut sock, resp.as_bytes()).await;
                }
            });
            let client = ChatClient::new(format!("http://{addr}/v1"), None, "m".into(), None, 64);
            let msgs = [ChatMessage::user("hi")];
            let r1 = client
                .stream_chat(
                    &msgs,
                    64,
                    tools_wire,
                    Arc::new(CancelToken::default()),
                    |_| {},
                )
                .await;
            if expect_retry {
                let r2 = client
                    .stream_chat(
                        &msgs,
                        64,
                        tools_wire,
                        Arc::new(CancelToken::default()),
                        |_| {},
                    )
                    .await
                    .unwrap();
                assert_eq!(r2.content, "all of it");
            }
            srv.await.unwrap();
            let reqs = seen.lock().unwrap().clone();
            (client, r1, reqs)
        }

        // Strict endpoint rejecting parallel_tool_calls via error.message, error.param, or OpenRouter error.metadata.raw.
        for (status, body) in [
            (
                "400 Bad Request",
                r#"{"error":{"message":"Unknown parameter: 'parallel_tool_calls'"}}"#,
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"Invalid request","param":"parallel_tool_calls"}}"#,
            ),
            (
                "422 Unprocessable Entity",
                r#"{"error":{"message":"Provider returned error","code":422,"metadata":{"raw":"{\"error\":{\"message\":\"Extra inputs are not permitted: parallel_tool_calls\"}}"}}}"#,
            ),
        ] {
            let (_, r1, reqs) = run_fallback(status, body, &tools_json).await;
            assert_eq!(r1.unwrap().content, "all of it", "{body}");
            assert_eq!(reqs.len(), 3, "{body}");
            assert_eq!(reqs[0]["parallel_tool_calls"], json!(true));
            assert!(reqs[1].get("parallel_tool_calls").is_none());
            assert!(reqs[2].get("parallel_tool_calls").is_none());
        }

        // Guard: when no tools were sent, a 400 mentioning parallel_tool_calls does not retry or disable the flag.
        let (no_tool_client, res, reqs) = run_fallback(
            "400 Bad Request",
            r#"{"error":{"message":"parallel_tool_calls"}}"#,
            "[]",
        )
        .await;
        assert!(res.is_err());
        assert_eq!(reqs.len(), 1);
        let next_with_tools: Value = serde_json::from_slice(
            &serialize_chat_request_body(&no_tool_client, &msgs, 64, &tools_json).unwrap(),
        )
        .unwrap();
        assert_eq!(next_with_tools["parallel_tool_calls"], json!(true));
    }

    #[tokio::test]
    async fn v15_wire_reasoning_dedup_indexless_details_ce9_clean_prefix_and_tool_ready() {
        // 1. merge_reasoning_detail defaults missing `index` to 0 so 100 chunks merge into 1 object instead of 100.
        let (mut details, mut open) = (Vec::new(), OpenDetails::new());
        for i in 0..100 {
            merge_reasoning_detail(
                &mut details,
                &mut open,
                json!({"type": "reasoning.text", "text": format!("tok{i} ")}),
            );
        }
        assert_eq!(
            details.len(),
            1,
            "indexless reasoning_details must coalesce into index 0"
        );
        assert!(
            details[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("tok0 tok1 ")
                && details[0]["text"].as_str().unwrap().contains("tok99 ")
        );

        // 2. Verbatim-matching plaintext reasoning/reasoning_content is deduplicated whenever reasoning_details is replayed (even behind metering proxies!).
        let proxy = ChatClient::new(
            "https://proxy.example.com/v1".into(),
            None,
            "m".into(),
            None,
            64,
        );
        assert!(!proxy.prefers_reasoning_details());
        let mut am = ChatMessage::assistant(Some("ok".into()), None);
        am.reasoning_origin = Some(proxy.origin());
        am.reasoning_content = Some("step 1 step 2".into());
        am.reasoning = Some("step 1 step 2".into());
        am.reasoning_details = Some(RawValue::from_string(r#"[{"type":"reasoning.text","text":"step 1 "},{"type":"reasoning.text","text":"step 2"}]"#.into()).unwrap());
        let body: Value = serde_json::from_slice(
            &serialize_chat_request_body(&proxy, &[ChatMessage::user("hi"), am], 64, "[]").unwrap(),
        )
        .unwrap();
        assert!(body["messages"][1].get("reasoning_details").is_some());
        assert!(
            body["messages"][1].get("reasoning_content").is_none(),
            "must dedup verbatim reasoning_content behind proxy: {}",
            body["messages"][1]
        );
        assert!(
            body["messages"][1].get("reasoning").is_none(),
            "must dedup verbatim reasoning behind proxy: {}",
            body["messages"][1]
        );

        // 3. CE-9A: length-cut reply MUST NOT fabricate "{}" for empty tool call arguments (not even for earlier calls!).
        let cut_res = CompletionResult {
            finish_reason: "length".into(),
            tool_calls: vec![
                make_tool_call("c1".into(), "read_file".into(), "".into(), None),
                make_tool_call(
                    "c2".into(),
                    "edit_file".into(),
                    "{\"path\":\"a".into(),
                    None,
                ),
            ],
            ..Default::default()
        }
        .normalize_empty_tool_arguments(4096);
        assert_eq!(
            cut_res.tool_calls[0].function.arguments, "",
            "CE-9A: length-cut must leave earlier empty args empty"
        );
        assert_eq!(cut_res.tool_calls[1].function.arguments, "{\"path\":\"a");
        let ok_res = CompletionResult {
            finish_reason: "tool_calls".into(),
            tool_calls: vec![make_tool_call("c1".into(), "glob".into(), "".into(), None)],
            ..Default::default()
        }
        .normalize_empty_tool_arguments(4096);
        assert_eq!(ok_res.tool_calls[0].function.arguments, "{}");

        // 4. CE-9B: read_sse flushes trailing buffered data line at EOF even without trailing '\n'.
        let eof_body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi \"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"eof\"},\"finish_reason\":\"stop\"}]}";
        let url = serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{eof_body}", eof_body.len()), None, None);
        let c_eof = ChatClient::new(url, None, "m".into(), None, 64);
        let res = c_eof
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(CancelToken::default()),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            (res.content.as_str(), res.finish_reason.as_str()),
            ("hi eof", "stop"),
            "CE-9B: EOF trailing line must flush"
        );

        // 5. StreamDelta::ToolCallReady emitted across Chat Completions, Responses, and Anthropic Messages!
        let chat_tc_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"ct1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.rs\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let url_tc = serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{chat_tc_body}", chat_tc_body.len()), None, None);
        let mut ready_chat = Vec::new();
        let _ = ChatClient::new(url_tc, None, "m".into(), None, 64)
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(CancelToken::default()),
                |d| {
                    if let StreamDelta::ToolCallReady(tc) = d {
                        ready_chat.push(tc);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(ready_chat.len(), 1);
        assert_eq!(
            (
                ready_chat[0].id.as_str(),
                ready_chat[0].function.name.as_str(),
                ready_chat[0].function.arguments.as_str()
            ),
            ("ct1", "read_file", r#"{"path":"a.rs"}"#)
        );

        let resp_tc_body = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","status":"completed","call_id":"rt1","name":"grep","arguments":"{\"pattern\":\"foo\"}"}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        );
        let url_r = serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_tc_body}", resp_tc_body.len()), None, None);
        let mut c_r = ChatClient::new(url_r, None, "m".into(), None, 64);
        c_r.wire_api = WireApi::Responses;
        let mut ready_resp = Vec::new();
        let _ = c_r
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(CancelToken::default()),
                |d| {
                    if let StreamDelta::ToolCallReady(tc) = d {
                        ready_resp.push(tc);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(ready_resp.len(), 1);
        assert_eq!(
            (
                ready_resp[0].id.as_str(),
                ready_resp[0].function.name.as_str()
            ),
            ("rt1", "grep")
        );

        let anth_tc_body = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":10}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"at1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let url_a = serve_once(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{anth_tc_body}", anth_tc_body.len()), None, None);
        let mut c_a = ChatClient::new(url_a, None, "claude-opus-5-5".into(), None, 64);
        c_a.wire_api = WireApi::Anthropic;
        let mut ready_anth = Vec::new();
        let _ = c_a
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(CancelToken::default()),
                |d| {
                    if let StreamDelta::ToolCallReady(tc) = d {
                        ready_anth.push(tc);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(ready_anth.len(), 1);
        assert_eq!(
            (
                ready_anth[0].id.as_str(),
                ready_anth[0].function.name.as_str()
            ),
            ("at1", "read_file")
        );

        // 6. Fast origin_arc caching + O(1) clean_prefix_len soundness across Chat, Responses, and Anthropic!
        let mut c_orig = ChatClient::new(
            "https://api.openai.com/v1".into(),
            Some("k".into()),
            "gpt-6".into(),
            None,
            64,
        );
        let o1 = c_orig.origin_arc();
        let o2 = c_orig.origin_arc();
        assert!(
            Arc::ptr_eq(&o1, &o2),
            "origin_arc must return cached Arc<str> without recomputing SHA-256"
        );
        c_orig.model = "gpt-6.1".into();
        let o3 = c_orig.origin_arc();
        assert!(!Arc::ptr_eq(&o1, &o3) && o1.as_ref() != o3.as_ref());

        let mut msgs = vec![ChatMessage::system("sys"), ChatMessage::user("turn 0")];
        let b0 = serialize_chat_request_body_clean(&c_orig, &msgs, 64, "[]", 0).unwrap();
        msgs.push(ChatMessage::assistant(Some("ans 0".into()), None));
        msgs.push(ChatMessage::user("turn 1"));
        let b1_clean = serialize_chat_request_body_clean(&c_orig, &msgs, 64, "[]", 2).unwrap();
        let fresh = ChatClient::new(
            "https://api.openai.com/v1".into(),
            Some("k".into()),
            "gpt-6.1".into(),
            None,
            64,
        );
        let b1_cold = serialize_chat_request_body_clean(&fresh, &msgs, 64, "[]", 0).unwrap();
        assert_eq!(
            b1_clean, b1_cold,
            "clean_prefix_len serialization must be byte-identical to cold build"
        );
        assert_ne!(b0, b1_clean);
        // C5 soundness: mutating msgs[1] with clean_prefix_len=0 MUST invalidate and reflect the edit!
        msgs[1].content = Some("mutated turn 0".into());
        let b2_mut = serialize_chat_request_body_clean(&c_orig, &msgs, 64, "[]", 0).unwrap();
        assert!(String::from_utf8_lossy(&b2_mut).contains("mutated turn 0"));
    }

    #[test]
    fn v15_bc13_bc17b_merge_reasoning_signature_integrity_and_fast_delta_dup_keys() {
        // 1. Indexless OpenRouter chunks still coalesce into 1 object (with trailing signature captured).
        let (mut d1, mut o1) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d1,
            &mut o1,
            json!({"type": "reasoning.text", "text": "part1 "}),
        );
        merge_reasoning_detail(
            &mut d1,
            &mut o1,
            json!({"type": "reasoning.text", "text": "part2"}),
        );
        merge_reasoning_detail(
            &mut d1,
            &mut o1,
            json!({"type": "reasoning.text", "text": "", "signature": "sig_one"}),
        );
        assert_eq!(d1.len(), 1);
        assert_eq!(
            (d1[0]["text"].as_str(), d1[0]["signature"].as_str()),
            (Some("part1 part2"), Some("sig_one"))
        );

        // 2. Two indexless blocks with distinct signatures remain separate with BOTH signatures preserved.
        let (mut d2, mut o2) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d2,
            &mut o2,
            json!({"type": "reasoning.text", "text": "first ", "signature": "sigA"}),
        );
        merge_reasoning_detail(
            &mut d2,
            &mut o2,
            json!({"type": "reasoning.text", "text": "second", "signature": "sigB"}),
        );
        assert_eq!(d2.len(), 2, "distinct signatures must never merge: {d2:?}");
        assert_eq!(
            (d2[0]["text"].as_str(), d2[0]["signature"].as_str()),
            (Some("first "), Some("sigA"))
        );
        assert_eq!(
            (d2[1]["text"].as_str(), d2[1]["signature"].as_str()),
            (Some("second"), Some("sigB"))
        );

        // Multi-chunk signed block 1 followed by unsigned start of block 2 then sigB stays cleanly split!
        let (mut d2b, mut o2b) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d2b,
            &mut o2b,
            json!({"type": "reasoning.text", "text": "b1a "}),
        );
        merge_reasoning_detail(
            &mut d2b,
            &mut o2b,
            json!({"type": "reasoning.text", "text": "b1b", "signature": "sig1"}),
        );
        merge_reasoning_detail(
            &mut d2b,
            &mut o2b,
            json!({"type": "reasoning.text", "text": "b2a "}),
        );
        merge_reasoning_detail(
            &mut d2b,
            &mut o2b,
            json!({"type": "reasoning.text", "text": "b2b", "signature": "sig2"}),
        );
        assert_eq!(
            d2b.len(),
            2,
            "signed block 1 must not absorb block 2: {d2b:?}"
        );
        assert_eq!(
            (d2b[0]["text"].as_str(), d2b[0]["signature"].as_str()),
            (Some("b1a b1b"), Some("sig1"))
        );
        assert_eq!(
            (d2b[1]["text"].as_str(), d2b[1]["signature"].as_str()),
            (Some("b2a b2b"), Some("sig2"))
        );

        // 3. Two indexless blocks separated by reasoning.encrypted MUST NOT merge across the encrypted block!
        let (mut d3, mut o3) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d3,
            &mut o3,
            json!({"type": "reasoning.text", "text": "before", "signature": "sigX"}),
        );
        merge_reasoning_detail(
            &mut d3,
            &mut o3,
            json!({"type": "reasoning.encrypted", "data": "OPAQUE=="}),
        );
        merge_reasoning_detail(
            &mut d3,
            &mut o3,
            json!({"type": "reasoning.text", "text": "after", "signature": "sigY"}),
        );
        assert_eq!(
            d3.len(),
            3,
            "intervening reasoning.encrypted must prevent merge: {d3:?}"
        );
        assert_eq!(
            (
                d3[0]["signature"].as_str(),
                d3[1]["type"].as_str(),
                d3[2]["signature"].as_str()
            ),
            (Some("sigX"), Some("reasoning.encrypted"), Some("sigY"))
        );

        // Even without signatures, indexless text blocks separated by reasoning.encrypted remain separate!
        let (mut d3b, mut o3b) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d3b,
            &mut o3b,
            json!({"type": "reasoning.text", "text": "before"}),
        );
        merge_reasoning_detail(
            &mut d3b,
            &mut o3b,
            json!({"type": "reasoning.encrypted", "data": "OPAQUE=="}),
        );
        merge_reasoning_detail(
            &mut d3b,
            &mut o3b,
            json!({"type": "reasoning.text", "text": "after"}),
        );
        assert_eq!(
            d3b.len(),
            3,
            "indexless blocks around reasoning.encrypted must remain separate: {d3b:?}"
        );

        // Indexed blocks with distinct signatures ALSO preserve both signatures.
        let (mut d4, mut o4) = (Vec::new(), OpenDetails::new());
        merge_reasoning_detail(
            &mut d4,
            &mut o4,
            json!({"type": "reasoning.text", "text": "idxA", "signature": "s1", "index": 0}),
        );
        merge_reasoning_detail(
            &mut d4,
            &mut o4,
            json!({"type": "reasoning.text", "text": "idxB", "signature": "s2", "index": 0}),
        );
        assert_eq!(d4.len(), 2);
        assert_eq!(
            (d4[0]["signature"].as_str(), d4[1]["signature"].as_str()),
            (Some("s1"), Some("s2"))
        );

        // 4. BC #17b: fast_chat_delta rejects duplicate keys via bitmask so serde_json handles last-key-wins parity!
        let mut scratch = [0u8; 2048];
        for dup in [
            br#"{"choices":[{"delta":{"content":"a","content":null}}]}"#.as_slice(),
            br#"{"choices":[{"delta":{"content":null,"content":"a"}}]}"#,
            br#"{"choices":[{"delta":{"role":"assistant","role":"user","content":"a"}}]}"#,
            br#"{"choices":[{"delta":{"reasoning":"a","reasoning":null}}]}"#,
            br#"{"choices":[{"delta":{"reasoning_content":"a","reasoning_content":null}}]}"#,
            br#"{"choices":[{"delta":{"tool_calls":null,"tool_calls":null}}]}"#,
            br#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":null,"id":null,"function":{"arguments":"a"}}]}}]}"#,
            br#"{"choices":[{"delta":{"tool_calls":[{"index":0,"type":null,"type":"function","function":{"arguments":"a"}}]}}]}"#,
            br#"{"id":"1","id":"2","choices":[{"delta":{"content":"a"}}]}"#,
            br#"{"choices":[{"index":0,"delta":{"content":"a"},"index":0}]}"#,
            br#"{"choices":[{"delta":{"content":"a"},"logprobs":null,"logprobs":null}]}"#,
        ] {
            assert_eq!(fast_chat_delta(dup, &mut scratch), None, "must reject duplicate key: {}", String::from_utf8_lossy(dup));
        }
    }

    #[test]
    fn prefer_reasoning_details_suppresses_non_verbatim_plaintext_with_estimator_parity() {
        let mut c_pref = ChatClient::new(
            "https://api.example.com/v1".into(),
            None,
            "m".into(),
            None,
            64,
        );
        c_pref.prefer_reasoning_details = true;
        let c_or = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "m".into(),
            None,
            64,
        );
        let c_std = ChatClient::new(
            "https://api.example.com/v1".into(),
            None,
            "m".into(),
            None,
            64,
        );
        assert!(c_pref.prefers_reasoning_details());
        assert!(c_or.prefers_reasoning_details());
        assert!(!c_std.prefers_reasoning_details());

        let summary_and_enc = RawValue::from_string(
            json!([
                {"type": "reasoning.summary", "summary": "concise summary"},
                {"type": "reasoning.encrypted", "data": "gAAAAABopaquePayload1234=="}
            ])
            .to_string(),
        )
        .unwrap();

        for cl in [&c_pref, &c_or] {
            let origin = cl.origin();
            let mut m = ChatMessage::assistant(Some("answer".into()), None);
            m.reasoning_origin = Some(origin.clone());
            m.reasoning_details = Some(summary_and_enc.clone());
            m.reasoning_content = Some("long non-verbatim reasoning_content ".repeat(40));
            m.reasoning = Some("long non-verbatim reasoning ".repeat(40));

            let body: Value = serde_json::from_slice(
                &serialize_chat_request_body(cl, &[ChatMessage::user("hi"), m.clone()], 64, "[]")
                    .unwrap(),
            )
            .unwrap();
            let wire_m = &body["messages"][1];
            assert!(
                wire_m.get("reasoning_details").is_some(),
                "reasoning_details must be sent on wire: {wire_m}"
            );
            assert!(
                wire_m.get("reasoning_content").is_none(),
                "prefer_reasoning_details must omit non-verbatim reasoning_content: {wire_m}"
            );
            assert!(
                wire_m.get("reasoning").is_none(),
                "prefer_reasoning_details must omit non-verbatim reasoning: {wire_m}"
            );

            let (ratio_orig, est) = cl.message_estimator(&origin);
            assert!(ratio_orig.ends_with(":details"));
            let est_tok = est(&m);
            let details_only = m.estimated_tokens_with_replay(true, false);
            let with_plain = m.estimated_tokens_with_replay(true, true);
            assert_eq!(
                est_tok, details_only,
                "message_estimator must count ONLY reasoning_details when prefer_reasoning_details=true"
            );
            assert!(
                est_tok < with_plain,
                "details-only estimate ({est_tok}) must be strictly smaller than duplicated ({with_plain})"
            );

            // Without reasoning_details, plaintext reasoning still replays & is counted normally.
            let mut plain_only = ChatMessage::assistant(Some("answer".into()), None);
            plain_only.reasoning_origin = Some(origin.clone());
            plain_only.reasoning_content = Some("plaintext-only thought".repeat(10));
            let body_p: Value = serde_json::from_slice(
                &serialize_chat_request_body(
                    cl,
                    &[ChatMessage::user("hi"), plain_only.clone()],
                    64,
                    "[]",
                )
                .unwrap(),
            )
            .unwrap();
            assert!(body_p["messages"][1].get("reasoning_content").is_some());
            assert_eq!(est(&plain_only), plain_only.estimated_tokens_with_replay(true, true));
        }

        // Standard endpoint (prefer_reasoning_details == false) keeps non-verbatim plaintext + details with estimator parity.
        let std_origin = c_std.origin();
        let mut m_std = ChatMessage::assistant(Some("answer".into()), None);
        m_std.reasoning_origin = Some(std_origin.clone());
        m_std.reasoning_details = Some(summary_and_enc);
        m_std.reasoning_content = Some("non-verbatim thought ".repeat(30));
        let body_std: Value = serde_json::from_slice(
            &serialize_chat_request_body(&c_std, &[ChatMessage::user("hi"), m_std.clone()], 64, "[]")
                .unwrap(),
        )
        .unwrap();
        assert!(body_std["messages"][1].get("reasoning_details").is_some());
        assert!(body_std["messages"][1].get("reasoning_content").is_some());
        assert_eq!(
            c_std.message_estimator(&std_origin).1(&m_std),
            m_std.estimated_tokens_with_replay(true, true)
        );
    }

    #[tokio::test]
    async fn v21_wire_empty_content_stream_options_recovery_and_effort_hint() {
        // 1. Reasoning-cut assistant turn (content: None, tool_calls: None, reasoning_details: Some)
        //    emits "content": "" on the wire (fixes Liquid LFM3 HTTP 400), while normal tool-call turns still omit "content".
        let c = ChatClient::new(
            "https://openrouter.ai/api/v1".into(),
            None,
            "liquid/lfm-3-1.7b".into(),
            None,
            64,
        );
        let origin = c.origin();
        let mut cut_turn = ChatMessage::assistant(None, None);
        cut_turn.reasoning_origin = Some(origin);
        cut_turn.reasoning_details = Some(
            RawValue::from_string(r#"[{"type":"reasoning.text","text":"thinking"}]"#.into())
                .unwrap(),
        );
        let tc_turn = ChatMessage::assistant(None, Some(vec![bash_call()]));
        let body: Value = serde_json::from_slice(
            &serialize_chat_request_body(
                &c,
                &[
                    ChatMessage::user("hi"),
                    cut_turn,
                    ChatMessage::user("continue"),
                    tc_turn,
                ],
                64,
                "[]",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(body["messages"][1]["content"], "");
        assert!(body["messages"][1].get("reasoning_details").is_some());
        assert!(body["messages"][3].get("content").is_none());
        assert!(body["messages"][3].get("tool_calls").is_some());

        // 2. ChatCompletions 400 rejecting stream_options transparently retries without stream_options and persists the flag.
        let bad_so = status_response(
            "400 Bad Request",
            "Content-Type: application/json\r\n",
            r#"{"error":{"message":"Unknown field: stream_options"}}"#,
        );
        let (url, served) = spawn_sse_sequence(vec![bad_so, FINISHED.into(), FINISHED.into()]);
        let client = ChatClient::new(url, None, "local-lfm3".into(), None, 64);
        assert!(client.send_stream_options);
        let r1 = client
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(r1.content, "all of it");
        assert_eq!(*served.lock().unwrap(), 2);
        let next_body: Value = serde_json::from_slice(
            &serialize_chat_request_body(&client, &[ChatMessage::user("hi")], 64, "[]").unwrap(),
        )
        .unwrap();
        assert!(next_body.get("stream_options").is_none());

        // 3. 400 mentioning reasoning_effort includes /effort default hint.
        let bad_eff = status_response(
            "400 Bad Request",
            "Content-Type: application/json\r\n",
            r#"{"error":{"message":"Unsupported parameter: reasoning_effort"}}"#,
        );
        let (url2, _) = spawn_sse_sequence(vec![bad_eff]);
        let mut c2 = ChatClient::new(url2, None, "local-lfm3".into(), None, 64);
        c2.reasoning_effort = Some(crate::config::ReasoningEffort::High);
        let err = c2
            .stream_chat(
                &[ChatMessage::user("hi")],
                64,
                "[]",
                Arc::new(crate::state::CancelToken::default()),
                |_| {},
            )
            .await
            .err()
            .unwrap();
        assert!(
            err.contains("--effort default"),
            "missing effort hint: {err}"
        );
    }

    #[tokio::test]
    async fn v24_bug_sse_1_multiline_eof_flushes_trailing_event_anthropic_and_responses() {
        // 1. Anthropic (multiline=true): message_stop at EOF with NO trailing \n\n or \n completes cleanly!
        let anth_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}"
        );
        let url_a = spawn_sse_once(anth_body);
        let mut ca = ChatClient::new(url_a, None, "claude-sonnet-4-5".into(), None, 64);
        ca.wire_api = WireApi::Anthropic;
        let ra = ca
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {})
            .await
            .expect("Anthropic SSE ending at EOF without trailing newline must flush and complete");
        assert_eq!(ra.content, "hello");
        assert_eq!(ra.finish_reason, "stop");

        // 2. Responses (multiline=true): multi-line data: response.completed at EOF without trailing \n\n completes cleanly!
        let resp_body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"done\"}\n\n",
            "data: {\"type\":\"response.completed\",\n",
            "data: \"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}],\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}"
        );
        let url_r = spawn_sse_once(resp_body);
        let mut cr = ChatClient::new(url_r, None, "gpt-6-luna".into(), None, 64);
        cr.wire_api = WireApi::Responses;
        let rr = cr
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", Arc::new(crate::state::CancelToken::default()), |_| {})
            .await
            .expect("Responses multiline SSE ending at EOF without blank line must flush and complete");
        assert_eq!(rr.content, "done");
        assert_eq!(rr.finish_reason, "stop");

        // 3. Truncated invalid JSON at EOF on multiline=true still returns retryable interruption (never silent Ok).
        let trunc_body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\ndata: {\"type\":\"message_sto";
        let (url_t, served_t) = spawn_sse_sequence(vec![trunc_body.into()]);
        let mut ct = ChatClient::new(url_t, None, "claude-sonnet-4-5".into(), None, 64);
        ct.wire_api = WireApi::Anthropic;
        let cancel = Arc::new(crate::state::CancelToken::default());
        let c_in = cancel.clone();
        let saw_retry = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sr = saw_retry.clone();
        let res_t = ct
            .stream_chat(&[ChatMessage::user("hi")], 64, "[]", cancel, move |d| {
                if matches!(d, StreamDelta::Retry { .. }) {
                    sr.store(true, std::sync::atomic::Ordering::SeqCst);
                    c_in.cancel();
                }
            })
            .await;
        assert!(
            saw_retry.load(std::sync::atomic::Ordering::SeqCst),
            "truncated EOF JSON must trigger retryable interruption"
        );
        assert_eq!(res_t.unwrap().finish_reason, "cancelled");
        assert_eq!(*served_t.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn describe_transport_and_read_body_strip_url_userinfo_and_query() {
        // Bind and immediately drop a local listener so connection is refused cleanly without external network.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let url = format!("http://alice:super_secret_pw_999@127.0.0.1:{port}/v1/chat?api_key=query_secret_777");
        let err = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();
        let described = describe_transport(err);
        assert!(described.contains(&format!("http://127.0.0.1:{port}")), "{described}");
        for leak in ["alice", "super_secret_pw_999", "query_secret_777", "api_key", "@"] {
            assert!(!described.contains(leak), "describe_transport leaked {leak:?}: {described}");
        }

        // Also test read_body error path with userinfo & query on a truncated chunked HTTP response.
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let srv_port = srv.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut s, _)) = srv.accept() {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nabc");
            }
        });
        let body_url = format!("http://bob:body_secret_pw_888@127.0.0.1:{srv_port}/v1/chat?token=body_query_secret_666");
        let resp = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&body_url)
            .send()
            .await
            .unwrap();
        let cancel = crate::state::CancelToken::default();
        let body_err = read_body(resp, &cancel, Duration::from_secs(5)).await.unwrap_err();
        let _ = h.join();
        assert!(body_err.starts_with("response body failed:"), "{body_err}");
        for leak in ["bob", "body_secret_pw_888", "body_query_secret_666", "token=", "@"] {
            assert!(!body_err.contains(leak), "read_body leaked {leak:?}: {body_err}");
        }
    }
}
